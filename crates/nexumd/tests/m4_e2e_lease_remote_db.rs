//! M4 横断 E2E テスト:
//! - 排他 Lease 競合・FIFO 待機・Canvas `LeaseWait` 投影・`session.stop` 自動解放・次順位昇格
//! - `lease.revoke` による実行中 SSH チャネル即時遮断 & 旧エポック `LeaseFencingRejected` 拒否
//! - `GracePeriod` 猶予・`lease.heartbeat` 復帰・猶予満了後の自動解放と次順位昇格
//! - `conflict_policy == AskAttention` の `AttentionKind::LeaseConflict` 起票 & `force_revoke_holder` 解決
//! - 対象 SQLite DB に対する `db.classify_sql`・`db.inspect_schema`・`ReadOnly` 即時実行・`WriteGated` 承認ゲート（改ざん拒否 / `Deny` 未実行）
//! - `ExecutionTarget::SshLease` セッションツール実行 & 内蔵 DB MCP ツール（`nexum_db_schema`, `nexum_db_query`）
//! - 秘密情報（DB パスワード / `API_KEY=canary...`）の監査ログ・WS イベント・`state.db` ゼロ漏洩検証

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use nexum_contracts::{
    AttentionKind, AttentionListResult, AttentionStatus, CanvasGetGraphResult,
    CloudPresetListResult, DaemonEvent, DbProfileRecord, DbQueryOutcome, DbSchemaSnapshot,
    ErrorCode, ExecutionTarget, HostKeyPolicy, JsonRpcResponse, LeaseAcquireResult,
    LeaseConflictPolicy, LeaseListResult, LeaseQueueSnapshot, LeaseRecord, LeaseRevokeResult,
    LeaseState, LeaseToken, RemoteAuditListResult, RemoteAuditOutcome, RemoteAuthConfig,
    RemoteExecResult, RemoteTargetRecord, RemoteTargetTestResult, RemoteTransportKind,
    SessionSummary, SftpEntry, SftpListDirResult, SftpMutationResult, SftpReadFileResult,
    SftpWriteFileResult, SqlClassification, WorkflowNodeTone, WorkspaceRecord, WsServerEnvelope,
    rpc_methods,
};
use nexum_core::secrets::{InMemorySecretStore, SecretStore};
use nexum_harness::llm::{LlmDeltaStream, LlmTransport};
use nexum_harness::ports::{
    HarnessError, LlmChatRequest, LlmStreamDelta, LlmTokenUsage, ToolCallRequest, ToolExecutor,
};
use nexum_harness::tools::{BuiltinToolExecutor, ToolExecutionContext};
use nexum_lease::{LeaseAcquireRequest, LeaseEngine};
use nexum_remote::{
    FencedRemoteManager, InMemoryTargetResolver, RemoteManagerConfig, public_key_sha256_fingerprint,
};
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Config, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode, Version,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{connect_async, tungstenite};
use tokio_util::sync::CancellationToken;

use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};

// ---------------------------------------------------------------------------
// インプロセス決定論的 MockSshSftpServer
// ---------------------------------------------------------------------------

struct MockSshSftpServer {
    addr: SocketAddr,
    host_fingerprint_sha256: String,
    cancel: CancellationToken,
}

impl MockSshSftpServer {
    async fn start(authorized_keys: Vec<PublicKey>, sandbox_root: PathBuf) -> Self {
        let host_key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519)
            .expect("generate ephemeral ed25519 host key");
        let host_fingerprint_sha256 = public_key_sha256_fingerprint(host_key.public_key());

        let config = Arc::new(Config {
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::from_millis(0)),
            keys: vec![host_key],
            inactivity_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ssh server");
        let addr = listener.local_addr().expect("mock ssh local_addr");
        let cancel = CancellationToken::new();
        let loop_cancel = cancel.clone();
        let authorized_keys = Arc::new(authorized_keys);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = loop_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let _ = stream.set_nodelay(true);
                        let cfg = Arc::clone(&config);
                        let handler = MockSshHandler {
                            authorized_keys: Arc::clone(&authorized_keys),
                            sandbox_root: sandbox_root.clone(),
                            channels: HashMap::new(),
                        };
                        tokio::spawn(async move {
                            let _ = server::run_stream(cfg, stream, handler).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            host_fingerprint_sha256,
            cancel,
        }
    }
}

impl Drop for MockSshSftpServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct MockSshHandler {
    authorized_keys: Arc<Vec<PublicKey>>,
    sandbox_root: PathBuf,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl server::Handler for MockSshHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let offered = key.public_key;
        if self.authorized_keys.iter().any(|k| k == offered) {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        let _ = reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel_id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;

        let command = String::from_utf8_lossy(data).into_owned();
        tokio::spawn(async move {
            let trimmed = command.trim();
            if trimmed.contains("sleep ") {
                let _ = channel.data(&b"sleeping\n"[..]).await;
                tokio::time::sleep(Duration::from_secs(15)).await;
                let _ = channel.data(&b"awake\n"[..]).await;
                let _ = channel.exit_status(0).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            } else {
                let out = format!("exec:{trimmed}\n");
                let _ = channel.data(out.as_bytes()).await;
                let _ = channel.exit_status(0).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            }
        });
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;
        let sftp_handler = SandboxSftpHandler::new(self.sandbox_root.clone());
        russh_sftp::server::run(channel.into_stream(), sftp_handler).await;
        Ok(())
    }
}

struct OpenFileEntry {
    file: fs::File,
    path: PathBuf,
}

struct OpenDirEntry {
    entries: Vec<File>,
    sent: bool,
}

struct SandboxSftpHandler {
    root: PathBuf,
    next_id: u64,
    open_files: HashMap<Vec<u8>, OpenFileEntry>,
    open_dirs: HashMap<Vec<u8>, OpenDirEntry>,
}

impl SandboxSftpHandler {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            next_id: 1,
            open_files: HashMap::new(),
            open_dirs: HashMap::new(),
        }
    }

    fn alloc_handle(&mut self) -> SftpHandle {
        let id = self.next_id;
        self.next_id += 1;
        SftpHandle::from(format!("h-{id}"))
    }

    fn resolve_path(&self, raw: &str) -> Result<PathBuf, StatusCode> {
        let trimmed = raw.trim_start_matches('/');
        let mut resolved = self.root.clone();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(part) => resolved.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(StatusCode::PermissionDenied);
                }
            }
        }
        Ok(resolved)
    }

    fn metadata_to_attrs(meta: &fs::Metadata) -> FileAttributes {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as u32);
        let permissions = if meta.is_dir() { 0o040755 } else { 0o100644 };
        FileAttributes {
            size: Some(meta.len()),
            uid: Some(0),
            user: None,
            gid: Some(0),
            group: None,
            permissions: Some(permissions),
            atime: mtime,
            mtime,
        }
    }
}

impl russh_sftp::server::Handler for SandboxSftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.resolve_path(&filename)?;
        let mut opts = OpenOptions::new();
        opts.read(pflags.contains(OpenFlags::READ));
        opts.write(pflags.contains(OpenFlags::WRITE));
        opts.create(pflags.contains(OpenFlags::CREATE));
        opts.truncate(pflags.contains(OpenFlags::TRUNCATE));
        opts.append(pflags.contains(OpenFlags::APPEND));
        let file = opts.open(&path).map_err(|_| StatusCode::NoSuchFile)?;
        let handle = self.alloc_handle();
        let key = handle.as_bytes().to_vec();
        self.open_files.insert(key, OpenFileEntry { file, path });
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let key = handle.as_bytes();
        self.open_files.remove(key);
        self.open_dirs.remove(key);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let entry = self
            .open_files
            .get_mut(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        entry
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len.min(64 * 1024) as usize];
        let n = entry.file.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let entry = self
            .open_files
            .get_mut(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        entry
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        entry
            .file
            .write_all(&data)
            .map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        let meta = fs::metadata(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_to_attrs(&meta),
        })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        let meta = fs::symlink_metadata(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_to_attrs(&meta),
        })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let entry = self
            .open_files
            .get(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        let meta = fs::metadata(&entry.path).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_to_attrs(&meta),
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        let rd = fs::read_dir(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        let mut entries = Vec::new();
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if let Ok(meta) = item.metadata() {
                entries.push(File::new(name, Self::metadata_to_attrs(&meta)));
            }
        }
        let handle = self.alloc_handle();
        let key = handle.as_bytes().to_vec();
        self.open_dirs.insert(
            key,
            OpenDirEntry {
                entries,
                sent: false,
            },
        );
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let entry = self
            .open_dirs
            .get_mut(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        if entry.sent {
            return Err(StatusCode::Eof);
        }
        entry.sent = true;
        Ok(Name {
            id,
            files: entry.entries.clone(),
        })
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        fs::create_dir(&resolved).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let resolved = self.resolve_path(&filename)?;
        fs::remove_file(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let old_res = self.resolve_path(&oldpath)?;
        let new_res = self.resolve_path(&newpath)?;
        fs::rename(&old_res, &new_res).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let raw = path.as_str();
        let normalized = if raw.is_empty() || raw == "." {
            "/".to_owned()
        } else if raw.starts_with('/') {
            raw.to_owned()
        } else {
            format!("/{raw}")
        };
        Ok(Name {
            id,
            files: vec![File::dummy(normalized)],
        })
    }
}

// ---------------------------------------------------------------------------
// HTTP JSON-RPC / WebSocket テストクライアントヘルパー
// ---------------------------------------------------------------------------

async fn rpc_raw(addr: SocketAddr, token: &str, method: &str, params: Value) -> JsonRpcResponse {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))
    .expect("serialize rpc");

    let mut stream = TcpStream::connect(addr).await.expect("connect rpc");
    let req = format!(
        "POST /api/rpc HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.expect("write rpc");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read rpc");
    let text = String::from_utf8(raw).expect("utf8 http response");
    let (_, body_part) = text.split_once("\r\n\r\n").expect("http header/body split");
    serde_json::from_str(body_part).expect("parse json-rpc response")
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Value,
) -> T {
    let resp = rpc_raw(addr, token, method, params).await;
    assert!(
        resp.error.is_none(),
        "RPC {method} failed unexpectedly: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("missing result")).expect("deserialize result")
}

async fn connect_ws(
    addr: SocketAddr,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = format!("ws://{addr}/ws?after_seq_id=0");
    let mut req = url.into_client_request().expect("ws request");
    req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).expect("auth header"),
    );
    let (ws, _) = connect_async(req).await.expect("connect ws");
    ws
}

async fn start_test_daemon(
    data_dir: PathBuf,
    options: DaemonOptions,
) -> (RunningDaemon, Arc<InMemorySecretStore>) {
    let secret_store = Arc::new(InMemorySecretStore::new());
    let opts = DaemonOptions {
        secret_store: Some(Arc::clone(&secret_store) as Arc<dyn SecretStore>),
        ..options
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    };
    let daemon = start_daemon_with_options(config, Vec::new(), opts)
        .await
        .expect("start m4 test daemon");
    (daemon, secret_store)
}

fn generate_ed25519_keypair() -> (String, PublicKey) {
    let priv_key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519)
        .expect("generate client key");
    let pub_key = priv_key.public_key().clone();
    let pem = priv_key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .expect("encode openssh pem")
        .to_string();
    (pem, pub_key)
}

async fn create_target_sqlite_db(path: &Path) {
    let url = format!("sqlite://{}?mode=rwc", path.to_string_lossy());
    let pool = SqlitePool::connect(&url).await.expect("connect target db");
    sqlx::query(
        "CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, qty INTEGER NOT NULL);",
    )
    .execute(&pool)
    .await
    .expect("create items table");
    sqlx::query("INSERT INTO items (name, qty) VALUES ('alpha', 10), ('beta', 20);")
        .execute(&pool)
        .await
        .expect("seed items");
    pool.close().await;
}

// ---------------------------------------------------------------------------
// シナリオ 1 & 2 & 4 & 7: Lease 競合 / FIFO / Canvas LeaseWait / session.stop /
// Revoke 即時遮断・Fencing 拒否 / AskAttention force_revoke_holder / 秘密情報ゼロ漏洩
// ---------------------------------------------------------------------------

#[tokio::test]
async fn m4_e2e_lease_fifo_canvas_revoke_fencing_ask_attention_and_secret_masking() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("workspace");
    let sandbox_dir = tmp.path().join("ssh_sandbox");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");
    fs::create_dir_all(&sandbox_dir).expect("create sandbox_dir");

    let (client_pem, client_pub) = generate_ed25519_keypair();
    let mock_ssh = MockSshSftpServer::start(vec![client_pub], sandbox_dir.clone()).await;

    let (daemon, _secrets) = start_test_daemon(data_dir.clone(), DaemonOptions::default()).await;
    let mut ws = connect_ws(daemon.addr, &daemon.token).await;

    // 0. remote.preset.list 動作確認
    let presets: CloudPresetListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_PRESET_LIST,
        json!({}),
    )
    .await;
    assert!(presets.presets.len() >= 3);

    // 1. Workspace & 2 Sessions 作成
    let workspace: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({ "name": "m4-ws", "root_path": ws_dir.to_string_lossy() }),
    )
    .await;
    let sess_a: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({ "workspace_id": workspace.workspace_id, "driver_id": "nexum-harness", "title": "Session A" }),
    )
    .await;
    let sess_b: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({ "workspace_id": workspace.workspace_id, "driver_id": "nexum-harness", "title": "Session B" }),
    )
    .await;

    // 2. Remote Target 作成（KeyringPrivateKey + PinnedSha256）& 接続テスト
    let target: RemoteTargetRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_CREATE,
        json!({
            "workspace_id": workspace.workspace_id,
            "name": "mock-ssh-node",
            "transport": "direct_ssh",
            "host": "127.0.0.1",
            "port": mock_ssh.addr.port(),
            "default_os_user": "deploy",
            "host_key_policy": {
                "kind": "pinned_sha256",
                "fingerprint": mock_ssh.host_fingerprint_sha256,
            },
            "private_key_pem": client_pem,
        }),
    )
    .await;
    assert!(matches!(
        target.auth,
        RemoteAuthConfig::KeyringPrivateKey { .. }
    ));

    let test_res: RemoteTargetTestResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_TEST,
        json!({ "target_id": target.target_id }),
    )
    .await;
    assert!(test_res.reachable, "test_connection failed: {test_res:?}");

    // 3. Session A がリース取得 (Active, epoch=1)、Session B が競合取得 (Queued, pos=1)
    let acq_a: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target.target_id,
            "workspace_id": workspace.workspace_id,
            "session_id": sess_a.session_id,
            "holder_label": "Session A",
            "conflict_policy": "auto_queue",
        }),
    )
    .await;
    assert_eq!(acq_a.lease.state, LeaseState::Active);
    let token_a = acq_a.token.clone().expect("active lease token");
    assert_eq!(token_a.lease_epoch, 1);

    let acq_b: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target.target_id,
            "workspace_id": workspace.workspace_id,
            "session_id": sess_b.session_id,
            "holder_label": "Session B",
            "conflict_policy": "auto_queue",
        }),
    )
    .await;
    assert_eq!(acq_b.lease.state, LeaseState::Queued);
    assert_eq!(acq_b.queue_position, Some(1));

    // 4. Canvas 投影検証: Session B は LeaseWait 紫トーン + WorkflowLeaseBadge(Queued, pos=1)
    let graph: CanvasGetGraphResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "canvas.get_graph",
        json!({ "workspace_id": workspace.workspace_id }),
    )
    .await;
    let node_a = graph
        .nodes
        .iter()
        .find(|n| n.session_id.as_deref() == Some(&sess_a.session_id))
        .expect("node A");
    let node_b = graph
        .nodes
        .iter()
        .find(|n| n.session_id.as_deref() == Some(&sess_b.session_id))
        .expect("node B");
    assert_eq!(
        node_a.lease_badge.as_ref().map(|b| b.state),
        Some(LeaseState::Active)
    );
    assert_eq!(node_b.tone, WorkflowNodeTone::LeaseWait);
    assert_eq!(
        node_b.lease_badge.as_ref().map(|b| b.queue_position),
        Some(Some(1))
    );

    // 5. Session A で SFTP 往復 & 秘密情報入りコマンド実行（監査ログマスク検証）
    let canary_secret = "API_KEY=canary_m4_secret_987654321";
    let exec_res: RemoteExecResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_EXEC,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "command": format!("echo {canary_secret}"),
        }),
    )
    .await;
    assert_eq!(exec_res.exit_code, 0);

    let _: SftpMutationResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::SFTP_MKDIR,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "path": "/sub",
        }),
    )
    .await;
    let orig_bytes = b"original-protected-content";
    let _: SftpWriteFileResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::SFTP_WRITE_FILE,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "path": "/sub/protected.txt",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(orig_bytes),
        }),
    )
    .await;
    let read_res: SftpReadFileResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::SFTP_READ_FILE,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "path": "/sub/protected.txt",
        }),
    )
    .await;
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&read_res.content_base64)
            .unwrap(),
        orig_bytes
    );
    let listed: SftpListDirResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::SFTP_LIST_DIR,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "path": "/sub",
        }),
    )
    .await;
    assert!(listed.entries.iter().any(|e| e.name == "protected.txt"));
    let stat_entry: SftpEntry = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::SFTP_STAT,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "path": "/sub/protected.txt",
        }),
    )
    .await;
    assert_eq!(stat_entry.size_bytes, orig_bytes.len() as u64);

    // 6. 長時間実行中の remote.exec (sleep 15) を裏で走らせたまま lease.revoke で即時遮断！
    let addr_bg = daemon.addr;
    let token_bg = daemon.token.clone();
    let target_id_bg = target.target_id.clone();
    let token_a_bg = token_a.clone();
    let long_exec_task = tokio::spawn(async move {
        rpc_raw(
            addr_bg,
            &token_bg,
            rpc_methods::REMOTE_EXEC,
            json!({
                "target_id": target_id_bg,
                "os_user": "deploy",
                "scope": "*",
                "lease_token": token_a_bg,
                "command": "sleep 15",
            }),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let revoke_res: LeaseRevokeResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_REVOKE,
        json!({ "lease_id": acq_a.lease.lease_id, "reason": "operator revoke" }),
    )
    .await;
    assert_eq!(revoke_res.revoked.state, LeaseState::Revoked);
    assert_eq!(revoke_res.promoted_leases.len(), 1);
    assert_eq!(revoke_res.promoted_leases[0].lease_id, acq_b.lease.lease_id);
    assert_eq!(revoke_res.promoted_leases[0].state, LeaseState::Active);
    let token_b = LeaseToken {
        lease_id: revoke_res.promoted_leases[0].lease_id.clone(),
        lease_epoch: revoke_res.promoted_leases[0].lease_epoch,
    };
    assert!(token_b.lease_epoch > token_a.lease_epoch);

    // 実行中だった sleep 15 が 15 秒待たずに即座に中断完了することを確認
    let long_exec_resp = tokio::time::timeout(Duration::from_secs(3), long_exec_task)
        .await
        .expect("long exec must be preempted immediately upon revoke")
        .expect("join long exec");
    assert!(
        long_exec_resp.error.is_some(),
        "preempted exec must return error: {long_exec_resp:?}"
    );

    // 旧エポック token_a での remote.exec / sftp.write_file が LeaseFencingRejected で完全拒否されること
    let fenced_exec = rpc_raw(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_EXEC,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "command": "echo should-not-run",
        }),
    )
    .await;
    assert_eq!(
        fenced_exec.error.as_ref().map(|e| e.code),
        Some(ErrorCode::LeaseFencingRejected)
    );

    let fenced_write = rpc_raw(
        daemon.addr,
        &daemon.token,
        rpc_methods::SFTP_WRITE_FILE,
        json!({
            "target_id": target.target_id,
            "os_user": "deploy",
            "scope": "*",
            "lease_token": token_a,
            "path": "/sub/protected.txt",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(b"CORRUPTED"),
        }),
    )
    .await;
    assert_eq!(
        fenced_write.error.as_ref().map(|e| e.code),
        Some(ErrorCode::LeaseFencingRejected)
    );
    // サンドボックス上のファイルが一切改変されていないことを検証
    let on_disk = fs::read(sandbox_dir.join("sub").join("protected.txt")).expect("read sandbox");
    assert_eq!(on_disk, orig_bytes);

    // 7. conflict_policy == AskAttention -> AttentionKind::LeaseConflict 起票 -> force_revoke_holder で即時昇格
    let sess_c: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({ "workspace_id": workspace.workspace_id, "driver_id": "nexum-harness", "title": "Session C" }),
    )
    .await;
    let acq_c: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target.target_id,
            "workspace_id": workspace.workspace_id,
            "session_id": sess_c.session_id,
            "holder_label": "Session C",
            "conflict_policy": "ask_attention",
        }),
    )
    .await;
    assert_eq!(acq_c.lease.state, LeaseState::Queued);
    let conflict_att_id = acq_c
        .conflict_attention_id
        .clone()
        .expect("AskAttention must create LeaseConflict attention");

    let att_list: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        json!({ "workspace_id": workspace.workspace_id, "status": "pending" }),
    )
    .await;
    let att_item = att_list
        .items
        .iter()
        .find(|i| i.attention_id == conflict_att_id)
        .expect("LeaseConflict attention item");
    assert_eq!(att_item.kind, AttentionKind::LeaseConflict);

    // force_revoke_holder を選択 -> Session B が強制回収され Session C が即時 Active 昇格
    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        json!({
            "attention_id": conflict_att_id,
            "decision": { "kind": "select_option", "option_id": "force_revoke_holder" },
        }),
    )
    .await;
    let queue_after: LeaseQueueSnapshot = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_QUEUE,
        json!({ "target_id": target.target_id, "os_user": "deploy" }),
    )
    .await;
    assert_eq!(queue_after.active_leases.len(), 1);
    assert_eq!(queue_after.active_leases[0].lease_id, acq_c.lease.lease_id);
    assert!(queue_after.queued_leases.is_empty());

    // 8. session.stop で保持リース自動解放 & 後続待機者自動昇格
    let sess_d: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({ "workspace_id": workspace.workspace_id, "driver_id": "nexum-harness", "title": "Session D" }),
    )
    .await;
    let acq_d: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target.target_id,
            "workspace_id": workspace.workspace_id,
            "session_id": sess_d.session_id,
            "holder_label": "Session D",
            "conflict_policy": "auto_queue",
        }),
    )
    .await;
    assert_eq!(acq_d.lease.state, LeaseState::Queued);

    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.stop",
        json!({ "session_id": sess_c.session_id }),
    )
    .await;
    let queue_final: LeaseQueueSnapshot = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_QUEUE,
        json!({ "target_id": target.target_id, "os_user": "deploy" }),
    )
    .await;
    assert_eq!(queue_final.active_leases.len(), 1);
    assert_eq!(queue_final.active_leases[0].lease_id, acq_d.lease.lease_id);

    // 9. 監査ログの秘密情報マスク & WS イベントゼロ漏洩検証
    let audits: RemoteAuditListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_AUDIT_LIST,
        json!({ "target_id": target.target_id, "limit": 50 }),
    )
    .await;
    assert!(
        audits
            .entries
            .iter()
            .any(|e| e.outcome == RemoteAuditOutcome::Fenced)
    );
    for entry in &audits.entries {
        assert!(
            !entry
                .command_or_path_masked
                .contains("canary_m4_secret_987654321"),
            "canary secret leaked into audit log: {}",
            entry.command_or_path_masked
        );
    }

    // WS バッファをドレインして平文漏洩ゼロを確認
    let mut saw_lease_updated = false;
    let mut saw_audit_logged = false;
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_millis(150), ws.next()).await
    {
        if let tungstenite::Message::Text(text) = msg {
            assert!(
                !text.contains("canary_m4_secret_987654321"),
                "canary secret leaked into WS event: {text}"
            );
            if let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text) {
                match env.event {
                    DaemonEvent::LeaseUpdated { .. } => saw_lease_updated = true,
                    DaemonEvent::RemoteAuditLogged { .. } => saw_audit_logged = true,
                    _ => {}
                }
            }
        }
    }
    assert!(saw_lease_updated);
    assert!(saw_audit_logged);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// ---------------------------------------------------------------------------
// シナリオ 3: GracePeriod 猶予 -> heartbeat 復帰 & 猶予満了後の自動解放・次順位昇格
// ---------------------------------------------------------------------------

#[tokio::test]
async fn m4_e2e_grace_period_heartbeat_recovery_and_expiry_promotion() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");

    let opts = DaemonOptions {
        lease_reaper_interval: Some(Duration::from_millis(50)),
        ..DaemonOptions::default()
    };
    let (daemon, _secrets) = start_test_daemon(data_dir, opts).await;

    let workspace: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({ "name": "grace-ws", "root_path": ws_dir.to_string_lossy() }),
    )
    .await;
    let target: RemoteTargetRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_CREATE,
        json!({
            "workspace_id": workspace.workspace_id,
            "name": "grace-host",
            "transport": "direct_ssh",
            "host": "127.0.0.1",
            "port": 2222,
            "default_os_user": "ops",
            "default_ttl_ms": 200,
            "default_grace_period_ms": 800,
        }),
    )
    .await;

    // 1. 短い TTL (200ms) + 猶予 (800ms) で取得
    let acq1: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target.target_id,
            "workspace_id": workspace.workspace_id,
            "holder_label": "holder-1",
            "ttl_ms": 200,
            "grace_period_ms": 800,
        }),
    )
    .await;
    let token1 = acq1.token.expect("token1");

    // 2. TTL 超過後に GracePeriod へ遷移することを待機検証
    let mut moved_to_grace = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let list: LeaseListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            rpc_methods::LEASE_LIST,
            json!({ "target_id": target.target_id, "include_ended": true }),
        )
        .await;
        if list
            .leases
            .iter()
            .any(|l| l.lease_id == token1.lease_id && l.state == LeaseState::GracePeriod)
        {
            moved_to_grace = true;
            break;
        }
    }
    assert!(moved_to_grace, "lease should transition to GracePeriod");

    // 3. 猶予内に heartbeat で Active 復帰！
    let recovered: LeaseRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_HEARTBEAT,
        json!({ "token": token1, "extend_ttl_ms": 180 }),
    )
    .await;
    assert_eq!(recovered.state, LeaseState::Active);

    // 4. 待機者 2 をキュー投入し、猶予満了後に自動 Expired -> 待機者 2 自動昇格を検証
    let acq2: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target.target_id,
            "workspace_id": workspace.workspace_id,
            "holder_label": "holder-2",
            "conflict_policy": "auto_queue",
            "ttl_ms": 10000,
            "grace_period_ms": 1000,
        }),
    )
    .await;
    assert_eq!(acq2.lease.state, LeaseState::Queued);

    let mut promoted = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(75)).await;
        let queue: LeaseQueueSnapshot = rpc_ok(
            daemon.addr,
            &daemon.token,
            rpc_methods::LEASE_QUEUE,
            json!({ "target_id": target.target_id, "os_user": "ops" }),
        )
        .await;
        if queue
            .active_leases
            .iter()
            .any(|l| l.lease_id == acq2.lease.lease_id)
        {
            promoted = true;
            break;
        }
    }
    assert!(
        promoted,
        "holder-2 must be promoted automatically after holder-1 grace period expires"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// ---------------------------------------------------------------------------
// シナリオ 5 & 7: 対象 SQLite DB の classify / inspect / ReadOnly / WriteGated
// 承認ゲート（ApproveOnce 1 回実行・TOCTOU 改ざん拒否・Deny 未実行・PW ゼロ漏洩）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn m4_e2e_db_inspector_classify_approval_gate_toctou_and_password_isolation() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");
    let target_db_path = tmp.path().join("target_app.db");
    create_target_sqlite_db(&target_db_path).await;

    let (daemon, _secrets) = start_test_daemon(data_dir.clone(), DaemonOptions::default()).await;
    let workspace: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({ "name": "db-ws", "root_path": ws_dir.to_string_lossy() }),
    )
    .await;

    // 1. DB プロファイル作成（秘密パスワード付き -> DB・イベント・レスポンスに平文漏洩禁止）
    let canary_pw = "SuperSecretDbPass_M4_Canary_42!";
    let profile: DbProfileRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_PROFILE_CREATE,
        json!({
            "workspace_id": workspace.workspace_id,
            "name": "local-app-sqlite",
            "engine": "sqlite",
            "database_name": "target_app",
            "sqlite_path": target_db_path.to_string_lossy(),
            "password": canary_pw,
        }),
    )
    .await;
    assert!(profile.password_keyring_ref.is_some());
    assert!(!serde_json::to_string(&profile).unwrap().contains(canary_pw));

    // 2. db.classify_sql 検証
    let ro_class: SqlClassification = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_CLASSIFY_SQL,
        json!({ "engine": "sqlite", "sql": "SELECT id, name FROM items ORDER BY id" }),
    )
    .await;
    assert!(matches!(ro_class, SqlClassification::ReadOnly { .. }));

    let wg_class: SqlClassification = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_CLASSIFY_SQL,
        json!({ "engine": "sqlite", "sql": "DROP TABLE items" }),
    )
    .await;
    assert!(matches!(wg_class, SqlClassification::WriteGated { .. }));

    // 3. db.inspect_schema 検証
    let schema: DbSchemaSnapshot = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_INSPECT_SCHEMA,
        json!({ "profile_id": profile.profile_id }),
    )
    .await;
    assert!(schema.tables.iter().any(|t| t.name == "items"));

    // 4. ReadOnly SELECT 即時実行
    let ro_out: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": profile.profile_id,
            "sql": "SELECT name, qty FROM items ORDER BY id",
        }),
    )
    .await;
    match ro_out {
        DbQueryOutcome::Executed { rows, .. } => assert_eq!(rows.len(), 2),
        other => panic!("expected Executed, got {other:?}"),
    }

    // 5. WriteGated INSERT -> ApprovalPending -> ApproveOnce -> 改ざん SQL 拒否 -> 正当 SQL 1 回実行 -> 再利用拒否
    let insert_sql = "INSERT INTO items (name, qty) VALUES ('gamma', 30)";
    let pending: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({ "profile_id": profile.profile_id, "sql": insert_sql }),
    )
    .await;
    let attention_id = match pending {
        DbQueryOutcome::ApprovalPending { attention_id, .. } => attention_id,
        other => panic!("expected ApprovalPending, got {other:?}"),
    };

    // ApproveOnce 承認
    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        json!({ "attention_id": attention_id, "decision": { "kind": "approve" } }),
    )
    .await;

    // 改ざん SQL（TOCTOU）は拒否されること
    let tampered = rpc_raw(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": profile.profile_id,
            "sql": "DROP TABLE items",
            "approval_attention_id": attention_id,
        }),
    )
    .await;
    assert!(tampered.error.is_some(), "tampered SQL must be rejected");

    // 元の SQL は 1 回だけ実行成功すること
    let exec_write: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": profile.profile_id,
            "sql": insert_sql,
            "approval_attention_id": attention_id,
        }),
    )
    .await;
    assert!(matches!(exec_write, DbQueryOutcome::Executed { .. }));

    // 承認トークンの再利用は拒否されること
    let replay = rpc_raw(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": profile.profile_id,
            "sql": insert_sql,
            "approval_attention_id": attention_id,
        }),
    )
    .await;
    assert!(replay.error.is_some(), "reused approval token must fail");

    // 6. Deny 拒否時に DROP TABLE が未実行であること
    let drop_sql = "DROP TABLE items";
    let drop_pending: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({ "profile_id": profile.profile_id, "sql": drop_sql }),
    )
    .await;
    let drop_att_id = match drop_pending {
        DbQueryOutcome::ApprovalPending { attention_id, .. } => attention_id,
        other => panic!("expected ApprovalPending, got {other:?}"),
    };
    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        json!({ "attention_id": drop_att_id, "decision": { "kind": "deny", "reason": "unsafe" } }),
    )
    .await;
    let denied_exec = rpc_raw(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": profile.profile_id,
            "sql": drop_sql,
            "approval_attention_id": drop_att_id,
        }),
    )
    .await;
    assert!(denied_exec.error.is_some());

    // テーブルが健在で 3 行（alpha, beta, gamma）存在することを確認
    let verify_out: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({ "profile_id": profile.profile_id, "sql": "SELECT COUNT(*) FROM items" }),
    )
    .await;
    match verify_out {
        DbQueryOutcome::Executed { rows, .. } => assert_eq!(rows[0][0], json!(3)),
        other => panic!("expected Executed, got {other:?}"),
    }

    // 7. state.db に DB パスワード平文が一切含まれていないことを検証
    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");

    let state_db_bytes = fs::read(data_dir.join("state.db")).expect("read state.db");
    assert!(
        !state_db_bytes
            .windows(canary_pw.len())
            .any(|w| w == canary_pw.as_bytes()),
        "DB password plaintext must NEVER appear in state.db"
    );
}

// ---------------------------------------------------------------------------
// シナリオ 6: ExecutionTarget::SshLease ツール実行 & 内蔵 DB MCP ツール E2E
// ---------------------------------------------------------------------------

#[tokio::test]
async fn m4_e2e_harness_ssh_lease_tools_and_builtin_db_mcp_tools() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("workspace");
    let sandbox_dir = tmp.path().join("ssh_sandbox");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");
    fs::create_dir_all(&sandbox_dir).expect("create sandbox_dir");

    // --- Part A: ExecutionTarget::SshLease の BuiltinToolExecutor フェンシング実行検証 ---
    let (client_pem, client_pub) = generate_ed25519_keypair();
    let mock_ssh = MockSshSftpServer::start(vec![client_pub], sandbox_dir.clone()).await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("rem_key_test", client_pem.into())
        .expect("set key");
    let (lease_engine, _lease_store) = LeaseEngine::in_memory("dmn_test");
    let lease_engine = Arc::new(lease_engine);
    let target_record = RemoteTargetRecord {
        target_id: "tgt_ssh".to_owned(),
        workspace_id: None,
        name: "ssh-tool-host".to_owned(),
        transport: RemoteTransportKind::DirectSsh,
        host: "127.0.0.1".to_owned(),
        port: mock_ssh.addr.port(),
        default_os_user: "deploy".to_owned(),
        allow_subscopes: false,
        default_conflict_policy: LeaseConflictPolicy::AutoQueue,
        default_ttl_ms: 60_000,
        default_grace_period_ms: 5_000,
        auth: RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "rem_key_test".to_owned(),
        },
        host_key_policy: HostKeyPolicy::PinnedSha256 {
            fingerprint: mock_ssh.host_fingerprint_sha256.clone(),
        },
        jump_target_id: None,
        proxy_command_argv: Vec::new(),
        cloud_preset_id: None,
        cloud_params: Default::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
    };
    let target_resolver = Arc::new(InMemoryTargetResolver::new());
    target_resolver.upsert(target_record);

    let remote_mgr = Arc::new(FencedRemoteManager::new(
        RemoteManagerConfig::new(tmp.path().join("remote_data")),
        Arc::clone(&lease_engine) as Arc<dyn nexum_core::lease::LeaseFenceVerifier>,
        target_resolver,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
    ));
    lease_engine
        .register_observer(Arc::clone(&remote_mgr) as Arc<dyn nexum_core::lease::LeaseFenceObserver>)
        .await;

    let acq = lease_engine
        .acquire(
            LeaseAcquireRequest {
                lease_id: "lse_harness_1".to_owned(),
                target_id: "tgt_ssh".to_owned(),
                os_user: "deploy".to_owned(),
                scope: "*".to_owned(),
                owner_daemon_id: "dmn_test".to_owned(),
                workspace_id: None,
                session_id: None,
                holder_label: "harness".to_owned(),
                conflict_policy: LeaseConflictPolicy::FailFast,
                conflict_attention_id: None,
                ttl_ms: 60_000,
                grace_period_ms: 5_000,
                allow_subscopes: Some(false),
            },
            1_000,
        )
        .await
        .expect("acquire lease");
    let token = acq.token.expect("active token");

    let mut tool_ctx = ToolExecutionContext::local(ws_dir.clone(), ws_dir.clone());
    tool_ctx.target = ExecutionTarget::SshLease {
        target_id: "tgt_ssh".to_owned(),
        os_user: "deploy".to_owned(),
        working_dir: "/srv/app".to_owned(),
        lease: token.clone(),
    };
    tool_ctx.remote_exec_port =
        Some(Arc::clone(&remote_mgr) as Arc<dyn nexum_core::lease::RemoteTargetExecPort>);

    let executor = BuiltinToolExecutor::with_all_tools(tool_ctx);
    let ok_out = executor
        .execute_tool(ToolCallRequest {
            call_id: "call_1".to_owned(),
            tool_name: "shell_exec".to_owned(),
            arguments_json: json!({ "command": "echo hello-from-ssh" }).to_string(),
        })
        .await
        .expect("ssh shell_exec should succeed");
    assert!(!ok_out.is_error);
    assert!(ok_out.content.contains("hello-from-ssh"));

    // リース強制回収後は旧エポックが即座に LeaseFencingRejected で拒否されること
    lease_engine
        .revoke(&token.lease_id, Some("test fence"), 2_000)
        .await
        .expect("revoke lease");
    let fenced_err = executor
        .execute_tool(ToolCallRequest {
            call_id: "call_2".to_owned(),
            tool_name: "shell_exec".to_owned(),
            arguments_json: json!({ "command": "echo must-be-fenced" }).to_string(),
        })
        .await
        .expect_err("stale epoch must be rejected");
    assert_eq!(fenced_err.error_code(), ErrorCode::LeaseFencingRejected);
    remote_mgr.shutdown_all().await;

    // --- Part B: nexumd + nexum-harness 内蔵 DB MCP ツール (nexum_db_schema / nexum_db_query) ---
    let target_db_path = tmp.path().join("mcp_target.db");
    create_target_sqlite_db(&target_db_path).await;

    // スクリプト応答:
    // 1. nexum_db_schema を呼ぶ -> 2. nexum_db_query (WriteGated INSERT) を呼ぶ -> 3. 完了テキストを返す
    // (profile_id は起動後に差し替えるため、共有スロット経由で渡す)
    let profile_id_slot = Arc::new(AsyncMutex::new(String::new()));
    struct DynamicDbMcpTransport {
        profile_id_slot: Arc<AsyncMutex<String>>,
        step: StdMutex<usize>,
    }
    #[async_trait]
    impl LlmTransport for DynamicDbMcpTransport {
        async fn stream_chat(
            &self,
            _request: LlmChatRequest,
        ) -> Result<LlmDeltaStream, HarnessError> {
            let pid = self.profile_id_slot.lock().await.clone();
            let step = {
                let mut g = self.step.lock().unwrap();
                let cur = *g;
                *g += 1;
                cur
            };
            let deltas = match step {
                0 => vec![
                    LlmStreamDelta::ToolCallRequested {
                        call: ToolCallRequest {
                            call_id: "db_schema_1".to_owned(),
                            tool_name: "nexum_db_schema".to_owned(),
                            arguments_json: json!({ "profile_id": pid }).to_string(),
                        },
                    },
                    LlmStreamDelta::Usage {
                        usage: LlmTokenUsage {
                            input_tokens: 10,
                            output_tokens: 10,
                            estimated_cost_usd: 0.0,
                        },
                    },
                    LlmStreamDelta::Done,
                ],
                1 => vec![
                    LlmStreamDelta::ToolCallRequested {
                        call: ToolCallRequest {
                            call_id: "db_query_1".to_owned(),
                            tool_name: "nexum_db_query".to_owned(),
                            arguments_json: json!({
                                "profile_id": pid,
                                "sql": "INSERT INTO items (name, qty) VALUES ('mcp_added', 99)"
                            })
                            .to_string(),
                        },
                    },
                    LlmStreamDelta::Done,
                ],
                _ => vec![
                    LlmStreamDelta::TextDelta {
                        delta: "db mcp workflow completed".to_owned(),
                    },
                    LlmStreamDelta::Done,
                ],
            };
            Ok(Box::pin(futures_util::stream::iter(
                deltas.into_iter().map(Ok),
            )))
        }
    }

    let transport = Arc::new(DynamicDbMcpTransport {
        profile_id_slot: Arc::clone(&profile_id_slot),
        step: StdMutex::new(0),
    });

    let (daemon, daemon_secrets) = start_test_daemon(
        data_dir,
        DaemonOptions {
            harness_transport_override: Some(transport),
            ..DaemonOptions::default()
        },
    )
    .await;
    daemon_secrets
        .set_provider_key("openai", "sk-test-dummy-no-billing".into())
        .expect("set dummy openai key");

    let workspace: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({ "name": "mcp-db-ws", "root_path": ws_dir.to_string_lossy() }),
    )
    .await;
    let profile: DbProfileRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_PROFILE_CREATE,
        json!({
            "workspace_id": workspace.workspace_id,
            "name": "mcp-sqlite",
            "engine": "sqlite",
            "database_name": "mcp_target",
            "sqlite_path": target_db_path.to_string_lossy(),
        }),
    )
    .await;
    *profile_id_slot.lock().await = profile.profile_id.clone();

    let session: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": workspace.workspace_id,
            "driver_id": "nexum-harness",
            "title": "DB MCP Agent",
        }),
    )
    .await;

    let mut ws = connect_ws(daemon.addr, &daemon.token).await;

    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        json!({
            "session_id": session.session_id,
            "prompt": "Inspect schema and insert a row",
        }),
    )
    .await;

    // nexum_db_schema は無承認で通過し、nexum_db_query の WriteGated INSERT で AttentionCreated が届くのを待つ
    let mut sql_attention_id: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(tungstenite::Message::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(200), ws.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text)
            && let DaemonEvent::AttentionCreated { item } = env.event
            && item.kind == AttentionKind::ToolApproval
        {
            sql_attention_id = Some(item.attention_id);
            break;
        }
    }
    let att_id = sql_attention_id.expect("nexum_db_query WriteGated must raise ToolApproval");

    // ApproveOnce 解決 -> 待機していた nexum_db_query が 1 回だけ実行され、ターンが完走すること
    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        json!({ "attention_id": att_id, "decision": { "kind": "approve" } }),
    )
    .await;

    let mut turn_finished = false;
    let finish_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < finish_deadline {
        if let Ok(Some(Ok(tungstenite::Message::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(200), ws.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text)
            && let DaemonEvent::AgentEvent {
                event: nexum_contracts::NormalizedAgentEvent::TurnFinished { .. },
                ..
            } = env.event
        {
            turn_finished = true;
            break;
        }
    }
    assert!(turn_finished, "harness turn with DB MCP tools must finish");

    // 実際に mcp_added 行が対象 SQLite DB へ挿入されていることを検証
    let verify_out: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": profile.profile_id,
            "sql": "SELECT name, qty FROM items WHERE name = 'mcp_added'",
        }),
    )
    .await;
    match verify_out {
        DbQueryOutcome::Executed { rows, .. } => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0][0], json!("mcp_added"));
            assert_eq!(rows[0][1], json!(99));
        }
        other => panic!("expected Executed, got {other:?}"),
    }

    // Attention が Resolved になっていることも検証
    let resolved_list: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        json!({ "workspace_id": workspace.workspace_id, "status": "resolved" }),
    )
    .await;
    assert!(
        resolved_list
            .items
            .iter()
            .any(|i| i.attention_id == att_id && i.status == AttentionStatus::Resolved)
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// ---------------------------------------------------------------------------
// シナリオ 7: M4 Wave 3 反証レビュー回帰テスト（B2/B3/B4/B5/B7 + 改善 1/2/5/6）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn m4_e2e_regression_b2_b3_b4_b5_b7_and_improvements() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws1_dir = tmp.path().join("ws1");
    let ws2_dir = tmp.path().join("ws2");
    let sandbox_dir = tmp.path().join("ssh_sandbox");
    fs::create_dir_all(&ws1_dir).expect("create ws1");
    fs::create_dir_all(&ws2_dir).expect("create ws2");
    fs::create_dir_all(&sandbox_dir).expect("create sandbox");

    let (client_pem, client_pub) = generate_ed25519_keypair();
    let mock_ssh = MockSshSftpServer::start(vec![client_pub], sandbox_dir.clone()).await;

    // B4 前提: owner_daemon_id 未指定で起動 -> <data_dir>/daemon.id が永続化される
    let (daemon, secrets) = start_test_daemon(data_dir.clone(), DaemonOptions::default()).await;
    let persisted_daemon_id =
        fs::read_to_string(data_dir.join("daemon.id")).expect("daemon.id must be persisted");
    assert!(!persisted_daemon_id.trim().is_empty());

    let ws1: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({ "name": "ws-one", "root_path": ws1_dir.to_string_lossy() }),
    )
    .await;
    let ws2: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({ "name": "ws-two", "root_path": ws2_dir.to_string_lossy() }),
    )
    .await;

    // --- B2: SQLite プロファイル作成時に database_name 空ならファイル名ステムを自動補完 ---
    let target_db_path = tmp.path().join("inventory_app.sqlite");
    create_target_sqlite_db(&target_db_path).await;

    let sqlite_profile: DbProfileRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_PROFILE_CREATE,
        json!({
            "workspace_id": ws1.workspace_id,
            "name": "Local SQLite",
            "engine": "sqlite",
            "database_name": "",
            "sqlite_path": target_db_path.to_string_lossy(),
            "password": "ws1-db-secret-value",
        }),
    )
    .await;
    assert_eq!(sqlite_profile.database_name, "inventory_app");

    // ws2 にも DB プロファイルを作成（ws1 削除時に巻き添え削除されないことの確認用）
    let ws2_profile: DbProfileRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_PROFILE_CREATE,
        json!({
            "workspace_id": ws2.workspace_id,
            "name": "WS2 SQLite",
            "engine": "sqlite",
            "database_name": "",
            "sqlite_path": target_db_path.to_string_lossy(),
            "password": "ws2-db-secret-value",
        }),
    )
    .await;
    assert!(
        secrets
            .get_provider_key(ws2_profile.password_keyring_ref.as_deref().unwrap())
            .unwrap()
            .is_some()
    );

    // --- B3: SQL 承認カードで ApproveAlways を InvalidParams で拒否 ---
    let write_out: DbQueryOutcome = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::DB_QUERY,
        json!({
            "profile_id": sqlite_profile.profile_id,
            "sql": "INSERT INTO items (name, qty) VALUES ('b3_row', 7)",
        }),
    )
    .await;
    let sql_att_id = match write_out {
        DbQueryOutcome::ApprovalPending { attention_id, .. } => attention_id,
        other => panic!("expected ApprovalPending, got {other:?}"),
    };
    let approve_always_resp = rpc_raw(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        json!({
            "attention_id": sql_att_id,
            "decision": { "kind": "approve_always" }
        }),
    )
    .await;
    let err = approve_always_resp
        .error
        .expect("ApproveAlways on SQL approval must be rejected");
    assert_eq!(err.code, ErrorCode::InvalidParams);

    // --- 改善 2: session.list から内部アンカーセッション (driver_id == "system") を除外 ---
    let session_list: nexum_contracts::SessionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.list",
        json!({ "workspace_id": ws1.workspace_id }),
    )
    .await;
    assert!(
        !session_list
            .sessions
            .iter()
            .any(|s| s.driver_id == "system" || s.session_id.starts_with("sys_attn_")),
        "system anchor session must be hidden from session.list"
    );

    // --- 改善 6: private_key_pem + passphrase 同時指定で不要 rem_pass_* を残さず、update 認証切替で旧キー削除 ---
    let target_ws1: RemoteTargetRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_CREATE,
        json!({
            "workspace_id": ws1.workspace_id,
            "name": "ws1-ssh",
            "transport": "direct_ssh",
            "host": "127.0.0.1",
            "port": mock_ssh.addr.port(),
            "default_os_user": "deploy",
            "allow_subscopes": true,
            "default_conflict_policy": "ask_attention",
            "auth": { "kind": "ssh_agent" },
            "private_key_pem": client_pem,
            "passphrase": "unused-passphrase-for-keyring-pem",
            "host_key_policy": {
                "kind": "pinned_sha256",
                "fingerprint": mock_ssh.host_fingerprint_sha256
            }
        }),
    )
    .await;
    let rem_key_ref = format!("rem_key_{}", target_ws1.target_id.to_ascii_lowercase());
    let rem_pass_ref = format!("rem_pass_{}", target_ws1.target_id.to_ascii_lowercase());
    assert!(secrets.get_provider_key(&rem_key_ref).unwrap().is_some());
    assert!(
        secrets.get_provider_key(&rem_pass_ref).unwrap().is_none(),
        "unused rem_pass_* must not be written when auth becomes KeyringPrivateKey"
    );

    // PrivateKeyFile + passphrase へ切替 -> 旧 rem_key_* が削除され rem_pass_* が作成されること
    let _: RemoteTargetRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_UPDATE,
        json!({
            "target_id": target_ws1.target_id,
            "auth": {
                "kind": "private_key_file",
                "key_path": "/tmp/dummy_key"
            },
            "passphrase": "file-key-passphrase"
        }),
    )
    .await;
    assert!(
        secrets.get_provider_key(&rem_key_ref).unwrap().is_none(),
        "old rem_key_* must be deleted when switching auth to PrivateKeyFile"
    );
    assert!(secrets.get_provider_key(&rem_pass_ref).unwrap().is_some());

    // テスト続行のため KeyringPrivateKey へ戻す -> 旧 rem_pass_* が削除されること
    let _: RemoteTargetRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_UPDATE,
        json!({
            "target_id": target_ws1.target_id,
            "private_key_pem": client_pem,
        }),
    )
    .await;
    assert!(secrets.get_provider_key(&rem_key_ref).unwrap().is_some());
    assert!(
        secrets.get_provider_key(&rem_pass_ref).unwrap().is_none(),
        "old rem_pass_* must be deleted when switching auth back to KeyringPrivateKey"
    );

    // --- B5: lease.release 時の FencedRemoteManager 即時切断 ---
    let lease_b5: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target_ws1.target_id,
            "os_user": "deploy",
            "scope": "workdir:/srv/b5",
            "workspace_id": ws1.workspace_id,
            "holder_label": "b5-holder"
        }),
    )
    .await;
    let b5_token = lease_b5.token.expect("b5 active token");
    let addr_for_exec = daemon.addr;
    let token_for_exec = daemon.token.clone();
    let target_id_for_exec = target_ws1.target_id.clone();
    let lease_tok_for_exec = b5_token.clone();
    let long_exec = tokio::spawn(async move {
        rpc_raw(
            addr_for_exec,
            &token_for_exec,
            rpc_methods::REMOTE_EXEC,
            json!({
                "target_id": target_id_for_exec,
                "os_user": "deploy",
                "scope": "workdir:/srv/b5",
                "lease_token": lease_tok_for_exec,
                "command": "sleep 15",
            }),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _: LeaseRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_RELEASE,
        json!({
            "token": b5_token,
            "reason": "b5 immediate disconnect test"
        }),
    )
    .await;
    let exec_resp = tokio::time::timeout(Duration::from_secs(3), long_exec)
        .await
        .expect("in-flight SSH exec must abort immediately on lease.release")
        .expect("join exec task");
    assert!(
        exec_resp.error.is_some(),
        "aborted SSH exec on lease.release must return fencing error"
    );

    // --- 改善 1: LeaseConflict force_revoke_holder は衝突サブスコープのみ限定回収 ---
    let lease_a: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target_ws1.target_id,
            "os_user": "deploy",
            "scope": "workdir:/srv/a",
            "workspace_id": ws1.workspace_id,
            "holder_label": "holder-a"
        }),
    )
    .await;
    let lease_b: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target_ws1.target_id,
            "os_user": "deploy",
            "scope": "workdir:/srv/b",
            "workspace_id": ws1.workspace_id,
            "holder_label": "holder-b"
        }),
    )
    .await;
    assert_eq!(lease_a.lease.state, LeaseState::Active);
    assert_eq!(lease_b.lease.state, LeaseState::Active);

    let conflict_a: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target_ws1.target_id,
            "os_user": "deploy",
            "scope": "workdir:/srv/a/sub",
            "workspace_id": ws1.workspace_id,
            "holder_label": "waiter-a",
            "conflict_policy": "ask_attention"
        }),
    )
    .await;
    assert_eq!(conflict_a.lease.state, LeaseState::Queued);
    let conflict_att_id = conflict_a
        .conflict_attention_id
        .expect("conflict attention must be created");

    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        json!({
            "attention_id": conflict_att_id,
            "decision": { "kind": "select_option", "option_id": "force_revoke_holder" }
        }),
    )
    .await;

    let leases_after_revoke: LeaseListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_LIST,
        json!({ "target_id": target_ws1.target_id, "include_ended": true }),
    )
    .await;
    let rec_a = leases_after_revoke
        .leases
        .iter()
        .find(|l| l.lease_id == lease_a.lease.lease_id)
        .unwrap();
    let rec_b = leases_after_revoke
        .leases
        .iter()
        .find(|l| l.lease_id == lease_b.lease.lease_id)
        .unwrap();
    let rec_waiter = leases_after_revoke
        .leases
        .iter()
        .find(|l| l.lease_id == conflict_a.lease.lease_id)
        .unwrap();
    assert_eq!(
        rec_a.state,
        LeaseState::Revoked,
        "conflicting scope A must be revoked"
    );
    assert_eq!(
        rec_b.state,
        LeaseState::Active,
        "non-conflicting scope B must remain Active"
    );
    assert_eq!(
        rec_waiter.state,
        LeaseState::Active,
        "queued scope A waiter must be promoted"
    );

    // --- B7: workspace.delete で対象ワークスペースのリース解放 & キーリング削除 ---
    let _: Value = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.delete",
        json!({ "workspace_id": ws1.workspace_id }),
    )
    .await;

    let ws1_active_leases: LeaseListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_LIST,
        json!({ "workspace_id": ws1.workspace_id, "include_ended": false }),
    )
    .await;
    assert!(
        ws1_active_leases.leases.is_empty(),
        "all active/queued leases in deleted workspace must be released"
    );
    assert!(
        secrets
            .get_provider_key(sqlite_profile.password_keyring_ref.as_deref().unwrap())
            .unwrap()
            .is_none(),
        "ws1 DB password secret must be deleted on workspace.delete"
    );
    assert!(
        secrets.get_provider_key(&rem_key_ref).unwrap().is_none(),
        "ws1 remote target key secret must be deleted on workspace.delete"
    );
    // ws2 の秘密は残っていること
    assert!(
        secrets
            .get_provider_key(ws2_profile.password_keyring_ref.as_deref().unwrap())
            .unwrap()
            .is_some(),
        "ws2 secrets must remain intact"
    );

    // --- B4: 永続 daemon.id による再起動時クラッシュリース回収 (recover_on_startup) ---
    let target_ws2: RemoteTargetRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::REMOTE_TARGET_CREATE,
        json!({
            "workspace_id": ws2.workspace_id,
            "name": "ws2-ssh",
            "transport": "direct_ssh",
            "host": "127.0.0.1",
            "port": mock_ssh.addr.port(),
            "default_os_user": "deploy",
            "auth": { "kind": "ssh_agent" },
            "host_key_policy": {
                "kind": "pinned_sha256",
                "fingerprint": mock_ssh.host_fingerprint_sha256
            }
        }),
    )
    .await;
    let orphan_lease: LeaseAcquireResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        rpc_methods::LEASE_ACQUIRE,
        json!({
            "target_id": target_ws2.target_id,
            "os_user": "deploy",
            "scope": "*",
            "workspace_id": ws2.workspace_id,
            "holder_label": "orphan-before-restart",
            "ttl_ms": 600_000
        }),
    )
    .await;
    assert_eq!(orphan_lease.lease.state, LeaseState::Active);

    // リースを解放せずデーモンを終了し、同一 data_dir で owner_daemon_id 未指定再起動
    daemon.request_shutdown();
    daemon.wait().await.expect("first daemon shutdown");

    let (daemon2, _) = start_test_daemon(data_dir.clone(), DaemonOptions::default()).await;
    let persisted_after_restart =
        fs::read_to_string(data_dir.join("daemon.id")).expect("daemon.id after restart");
    assert_eq!(persisted_daemon_id, persisted_after_restart);

    let after_restart_leases: LeaseListResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        rpc_methods::LEASE_LIST,
        json!({ "target_id": target_ws2.target_id, "include_ended": true }),
    )
    .await;
    let recovered = after_restart_leases
        .leases
        .iter()
        .find(|l| l.lease_id == orphan_lease.lease.lease_id)
        .expect("orphan lease record must exist");
    assert_eq!(
        recovered.state,
        LeaseState::Expired,
        "orphan lease from same persistent daemon.id must be recovered on startup"
    );

    daemon2.request_shutdown();
    daemon2.wait().await.expect("second daemon shutdown");
}

#[tokio::test]
async fn m4_unit_sql_approval_waiter_drop_cleans_up_automatically() {
    use nexum_core::lease::{SqlApprovalRequest, SqlApprovalRequester};
    use nexum_storage::SqliteStorage;

    let tmp = TempDir::new().expect("tempdir");
    let storage = SqliteStorage::open(&tmp.path().join("state.db"))
        .await
        .expect("open storage");
    let ws = WorkspaceRecord {
        workspace_id: "ws_drop".to_owned(),
        name: "drop-test".to_owned(),
        root_path: tmp.path().to_string_lossy().into_owned(),
        is_git_repo: false,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        is_scratch: None,
        root_missing: None,
        created_at_ms: 1,
        updated_at_ms: 1,
    };
    storage.create_workspace(&ws).await.expect("create ws");
    let events = nexumd::events::EventBus::new(storage.clone(), 0);
    let requester = Arc::new(nexumd::m4::DaemonSqlApprovalRequester::new(
        storage.clone(),
        events,
    ));

    let req = SqlApprovalRequest {
        workspace_id: "ws_drop".to_owned(),
        session_id: None,
        profile_id: "dbp_1".to_owned(),
        profile_name: "sqlite".to_owned(),
        sql: "DELETE FROM t".to_owned(),
        sql_sha256: "deadbeef".to_owned(),
        classification: nexum_db_inspector::classify_sql(
            nexum_contracts::DbEngineKind::Sqlite,
            "DELETE FROM t",
        ),
        wait_for_resolution: true,
    };

    // タイムアウトで Future をドロップ -> RAII Drop ガードが waiters から自動回収すること
    let timed = tokio::time::timeout(
        Duration::from_millis(80),
        requester.request_sql_approval(req),
    )
    .await;
    assert!(timed.is_err(), "waiter should block until cancelled");
    assert_eq!(
        requester.pending_waiter_count(),
        0,
        "dropped SQL approval future must remove its waiter entry automatically"
    );

    storage.close().await;
}

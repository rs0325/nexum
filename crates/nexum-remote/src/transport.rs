//! `russh 0.66.1 (ring)` 統一トランスポートパイプラインおよび `AwsSsmShell` ブリッジ。
//!
//! 以下の全トランスポートを `BoxedTransportStream` (`AsyncRead + AsyncWrite + Unpin + Send + 'static`)
//! に正規化し、単一の `russh::client::connect_stream` へ合流させる:
//! - `DirectSsh` (`tokio::net::TcpStream`)
//! - `ProxyJump` (ジャンプ先 `russh` セッション上の `direct-tcpip` チャネル)
//! - `ProxyCommand` (`ChildStdioStream`、シェル非経由)
//! - `GcpIap` (`presets/clouds/gcp-iap.toml` の `ChildStdioStream`)
//! - `AwsSsmSsh` (`presets/clouds/aws-ssm.toml` の `ChildStdioStream`)
//! - `AwsSsmShell` (`sshd` 非経由の stdio シェル実行ブリッジ)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use nexum_contracts::{
    ErrorCode, HostKeyPolicy, RemoteAuthConfig, RemoteTargetRecord, RemoteTransportKind,
};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::lease::RemoteExecOutput;
use nexum_core::secrets::SecretStore;
use russh::client::{self, AuthResult};
use russh::keys::agent::client::AgentClient;
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

use crate::host_key::verify_server_host_key;
use crate::presets::{CloudPresetRegistry, ResolvedCommandSpec, validate_proxy_command_argv};

/// Windows 上でコンソールウィンドウ生成を抑止するプロセス作成フラグ。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// ProxyJump の最大ホップ数（循環参照防御）。
const MAX_PROXY_JUMP_DEPTH: usize = 4;

/// 出力切り詰め上限（2 MiB）。
pub const MAX_EXEC_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// 統一トランスポートストリームのオブジェクト安全トレイト。
pub trait AsyncTransportStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<T> AsyncTransportStream for T where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

/// 全 SSH トランスポートが合流する正規化済みストリーム型。
pub type BoxedTransportStream = Box<dyn AsyncTransportStream>;

/// ターゲット定義を `target_id` から解決するためのポート（Wave 3 で `nexum-storage` と結線）。
pub trait TargetResolver: Send + Sync {
    fn get_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteTargetRecord>, DriverError>>;
}

/// テスト・単体利用向けのインメモリ `TargetResolver`。
#[derive(Debug, Default)]
pub struct InMemoryTargetResolver {
    targets: std::sync::RwLock<HashMap<String, RemoteTargetRecord>>,
}

impl InMemoryTargetResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&self, target: RemoteTargetRecord) {
        let mut guard = self.targets.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(target.target_id.clone(), target);
    }

    pub fn remove(&self, target_id: &str) -> Option<RemoteTargetRecord> {
        let mut guard = self.targets.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(target_id)
    }
}

impl TargetResolver for InMemoryTargetResolver {
    fn get_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteTargetRecord>, DriverError>> {
        let id = target_id.to_owned();
        Box::pin(async move {
            let guard = self.targets.read().unwrap_or_else(|e| e.into_inner());
            Ok(guard.get(&id).cloned())
        })
    }
}

/// テストや環境カスタマイズ向けにプリセットの起動バイナリおよび追加環境変数を上書きする設定。
///
/// プリセットが生成した `args` は一切改変せず保持するため、`gcloud` / `aws` 引数検証と
/// モックトンネル差し替えを両立できる。
#[derive(Debug, Clone, Default)]
pub struct CommandOverride {
    /// 上書きする実行ファイルパス（`None` の場合はプリセット既定のバイナリ名を使用）。
    pub program: Option<String>,
    /// 子プロセスへ明示追加する環境変数（内部トークン除去後に適用）。
    pub extra_env: BTreeMap<String, String>,
}

/// トンネル子プロセスを即時強制終了するためのハンドル。
#[derive(Clone)]
pub struct ChildKillHandle {
    child: Arc<Mutex<Option<Child>>>,
    pid: Option<u32>,
}

impl std::fmt::Debug for ChildKillHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildKillHandle")
            .field("pid", &self.pid)
            .finish()
    }
}

impl ChildKillHandle {
    /// 子プロセスの OS PID（終了済みでも起動時の値を保持）。
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// 子プロセスへ即座に終了シグナルを送出し、可能な限り刈り取る。
    pub fn kill_now(&self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            let _ = child.start_kill();
        }
    }

    /// 非同期で子プロセスを終了し、終了完了まで待機する。
    pub async fn kill_and_wait(&self) {
        let taken = {
            let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut child) = taken {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

/// 子プロセスの `stdin` / `stdout` を双方向バイトストリームとしてラップするアダプタ。
///
/// `Drop` 時に `start_kill()` を呼び出し、孤立プロセス残留を防ぐ。
pub struct ChildStdioStream {
    stdin: ChildStdin,
    stdout: ChildStdout,
    child: Arc<Mutex<Option<Child>>>,
}

impl ChildStdioStream {
    fn spawn(
        spec: &ResolvedCommandSpec,
        extra_env: &BTreeMap<String, String>,
    ) -> Result<(Self, ChildKillHandle), DriverError> {
        let mut cmd = build_sanitized_command(spec, extra_env);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to spawn tunnel process '{}': {err}", spec.program),
        })?;

        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: "tunnel child stdin unavailable".to_owned(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: "tunnel child stdout unavailable".to_owned(),
        })?;
        // stderr パイプ詰まりによるデッドロックを防ぐためバックグラウンドで消費する
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut sink = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut sink).await {
                    if n == 0 {
                        break;
                    }
                }
            });
        }

        let shared_child = Arc::new(Mutex::new(Some(child)));
        let kill_handle = ChildKillHandle {
            child: Arc::clone(&shared_child),
            pid,
        };
        Ok((
            Self {
                stdin,
                stdout,
                child: shared_child,
            },
            kill_handle,
        ))
    }
}

impl Drop for ChildStdioStream {
    fn drop(&mut self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            let _ = child.start_kill();
        }
    }
}

impl AsyncRead for ChildStdioStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildStdioStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

/// 親環境由来の内部秘密環境変数（`NEXUM_*` 全件）を例外なく除去し、
/// Windows の `CREATE_NO_WINDOW` を付与した安全な `tokio::process::Command` を構築する。
pub fn build_sanitized_command(
    spec: &ResolvedCommandSpec,
    extra_env: &BTreeMap<String, String>,
) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    // 親プロセスから継承される NEXUM_* 環境変数を例外なくすべて除去する。
    // AWS_PROFILE / CLOUDSDK_CONFIG 等のローカル IAM 環境変数はそのまま維持される。
    // テスト用変数は extra_env 経由の明示注入のみ許可する。
    for (key, _) in std::env::vars_os() {
        let key_upper = key.to_string_lossy().to_ascii_uppercase();
        if key_upper.starts_with("NEXUM_") {
            cmd.env_remove(&key);
        }
    }

    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    cmd
}

type SharedHostKeyFingerprint = Arc<Mutex<Option<String>>>;
type SharedHostKeyRejection = Arc<Mutex<Option<DriverError>>>;

/// `russh::client::Handler` 実装（サーバーホスト鍵検証と指紋記録）。
pub struct NexumSshHandler {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
    known_hosts_path: PathBuf,
    verified_fingerprint: SharedHostKeyFingerprint,
    rejection_error: SharedHostKeyRejection,
}

impl NexumSshHandler {
    fn new(
        host: String,
        port: u16,
        policy: HostKeyPolicy,
        known_hosts_path: PathBuf,
    ) -> (Self, SharedHostKeyFingerprint, SharedHostKeyRejection) {
        let verified_fingerprint = Arc::new(Mutex::new(None));
        let rejection_error = Arc::new(Mutex::new(None));
        let handler = Self {
            host,
            port,
            policy,
            known_hosts_path,
            verified_fingerprint: Arc::clone(&verified_fingerprint),
            rejection_error: Arc::clone(&rejection_error),
        };
        (handler, verified_fingerprint, rejection_error)
    }
}

impl client::Handler for NexumSshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pubkey = server_public_key.public_key();
        match verify_server_host_key(
            &self.host,
            self.port,
            &self.policy,
            &self.known_hosts_path,
            &pubkey,
        ) {
            Ok(fp) => {
                *self
                    .verified_fingerprint
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(fp);
                Ok(true)
            }
            Err(err) => {
                *self
                    .rejection_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(err);
                Ok(false)
            }
        }
    }
}

/// 確立済み SSH セッションと、付随するジャンプ先ハンドル・トンネル子プロセス群。
pub struct EstablishedSshConnection {
    pub handle: Arc<client::Handle<NexumSshHandler>>,
    pub server_fingerprint_sha256: Option<String>,
    pub child_killers: Vec<ChildKillHandle>,
    pub aux_handles: Vec<Arc<client::Handle<NexumSshHandler>>>,
}

impl EstablishedSshConnection {
    /// セッション本体・補助ジャンプセッション・トンネル子プロセスを連鎖切断する。
    pub async fn disconnect_all(&self) {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "closed", "en")
            .await;
        for aux in &self.aux_handles {
            let _ = aux
                .disconnect(russh::Disconnect::ByApplication, "closed", "en")
                .await;
        }
        for killer in &self.child_killers {
            killer.kill_and_wait().await;
        }
    }
}

/// トランスポート接続に必要なコンテキスト。
pub struct TransportContext<'a> {
    pub known_hosts_path: &'a PathBuf,
    pub presets: &'a CloudPresetRegistry,
    pub secrets: &'a Arc<dyn SecretStore>,
    pub targets: &'a Arc<dyn TargetResolver>,
    pub command_overrides: &'a HashMap<String, CommandOverride>,
    pub connect_timeout: Duration,
}

/// 接続途中失敗・タイムアウト時に確保済みの上位ホップセッションとトンネル子プロセスを漏れなく解放する。
async fn cleanup_partial_transport(
    aux_handles: &[Arc<client::Handle<NexumSshHandler>>],
    child_killers: &[ChildKillHandle],
) {
    for aux in aux_handles {
        let _ = aux
            .disconnect(russh::Disconnect::ByApplication, "connect_aborted", "en")
            .await;
    }
    for killer in child_killers {
        killer.kill_and_wait().await;
    }
}

/// 指定 `RemoteTargetRecord` へ統一トランスポートパイプライン経由で SSH 接続・認証を確立する。
pub async fn connect_ssh_target(
    ctx: &TransportContext<'_>,
    target: &RemoteTargetRecord,
    os_user: &str,
) -> Result<EstablishedSshConnection, DriverError> {
    let mut visited = HashSet::new();
    connect_ssh_target_inner(ctx, target, os_user, 0, &mut visited).await
}

fn connect_ssh_target_inner<'a>(
    ctx: &'a TransportContext<'a>,
    target: &'a RemoteTargetRecord,
    os_user: &'a str,
    depth: usize,
    visited: &'a mut HashSet<String>,
) -> BoxFuture<'a, Result<EstablishedSshConnection, DriverError>> {
    Box::pin(async move {
        if !visited.insert(target.target_id.clone()) {
            return Err(DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: format!(
                    "ProxyJump cycle detected involving target '{}'",
                    target.target_id
                ),
            });
        }

        if depth > MAX_PROXY_JUMP_DEPTH {
            return Err(DriverError::Coded {
                code: ErrorCode::RemoteConnectionFailed,
                message: "ProxyJump hop depth exceeded maximum limit".to_owned(),
            });
        }

        let mut child_killers = Vec::new();
        let mut aux_handles = Vec::new();

        let stream: BoxedTransportStream =
            match target.transport {
                RemoteTransportKind::DirectSsh => {
                    let addr = format!("{}:{}", target.host, target.port);
                    let tcp = tokio::time::timeout(ctx.connect_timeout, TcpStream::connect(&addr))
                        .await
                        .map_err(|_| DriverError::Coded {
                            code: ErrorCode::RemoteConnectionFailed,
                            message: format!("TCP connect timed out for {addr}"),
                        })?
                        .map_err(|err| DriverError::Coded {
                            code: ErrorCode::RemoteConnectionFailed,
                            message: format!("TCP connect failed for {addr}: {err}"),
                        })?;
                    let _ = tcp.set_nodelay(true);
                    Box::new(tcp)
                }
                RemoteTransportKind::ProxyJump => {
                    let jump_id =
                        target
                            .jump_target_id
                            .as_deref()
                            .ok_or_else(|| DriverError::Coded {
                                code: ErrorCode::InvalidParams,
                                message: "ProxyJump target requires jump_target_id".to_owned(),
                            })?;
                    if jump_id == target.target_id || visited.contains(jump_id) {
                        return Err(DriverError::Coded {
                            code: ErrorCode::InvalidParams,
                            message: format!(
                                "ProxyJump cycle detected: '{}' -> '{jump_id}'",
                                target.target_id
                            ),
                        });
                    }
                    let jump_target = ctx.targets.get_target(jump_id).await?.ok_or_else(|| {
                        DriverError::Coded {
                            code: ErrorCode::NotFound,
                            message: format!("jump target '{jump_id}' not found"),
                        }
                    })?;
                    let jump_conn = connect_ssh_target_inner(
                        ctx,
                        &jump_target,
                        &jump_target.default_os_user,
                        depth + 1,
                        visited,
                    )
                    .await?;
                    let jump_handle = Arc::clone(&jump_conn.handle);
                    child_killers.extend(jump_conn.child_killers);
                    aux_handles.push(jump_conn.handle);
                    aux_handles.extend(jump_conn.aux_handles);

                    let channel_res = tokio::time::timeout(
                        ctx.connect_timeout,
                        jump_handle.channel_open_direct_tcpip(
                            &target.host,
                            u32::from(target.port),
                            "127.0.0.1",
                            0,
                        ),
                    )
                    .await;

                    let channel = match channel_res {
                        Ok(Ok(ch)) => ch,
                        Ok(Err(err)) => {
                            cleanup_partial_transport(&aux_handles, &child_killers).await;
                            return Err(DriverError::Coded {
                                code: ErrorCode::RemoteConnectionFailed,
                                message: format!(
                                    "ProxyJump direct-tcpip to {}:{} failed: {err}",
                                    target.host, target.port
                                ),
                            });
                        }
                        Err(_) => {
                            cleanup_partial_transport(&aux_handles, &child_killers).await;
                            return Err(DriverError::Coded {
                                code: ErrorCode::RemoteConnectionFailed,
                                message: format!(
                                    "ProxyJump direct-tcpip to {}:{} timed out",
                                    target.host, target.port
                                ),
                            });
                        }
                    };
                    Box::new(channel.into_stream())
                }
                RemoteTransportKind::ProxyCommand => {
                    let raw_spec = validate_proxy_command_argv(&target.proxy_command_argv)?;
                    let (spec, extra_env) = apply_command_override(raw_spec, ctx.command_overrides);
                    let (stdio, killer) = ChildStdioStream::spawn(&spec, &extra_env)?;
                    child_killers.push(killer);
                    Box::new(stdio)
                }
                RemoteTransportKind::GcpIap | RemoteTransportKind::AwsSsmSsh => {
                    let raw_spec = ctx.presets.build_command_spec(
                        target.cloud_preset_id.as_deref(),
                        target.transport,
                        &target.cloud_params,
                        Some(target.port),
                    )?;
                    let (spec, extra_env) = apply_command_override(raw_spec, ctx.command_overrides);
                    let (stdio, killer) = ChildStdioStream::spawn(&spec, &extra_env)?;
                    child_killers.push(killer);
                    Box::new(stdio)
                }
                RemoteTransportKind::AwsSsmShell => {
                    return Err(DriverError::Coded {
                        code: ErrorCode::UnsupportedTarget,
                        message: "aws_ssm_shell does not use SSH transport".to_owned(),
                    });
                }
            };

        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(300)),
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            ..Default::default()
        });

        let (handler, verified_fp, rejection_err) = NexumSshHandler::new(
            target.host.clone(),
            target.port,
            target.host_key_policy.clone(),
            ctx.known_hosts_path.clone(),
        );

        let connect_result = tokio::time::timeout(
            ctx.connect_timeout,
            client::connect_stream(config, stream, handler),
        )
        .await;

        let mut handle = match connect_result {
            Ok(Ok(handle)) => handle,
            Ok(Err(err)) => {
                cleanup_partial_transport(&aux_handles, &child_killers).await;
                if let Some(host_key_err) = rejection_err
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    return Err(host_key_err);
                }
                return Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!("SSH handshake failed: {err}"),
                });
            }
            Err(_) => {
                cleanup_partial_transport(&aux_handles, &child_killers).await;
                return Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!(
                        "SSH handshake timed out for {}:{}",
                        target.host, target.port
                    ),
                });
            }
        };

        let auth_result = tokio::time::timeout(
            ctx.connect_timeout,
            authenticate_ssh_session(&mut handle, target, os_user, ctx.secrets),
        )
        .await;

        match auth_result {
            Ok(Ok(())) => {}
            Ok(Err(auth_err)) => {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "auth_failed", "en")
                    .await;
                cleanup_partial_transport(&aux_handles, &child_killers).await;
                return Err(auth_err);
            }
            Err(_) => {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "auth_timeout", "en")
                    .await;
                cleanup_partial_transport(&aux_handles, &child_killers).await;
                return Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!(
                        "SSH authentication timed out for {}:{}",
                        target.host, target.port
                    ),
                });
            }
        }

        let server_fingerprint_sha256 = verified_fp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        Ok(EstablishedSshConnection {
            handle: Arc::new(handle),
            server_fingerprint_sha256,
            child_killers,
            aux_handles,
        })
    })
}

/// `CommandOverride` が設定されている場合、生成済み `args` を保持したまま起動バイナリと追加環境変数を適用する。
pub fn apply_command_override(
    mut spec: ResolvedCommandSpec,
    overrides: &HashMap<String, CommandOverride>,
) -> (ResolvedCommandSpec, BTreeMap<String, String>) {
    if let Some(override_cfg) = overrides.get(&spec.program).or_else(|| overrides.get("*")) {
        if let Some(program) = &override_cfg.program {
            spec.program = program.clone();
        }
        return (spec, override_cfg.extra_env.clone());
    }
    (spec, BTreeMap::new())
}

/// `RemoteAuthConfig` に従って SSH クライアント認証を実行する。
///
/// 秘密鍵本文やパスフレーズをログおよびエラー文面へ一切出力しない。
async fn authenticate_ssh_session(
    handle: &mut client::Handle<NexumSshHandler>,
    target: &RemoteTargetRecord,
    os_user: &str,
    secrets: &Arc<dyn SecretStore>,
) -> Result<(), DriverError> {
    match &target.auth {
        RemoteAuthConfig::PrivateKeyFile {
            key_path,
            passphrase_keyring_ref,
        } => {
            let passphrase = match passphrase_keyring_ref {
                Some(key_ref) => {
                    secrets
                        .get_provider_key(key_ref)
                        .map_err(|_| DriverError::Coded {
                            code: ErrorCode::RemoteConnectionFailed,
                            message: "failed to read SSH key passphrase from secret store"
                                .to_owned(),
                        })?
                }
                None => None,
            };
            let key = russh::keys::load_secret_key(
                key_path,
                passphrase.as_ref().map(|s| s.expose_secret()),
            )
            .map_err(|_| DriverError::Coded {
                code: ErrorCode::RemoteConnectionFailed,
                message: "failed to load or decrypt SSH private key file".to_owned(),
            })?;
            authenticate_with_private_key(handle, os_user, key).await
        }
        RemoteAuthConfig::KeyringPrivateKey { keyring_ref } => {
            let pem = secrets
                .get_provider_key(keyring_ref)
                .map_err(|_| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: "failed to read SSH private key from secret store".to_owned(),
                })?
                .ok_or_else(|| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: "SSH private key entry not found in secret store".to_owned(),
                })?;
            let key = russh::keys::decode_secret_key(pem.expose_secret(), None).map_err(|_| {
                DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: "failed to decode SSH private key from secret store".to_owned(),
                }
            })?;
            authenticate_with_private_key(handle, os_user, key).await
        }
        RemoteAuthConfig::SshAgent => authenticate_with_ssh_agent(handle, os_user).await,
        RemoteAuthConfig::CloudIamCli => {
            // クラウド IAM トンネル上の SSH では、利用可能なら SSH Agent 認証を試行し、
            // 失敗した場合は明示的に認証エラーを返す（無断フォールバック禁止）。
            if authenticate_with_ssh_agent(handle, os_user).await.is_ok() {
                return Ok(());
            }
            let auth_res =
                handle
                    .authenticate_none(os_user)
                    .await
                    .map_err(|err| DriverError::Coded {
                        code: ErrorCode::RemoteConnectionFailed,
                        message: format!("SSH authentication failed over cloud tunnel: {err}"),
                    })?;
            if auth_res.success() {
                Ok(())
            } else {
                Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: "SSH authentication rejected over cloud IAM tunnel (configure SSH key or agent)".to_owned(),
                })
            }
        }
    }
}

async fn authenticate_with_private_key(
    handle: &mut client::Handle<NexumSshHandler>,
    os_user: &str,
    key: PrivateKey,
) -> Result<(), DriverError> {
    let rsa_hash = if key.algorithm().is_rsa() {
        handle
            .best_supported_rsa_hash()
            .await
            .map_err(|err| DriverError::Coded {
                code: ErrorCode::RemoteConnectionFailed,
                message: format!("failed to negotiate RSA hash algorithm: {err}"),
            })?
            .flatten()
    } else {
        None
    };

    let key_with_hash = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
    let result = handle
        .authenticate_publickey(os_user, key_with_hash)
        .await
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("SSH publickey authentication failed: {err}"),
        })?;

    if result.success() {
        Ok(())
    } else {
        Err(DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("SSH server rejected publickey authentication for user '{os_user}'"),
        })
    }
}

async fn authenticate_with_ssh_agent(
    handle: &mut client::Handle<NexumSshHandler>,
    os_user: &str,
) -> Result<(), DriverError> {
    #[cfg(unix)]
    let mut agent = AgentClient::connect_env()
        .await
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to connect to SSH agent: {err}"),
        })?;

    #[cfg(windows)]
    let mut agent = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
        .await
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to connect to Windows OpenSSH agent: {err}"),
        })?;

    let identities = agent
        .request_identities()
        .await
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to list SSH agent identities: {err}"),
        })?;

    if identities.is_empty() {
        return Err(DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: "SSH agent has no loaded identities".to_owned(),
        });
    }

    let best_rsa = handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten();

    for identity in identities {
        let pubkey = identity.public_key().into_owned();
        let hash_alg = if pubkey.algorithm().is_rsa() {
            best_rsa
        } else {
            None
        };
        match handle
            .authenticate_publickey_with(os_user, pubkey, hash_alg, &mut agent)
            .await
        {
            Ok(AuthResult::Success) => return Ok(()),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }

    Err(DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("no SSH agent identity was accepted for user '{os_user}'"),
    })
}

struct ActivePidGuard {
    pids: Option<Arc<Mutex<Vec<u32>>>>,
    pid: Option<u32>,
}

impl ActivePidGuard {
    fn register(pids: Option<Arc<Mutex<Vec<u32>>>>, pid: Option<u32>) -> Self {
        if let (Some(list), Some(p)) = (&pids, pid) {
            let mut guard = list.lock().unwrap_or_else(|e| e.into_inner());
            guard.push(p);
        }
        Self { pids, pid }
    }
}

impl Drop for ActivePidGuard {
    fn drop(&mut self) {
        if let (Some(list), Some(p)) = (&self.pids, self.pid) {
            let mut guard = list.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().position(|&item| item == p) {
                guard.swap_remove(pos);
            }
        }
    }
}

async fn kill_and_reap_ssm_child(
    child: &mut Child,
    stdout_task: tokio::task::JoinHandle<(Vec<u8>, bool)>,
    stderr_task: tokio::task::JoinHandle<(Vec<u8>, bool)>,
) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    stdout_task.abort();
    stderr_task.abort();
}

fn aws_ssm_fenced_error() -> DriverError {
    DriverError::Coded {
        code: ErrorCode::LeaseFencingRejected,
        message: "aws-ssm-shell execution aborted due to lease fence invalidation".to_owned(),
    }
}

fn aws_ssm_timeout_error(ms: u64) -> DriverError {
    DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("aws-ssm-shell timed out after {ms} ms"),
    }
}

/// `AwsSsmShell`（`sshd` 非経由）向けの stdio コマンド実行ブリッジ。
///
/// フェンシング失効用の `cancel_token` が発火した瞬間に子プロセスを即時強制終了・回収する。
#[allow(clippy::too_many_arguments)]
pub async fn exec_aws_ssm_shell(
    presets: &CloudPresetRegistry,
    command_overrides: &HashMap<String, CommandOverride>,
    target: &RemoteTargetRecord,
    command_text: &str,
    working_dir: Option<&str>,
    timeout_ms: Option<u64>,
    cancel_token: CancellationToken,
    active_pids: Option<Arc<Mutex<Vec<u32>>>>,
) -> Result<RemoteExecOutput, DriverError> {
    if cancel_token.is_cancelled() {
        return Err(aws_ssm_fenced_error());
    }

    let raw_spec = presets.build_command_spec(
        target.cloud_preset_id.as_deref(),
        RemoteTransportKind::AwsSsmShell,
        &target.cloud_params,
        None,
    )?;
    let (spec, extra_env) = apply_command_override(raw_spec, command_overrides);
    let mut cmd = build_sanitized_command(&spec, &extra_env);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let start = Instant::now();
    let mut child = cmd.spawn().map_err(|err| DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("failed to spawn aws-ssm-shell process: {err}"),
    })?;

    let _pid_guard = ActivePidGuard::register(active_pids, child.id());
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut truncated = false;
        if let Some(mut r) = stdout.take() {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let remaining = MAX_EXEC_OUTPUT_BYTES.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                if n > remaining {
                    truncated = true;
                }
            }
        }
        (buf, truncated)
    });

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut truncated = false;
        if let Some(mut r) = stderr.take() {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let remaining = MAX_EXEC_OUTPUT_BYTES.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                if n > remaining {
                    truncated = true;
                }
            }
        }
        (buf, truncated)
    });

    let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

    let script = if let Some(dir) = working_dir {
        format!(
            "cd {} && {}\nexit $?\n",
            shell_single_quote(dir),
            command_text
        )
    } else {
        format!("{command_text}\nexit $?\n")
    };

    // stdin 書込・shutdown も cancel_token / timeout_ms と同一監視下に置く
    if let Some(mut stdin_pipe) = stdin.take() {
        let write_fut = async move {
            let _ = stdin_pipe.write_all(script.as_bytes()).await;
            let _ = stdin_pipe.shutdown().await;
        };
        match deadline {
            Some(dl) => {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        kill_and_reap_ssm_child(&mut child, stdout_task, stderr_task).await;
                        return Err(aws_ssm_fenced_error());
                    }
                    _ = tokio::time::sleep_until(dl) => {
                        kill_and_reap_ssm_child(&mut child, stdout_task, stderr_task).await;
                        return Err(aws_ssm_timeout_error(timeout_ms.unwrap_or_default()));
                    }
                    _ = write_fut => {}
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        kill_and_reap_ssm_child(&mut child, stdout_task, stderr_task).await;
                        return Err(aws_ssm_fenced_error());
                    }
                    _ = write_fut => {}
                }
            }
        }
    }

    let status = match deadline {
        Some(dl) => {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    kill_and_reap_ssm_child(&mut child, stdout_task, stderr_task).await;
                    return Err(aws_ssm_fenced_error());
                }
                _ = tokio::time::sleep_until(dl) => {
                    kill_and_reap_ssm_child(&mut child, stdout_task, stderr_task).await;
                    return Err(aws_ssm_timeout_error(timeout_ms.unwrap_or_default()));
                }
                res = child.wait() => {
                    if cancel_token.is_cancelled() {
                        stdout_task.abort();
                        stderr_task.abort();
                        return Err(aws_ssm_fenced_error());
                    }
                    res.map_err(|err| DriverError::Coded {
                        code: ErrorCode::RemoteConnectionFailed,
                        message: format!("aws-ssm-shell process failed: {err}"),
                    })?
                }
            }
        }
        None => {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    kill_and_reap_ssm_child(&mut child, stdout_task, stderr_task).await;
                    return Err(aws_ssm_fenced_error());
                }
                res = child.wait() => {
                    if cancel_token.is_cancelled() {
                        stdout_task.abort();
                        stderr_task.abort();
                        return Err(aws_ssm_fenced_error());
                    }
                    res.map_err(|err| DriverError::Coded {
                        code: ErrorCode::RemoteConnectionFailed,
                        message: format!("aws-ssm-shell process failed: {err}"),
                    })?
                }
            }
        }
    };

    let (stdout_bytes, stdout_trunc) = stdout_task.await.unwrap_or_default();
    let (stderr_bytes, stderr_trunc) = stderr_task.await.unwrap_or_default();

    Ok(RemoteExecOutput {
        exit_code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        duration_ms: start.elapsed().as_millis() as u64,
        truncated: stdout_trunc || stderr_trunc,
    })
}

/// POSIX シェル向けの単一引用符エスケープ（`working_dir` 指定時の `cd` 用）。
pub fn shell_single_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

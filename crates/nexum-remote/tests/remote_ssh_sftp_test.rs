//! `nexum-remote` インプロセス決定論的 SSH/SFTP・フェンシング・クラウドトンネル統合テスト。
//!
//! 実外部 SSH ホスト・実クラウド・課金通信を一切行わず、すべて `127.0.0.1:0` の
//! インプロセス `MockSshSftpServer` と `rustc` 動的コンパイル済み `mock_cloud_tunnel` で検証する。

mod support;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nexum_contracts::{
    ErrorCode, HostKeyPolicy, LeaseConflictPolicy, LeaseKey, LeaseToken, RemoteAuthConfig,
    RemoteExecParams, RemoteTargetRecord, RemoteTransportKind, SftpEntryKind, SftpListDirParams,
    SftpMkdirParams, SftpReadFileParams, SftpRemoveParams, SftpRenameParams, SftpStatParams,
    SftpWriteFileParams,
};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::lease::{
    FencedTunnelProvider, LeaseFenceObserver, LeaseFenceVerifier, RemoteTargetExecPort,
};
use nexum_core::secrets::{InMemorySecretStore, SecretStore, SecretString};
use nexum_remote::{
    CommandOverride, FencedRemoteManager, InMemoryTargetResolver, MAX_SFTP_RPC_BYTES,
    RemoteManagerConfig,
};
use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
use support::mock_ssh_server::MockSshSftpServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type ScopePrincipal = (String, String, String);

/// テスト用のインメモリ `LeaseFenceVerifier`。
#[derive(Default)]
struct MockFenceVerifier {
    /// `(target_id, os_user, scope)` -> 現在有効な `(lease_id, lease_epoch)`。
    active: RwLock<HashMap<ScopePrincipal, (String, u64)>>,
    /// `(target_id, os_user, scope)` -> 現在の単調増加エポック下限。
    floor_epoch: RwLock<HashMap<ScopePrincipal, u64>>,
}

impl MockFenceVerifier {
    fn new() -> Self {
        Self::default()
    }

    fn grant(&self, target_id: &str, os_user: &str, lease_id: &str, epoch: u64) {
        self.grant_scope(target_id, os_user, "*", lease_id, epoch);
    }

    fn grant_scope(&self, target_id: &str, os_user: &str, scope: &str, lease_id: &str, epoch: u64) {
        let key = (target_id.to_owned(), os_user.to_owned(), scope.to_owned());
        self.active
            .write()
            .unwrap()
            .insert(key.clone(), (lease_id.to_owned(), epoch));
        self.floor_epoch.write().unwrap().insert(key, epoch);
    }

    fn revoke(&self, target_id: &str, os_user: &str, new_floor_epoch: u64) {
        self.revoke_scope(target_id, os_user, "*", new_floor_epoch);
    }

    fn revoke_scope(&self, target_id: &str, os_user: &str, scope: &str, new_floor_epoch: u64) {
        let key = (target_id.to_owned(), os_user.to_owned(), scope.to_owned());
        self.active.write().unwrap().remove(&key);
        self.floor_epoch
            .write()
            .unwrap()
            .insert(key, new_floor_epoch);
    }
}

impl LeaseFenceVerifier for MockFenceVerifier {
    fn verify_fence<'a>(
        &'a self,
        key: &'a LeaseKey,
        token: &'a LeaseToken,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        let principal = (
            key.target_id.clone(),
            key.os_user.clone(),
            key.scope.clone(),
        );
        let token = token.clone();
        Box::pin(async move {
            let floor = self
                .floor_epoch
                .read()
                .unwrap()
                .get(&principal)
                .copied()
                .unwrap_or(0);
            let active = self.active.read().unwrap().get(&principal).cloned();
            match active {
                Some((id, epoch))
                    if id == token.lease_id
                        && epoch == token.lease_epoch
                        && token.lease_epoch >= floor =>
                {
                    Ok(())
                }
                _ => Err(DriverError::Coded {
                    code: ErrorCode::LeaseFencingRejected,
                    message: format!(
                        "stale or revoked lease token: lease_id={}, epoch={}, floor={floor}",
                        token.lease_id, token.lease_epoch
                    ),
                }),
            }
        })
    }
}

/// `tests/fixtures/mock_cloud_tunnel.rs` を標準ライブラリのみで `rustc` 動的コンパイルし、キャッシュ済み実行ファイルパスを返す。
fn compiled_mock_cloud_tunnel_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nexum-remote-fixtures");
        fs::create_dir_all(&out_dir).expect("create fixture temp dir");

        let bin_name = if cfg!(windows) {
            "mock_cloud_tunnel.exe"
        } else {
            "mock_cloud_tunnel"
        };
        let out_path = out_dir.join(bin_name);
        let src_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("mock_cloud_tunnel.rs");

        let status = Command::new("rustc")
            .arg("--edition=2024")
            .arg("-O")
            .arg(&src_path)
            .arg("-o")
            .arg(&out_path)
            .status()
            .expect("invoke rustc to compile mock_cloud_tunnel fixture");
        assert!(
            status.success(),
            "rustc failed to compile mock_cloud_tunnel"
        );
        out_path
    })
}

fn generate_client_keypair() -> (PrivateKey, String) {
    let key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519)
        .expect("generate client ed25519 key");
    let pem = key
        .to_openssh(LineEnding::LF)
        .expect("encode openssh private key")
        .to_string();
    (key, pem)
}

fn make_target(
    target_id: &str,
    transport: RemoteTransportKind,
    host: &str,
    port: u16,
    auth: RemoteAuthConfig,
    host_key_policy: HostKeyPolicy,
) -> RemoteTargetRecord {
    RemoteTargetRecord {
        target_id: target_id.to_owned(),
        workspace_id: None,
        name: target_id.to_owned(),
        transport,
        host: host.to_owned(),
        port,
        default_os_user: "tester".to_owned(),
        allow_subscopes: false,
        default_conflict_policy: LeaseConflictPolicy::AutoQueue,
        default_ttl_ms: 60_000,
        default_grace_period_ms: 5_000,
        auth,
        host_key_policy,
        jump_target_id: None,
        proxy_command_argv: Vec::new(),
        cloud_preset_id: None,
        cloud_params: BTreeMap::new(),
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

fn is_process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        match output {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                text.contains(&pid.to_string())
            }
            Err(_) => false,
        }
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

// ===========================================================================
// テスト 1: 公開鍵認証・ホスト鍵指紋検証 (PinnedSha256 / AcceptNew / Strict)
// ===========================================================================

#[tokio::test]
async fn 公開鍵認証とホスト鍵指紋検証の成功および不一致拒否を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();
    let (client_key, client_pem) = generate_client_keypair();
    let server1 = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_1", SecretString::new(client_pem))
        .unwrap();
    let secrets_dyn: Arc<dyn SecretStore> = secrets;

    let verifier = Arc::new(MockFenceVerifier::new());
    let resolver = Arc::new(InMemoryTargetResolver::new());
    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        verifier,
        resolver,
        secrets_dyn,
    );

    // 1a. PinnedSha256 一致 -> 接続成功 & 指紋取得
    let target_pinned_ok = make_target(
        "t-pinned-ok",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server1.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_1".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server1.host_fingerprint_sha256.clone(),
        },
    );
    let ok_res = manager
        .test_connection(&target_pinned_ok, Some("tester"), Some(5_000))
        .await;
    assert!(ok_res.reachable, "expected reachable: {:?}", ok_res.message);
    assert_eq!(
        ok_res.server_fingerprint_sha256.as_deref(),
        Some(server1.host_fingerprint_sha256.as_str())
    );

    // 1b. PinnedSha256 不一致 -> 拒否
    let target_pinned_bad = make_target(
        "t-pinned-bad",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server1.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_1".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
        },
    );
    let bad_res = manager
        .test_connection(&target_pinned_bad, Some("tester"), Some(5_000))
        .await;
    assert!(!bad_res.reachable);

    // 1c. AcceptNew: 初回登録成功 -> 同じポートに別ホスト鍵を提示する偽装サーバーを起動すると拒否
    let accept_target = make_target(
        "t-accept-new",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server1.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_1".to_owned(),
        },
        HostKeyPolicy::AcceptNew,
    );
    let first_accept = manager
        .test_connection(&accept_target, Some("tester"), Some(5_000))
        .await;
    assert!(
        first_accept.reachable,
        "AcceptNew first connect failed: {:?}",
        first_accept.message
    );

    // StrictKnownHosts でも登録済み鍵なら成功
    let mut strict_target = accept_target.clone();
    strict_target.host_key_policy = HostKeyPolicy::StrictKnownHosts;
    let strict_ok = manager
        .test_connection(&strict_target, Some("tester"), Some(5_000))
        .await;
    assert!(strict_ok.reachable);

    // 2 回目不一致（known_hosts に登録済みの host:port に対し別鍵のサーバーへ接続）を
    // AcceptNew が MITM として拒否することを検証するため、server2 を起動して
    // known_hosts へ server1 の鍵を server2 のポート番号で登録してから接続する
    let server2 = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;
    let mut target_s2 = accept_target.clone();
    target_s2.port = server2.addr.port();

    // まず server2 のポートで known_hosts 登録を発生させる
    assert!(
        manager
            .test_connection(&target_s2, Some("tester"), Some(5_000))
            .await
            .reachable
    );
    // 次に server2 の known_hosts エントリを server1 の公開鍵（別鍵）へ書き換えて MITM を模擬
    let kh_path = data_dir.path().join("known_hosts");
    let kh_content = fs::read_to_string(&kh_path).unwrap();
    let s1_line = kh_content
        .lines()
        .find(|l| l.starts_with(&format!("[127.0.0.1]:{} ", server1.addr.port())))
        .unwrap()
        .to_owned();
    let s1_key_part = s1_line.split_once(' ').unwrap().1;
    let tampered = format!("[127.0.0.1]:{} {s1_key_part}\n", server2.addr.port());
    fs::write(&kh_path, tampered).unwrap();

    let mitm_res = manager
        .test_connection(&target_s2, Some("tester"), Some(5_000))
        .await;
    assert!(
        !mitm_res.reachable,
        "AcceptNew must reject changed host key"
    );
}

// ===========================================================================
// テスト 2: remote.exec + SFTP 全 7 操作 + 4 MiB 上限拒否 + ヌルバイト拒否
// ===========================================================================

#[tokio::test]
async fn リモート実行とsftp全操作およびサイズとヌルバイト防御を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();
    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_2", SecretString::new(client_pem))
        .unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(make_target(
        "srv-1",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_2".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    ));

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-1", "tester", "lse_1", 1);
    let token = LeaseToken {
        lease_id: "lse_1".to_owned(),
        lease_epoch: 1,
    };

    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        verifier,
        resolver,
        secrets,
    );

    // 2a. remote.exec (stdout / stderr / exit_code)
    let exec_res = manager
        .exec(&RemoteExecParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            command: "stderr_test".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap();
    assert_eq!(exec_res.exit_code, 42);
    assert_eq!(exec_res.stdout, "stdout-ok\n");
    assert_eq!(exec_res.stderr, "stderr-warn\n");

    // 2b. SFTP mkdir -> write_file -> stat -> list_dir -> read_file -> rename -> remove
    let mk = manager
        .sftp_mkdir(&SftpMkdirParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/work/nested".to_owned(),
            recursive: true,
        })
        .await
        .unwrap();
    assert!(mk.ok);

    let payload = b"hello nexum sftp!";
    let wr = manager
        .sftp_write_file(&SftpWriteFileParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/work/nested/hello.txt".to_owned(),
            content_base64: BASE64_STANDARD.encode(payload),
            create_parents: false,
            atomic: true,
        })
        .await
        .unwrap();
    assert_eq!(wr.bytes_written, payload.len() as u64);

    let st = manager
        .sftp_stat(&SftpStatParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/work/nested/hello.txt".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(st.kind, SftpEntryKind::File);
    assert_eq!(st.size_bytes, payload.len() as u64);

    let ls = manager
        .sftp_list_dir(&SftpListDirParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/work/nested".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(ls.entries.len(), 1);
    assert_eq!(ls.entries[0].name, "hello.txt");

    let rd = manager
        .sftp_read_file(&SftpReadFileParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/work/nested/hello.txt".to_owned(),
            offset: None,
            max_bytes: None,
        })
        .await
        .unwrap();
    assert!(rd.eof);
    assert_eq!(BASE64_STANDARD.decode(&rd.content_base64).unwrap(), payload);

    let rn = manager
        .sftp_rename(&SftpRenameParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            from_path: "/work/nested/hello.txt".to_owned(),
            to_path: "/work/nested/renamed.txt".to_owned(),
        })
        .await
        .unwrap();
    assert!(rn.ok);
    assert!(sandbox_dir.path().join("work/nested/renamed.txt").is_file());

    let rm = manager
        .sftp_remove(&SftpRemoveParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/work".to_owned(),
            recursive: true,
        })
        .await
        .unwrap();
    assert!(rm.ok);
    assert!(!sandbox_dir.path().join("work").exists());

    // 2c. 4 MiB 上限超過拒否（write_file / read_file）
    let oversized = vec![b'A'; MAX_SFTP_RPC_BYTES + 1];
    let write_too_big = manager
        .sftp_write_file(&SftpWriteFileParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/too_big.bin".to_owned(),
            content_base64: BASE64_STANDARD.encode(&oversized),
            create_parents: false,
            atomic: false,
        })
        .await
        .unwrap_err();
    assert_eq!(write_too_big.error_code(), ErrorCode::InvalidParams);

    let read_too_big = manager
        .sftp_read_file(&SftpReadFileParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token.clone(),
            path: "/any.bin".to_owned(),
            offset: None,
            max_bytes: Some((MAX_SFTP_RPC_BYTES + 1) as u32),
        })
        .await
        .unwrap_err();
    assert_eq!(read_too_big.error_code(), ErrorCode::InvalidParams);

    // 2d. ヌルバイト混入パス拒否
    let nul_err = manager
        .sftp_stat(&SftpStatParams {
            target_id: "srv-1".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token,
            path: "/bad\0path".to_owned(),
        })
        .await
        .unwrap_err();
    assert_eq!(nul_err.error_code(), ErrorCode::InvalidParams);
}

// ===========================================================================
// テスト 3: フェンシング即時遮断（実行中 exec 即時中断 + 旧トークン SFTP 100% 拒否）
// ===========================================================================

#[tokio::test]
async fn フェンシング失効で実行中コマンドを即時中断し旧トークンのsftp書込を完全拒否する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();
    let protected_file = sandbox_dir.path().join("protected.txt");
    fs::write(&protected_file, b"original-content").unwrap();

    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_3", SecretString::new(client_pem))
        .unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(make_target(
        "srv-fence",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_3".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    ));

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-fence", "tester", "lse_1", 1);
    let stale_token = LeaseToken {
        lease_id: "lse_1".to_owned(),
        lease_epoch: 1,
    };

    let manager = Arc::new(FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        secrets,
    ));

    // 長時間コマンド (`sleep 30`) を非同期起動
    let mgr_exec = Arc::clone(&manager);
    let token_exec = stale_token.clone();
    let started = Instant::now();
    let exec_task = tokio::spawn(async move {
        mgr_exec
            .exec_fenced(
                "srv-fence",
                "tester",
                "*",
                &token_exec,
                "sleep 30",
                None,
                Some(30_000),
            )
            .await
    });

    // コマンドがリモートで実行開始するまで少し待機してから強制回収 (epoch 1 -> 2)
    tokio::time::sleep(Duration::from_millis(250)).await;
    verifier.revoke("srv-fence", "tester", 2);
    manager
        .on_fence_invalidated("srv-fence", "tester", "lse_1", 1, 2)
        .await;

    // ① 30 秒タイムアウトを待たず即座に LeaseFencingRejected で中断されること
    let exec_err = exec_task
        .await
        .expect("exec task join")
        .expect_err("long exec must be aborted on fence invalidation");
    assert_eq!(exec_err.error_code(), ErrorCode::LeaseFencingRejected);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "exec took too long to abort: {:?}",
        started.elapsed()
    );

    // ② 旧トークン (lse_1, 1) での SFTP 書込が 100% 拒否され、ファイルが 1 バイトも書き換わらないこと
    let write_err = manager
        .sftp_write_file(&SftpWriteFileParams {
            target_id: "srv-fence".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: stale_token,
            path: "/protected.txt".to_owned(),
            content_base64: BASE64_STANDARD.encode(b"SHOULD-NEVER-BE-WRITTEN"),
            create_parents: false,
            atomic: false,
        })
        .await
        .unwrap_err();
    assert_eq!(write_err.error_code(), ErrorCode::LeaseFencingRejected);
    assert_eq!(
        fs::read(&protected_file).unwrap(),
        b"original-content",
        "sandbox file must remain untouched after fencing rejection"
    );
}

// ===========================================================================
// テスト 4: Loopback ポートフォワード + フェンシング切断テスト
// ===========================================================================

#[tokio::test]
async fn loopbackポートフォワード疎通とフェンシング失効後の接続不可を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();

    // インプロセス TCP エコーサーバー (127.0.0.1:0)
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_4", SecretString::new(client_pem))
        .unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(make_target(
        "srv-fwd",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_4".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    ));

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-fwd", "tester", "lse_fwd", 1);
    let token = LeaseToken {
        lease_id: "lse_fwd".to_owned(),
        lease_epoch: 1,
    };

    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        secrets,
    );

    let forward = manager
        .open_loopback_forward("srv-fwd", "tester", "*", &token, "127.0.0.1", echo_port)
        .await
        .unwrap();
    assert!(forward.local_addr.ip().is_loopback());

    // フォワード越しにエコー疎通
    {
        let mut client = TcpStream::connect(forward.local_addr).await.unwrap();
        client.write_all(b"ping-via-ssh").await.unwrap();
        let mut reply = [0u8; 12];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping-via-ssh");
    }

    // フェンシング失効を発火
    verifier.revoke("srv-fwd", "tester", 2);
    manager
        .on_fence_invalidated("srv-fwd", "tester", "lse_fwd", 1, 2)
        .await;

    // リスナー停止が反映されるまで最大 1 秒ポーリングし、新規接続不可を実証
    let mut refused = false;
    for _ in 0..20 {
        if TcpStream::connect(forward.local_addr).await.is_err() {
            refused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        refused,
        "loopback forward listener must refuse new connections after fence invalidation"
    );
}

// ===========================================================================
// テスト 5: ProxyCommand / GCP IAP / AWS SSM トンネル + 環境変数サニタイズ + 子プロセス終了
// ===========================================================================

#[tokio::test]
async fn gcp_iapとaws_ssmのargv検証とstdioトンネルssh_sftp完走および子プロセス終了を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();
    let record_dir = tempfile::tempdir().unwrap();
    let tunnel_bin = compiled_mock_cloud_tunnel_bin();

    // 親プロセス環境に内部トークンと NEXUM_TEST_* を仕込み、子プロセスへ漏洩しないことを実証する
    // SAFETY: テスト内の確認用環境変数設定（他テストはこれらを参照しない）
    unsafe {
        std::env::set_var("NEXUM_AUTH_TOKEN", "super-secret-daemon-token-do-not-leak");
        std::env::set_var("NEXUM_DAEMON_SECRET", "another-secret-token");
        std::env::set_var("NEXUM_TEST_PARENT_LEAK", "must-also-be-stripped");
    }

    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_5", SecretString::new(client_pem))
        .unwrap();

    // --- 5a. GCP IAP プリセット経由 ---
    let gcp_record = record_dir.path().join("gcp_record.txt");
    let mut gcp_target = make_target(
        "srv-gcp",
        RemoteTransportKind::GcpIap,
        "gpu-vm-01.internal",
        22,
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_5".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    );
    gcp_target.cloud_preset_id = Some("gcp-iap".to_owned());
    gcp_target
        .cloud_params
        .insert("instance".to_owned(), "gpu-vm-01".to_owned());
    gcp_target
        .cloud_params
        .insert("project".to_owned(), "nexum-test-proj".to_owned());
    gcp_target
        .cloud_params
        .insert("zone".to_owned(), "asia-northeast1-a".to_owned());

    // --- 5b. AWS SSM (SSH mode) プリセット経由 ---
    let aws_record = record_dir.path().join("aws_record.txt");
    let mut aws_target = make_target(
        "srv-aws",
        RemoteTransportKind::AwsSsmSsh,
        "i-0123456789abcdef0",
        2222,
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_5".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    );
    aws_target.cloud_preset_id = Some("aws-ssm-ssh".to_owned());
    aws_target
        .cloud_params
        .insert("instance_id".to_owned(), "i-0123456789abcdef0".to_owned());
    aws_target
        .cloud_params
        .insert("region".to_owned(), "ap-northeast-1".to_owned());

    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(gcp_target);
    resolver.upsert(aws_target);

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-gcp", "tester", "lse_gcp", 1);
    verifier.grant("srv-aws", "tester", "lse_aws", 1);

    let mut gcp_env = BTreeMap::new();
    gcp_env.insert("NEXUM_TEST_TUNNEL_ADDR".to_owned(), server.addr.to_string());
    gcp_env.insert(
        "NEXUM_TEST_RECORD_FILE".to_owned(),
        gcp_record.to_string_lossy().into_owned(),
    );

    let mut aws_env = BTreeMap::new();
    aws_env.insert("NEXUM_TEST_TUNNEL_ADDR".to_owned(), server.addr.to_string());
    aws_env.insert(
        "NEXUM_TEST_RECORD_FILE".to_owned(),
        aws_record.to_string_lossy().into_owned(),
    );

    let config = RemoteManagerConfig::new(data_dir.path())
        .with_command_override(
            "gcloud",
            CommandOverride {
                program: Some(tunnel_bin.to_string_lossy().into_owned()),
                extra_env: gcp_env,
            },
        )
        .with_command_override(
            "aws",
            CommandOverride {
                program: Some(tunnel_bin.to_string_lossy().into_owned()),
                extra_env: aws_env,
            },
        );

    let manager = FencedRemoteManager::new(
        config,
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        secrets,
    );

    // GCP IAP 経由で SSH exec + SFTP write/read 完走
    let gcp_token = LeaseToken {
        lease_id: "lse_gcp".to_owned(),
        lease_epoch: 1,
    };
    let gcp_exec = manager
        .exec(&RemoteExecParams {
            target_id: "srv-gcp".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: gcp_token.clone(),
            command: "echo via-gcp-iap".to_owned(),
            working_dir: None,
            timeout_ms: Some(10_000),
        })
        .await
        .unwrap();
    assert_eq!(gcp_exec.stdout, "via-gcp-iap\n");

    manager
        .sftp_write_file(&SftpWriteFileParams {
            target_id: "srv-gcp".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: gcp_token.clone(),
            path: "/gcp_sftp.txt".to_owned(),
            content_base64: BASE64_STANDARD.encode(b"gcp-iap-ok"),
            create_parents: false,
            atomic: false,
        })
        .await
        .unwrap();
    assert_eq!(
        fs::read(sandbox_dir.path().join("gcp_sftp.txt")).unwrap(),
        b"gcp-iap-ok"
    );

    // GCP IAP 生成 argv と NEXUM_* 非漏洩（NEXUM_TEST_* 含む）を検証
    let gcp_recorded = fs::read_to_string(&gcp_record).unwrap();
    assert!(gcp_recorded.contains("HAS_NEXUM_AUTH_TOKEN=false"));
    assert!(gcp_recorded.contains("HAS_NEXUM_DAEMON_SECRET=false"));
    assert!(gcp_recorded.contains("HAS_NEXUM_TEST_PARENT_LEAK=false"));
    let gcp_args: Vec<&str> = gcp_recorded
        .lines()
        .filter_map(|l| l.strip_prefix("ARG="))
        .collect();
    assert_eq!(
        gcp_args,
        vec![
            "compute",
            "start-iap-tunnel",
            "gpu-vm-01",
            "22",
            "--listen-on-stdin",
            "--project=nexum-test-proj",
            "--zone=asia-northeast1-a",
            "--verbosity=warning",
        ]
    );

    // 強制回収で GCP トンネル子プロセスが終了することを検証
    let gcp_pids = manager.active_tunnel_pids(&gcp_token).await;
    assert_eq!(gcp_pids.len(), 1);
    verifier.revoke("srv-gcp", "tester", 2);
    manager
        .on_fence_invalidated("srv-gcp", "tester", "lse_gcp", 1, 2)
        .await;
    let mut gcp_exited = false;
    for _ in 0..20 {
        if !is_process_alive(gcp_pids[0]) {
            gcp_exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        gcp_exited,
        "tunnel child process (pid={}) must terminate on fence invalidation",
        gcp_pids[0]
    );

    // AWS SSM (SSH mode) 経由で SSH exec 完走 & argv / 環境変数サニタイズ検証
    let aws_token = LeaseToken {
        lease_id: "lse_aws".to_owned(),
        lease_epoch: 1,
    };
    let aws_exec = manager
        .exec(&RemoteExecParams {
            target_id: "srv-aws".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: aws_token.clone(),
            command: "echo via-aws-ssm".to_owned(),
            working_dir: None,
            timeout_ms: Some(10_000),
        })
        .await
        .unwrap();
    assert_eq!(aws_exec.stdout, "via-aws-ssm\n");

    let aws_recorded = fs::read_to_string(&aws_record).unwrap();
    assert!(aws_recorded.contains("HAS_NEXUM_AUTH_TOKEN=false"));
    let aws_args: Vec<&str> = aws_recorded
        .lines()
        .filter_map(|l| l.strip_prefix("ARG="))
        .collect();
    assert_eq!(
        aws_args,
        vec![
            "ssm",
            "start-session",
            "--target",
            "i-0123456789abcdef0",
            "--document-name",
            "AWS-StartSSHSession",
            "--parameters",
            "portNumber=2222",
            "--region",
            "ap-northeast-1",
        ]
    );

    manager.shutdown_all().await;
}

// ===========================================================================
// テスト 6: ProxyJump + ProxyCommand + PrivateKeyFile 認証のエンドツーエンド検証
// ===========================================================================

#[tokio::test]
async fn proxy_jumpとproxy_commandおよびprivate_key_file認証を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_jump = tempfile::tempdir().unwrap();
    let sandbox_dest = tempfile::tempdir().unwrap();
    let tunnel_bin = compiled_mock_cloud_tunnel_bin();

    let (client_key, client_pem) = generate_client_keypair();
    let key_file_path = data_dir.path().join("id_ed25519_test");
    fs::write(&key_file_path, &client_pem).unwrap();

    let jump_server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_jump.path().to_path_buf(),
    )
    .await;
    let dest_server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dest.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    let resolver = Arc::new(InMemoryTargetResolver::new());

    // 踏み台サーバー (PrivateKeyFile 認証)
    resolver.upsert(make_target(
        "bastion",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        jump_server.addr.port(),
        RemoteAuthConfig::PrivateKeyFile {
            key_path: key_file_path.to_string_lossy().into_owned(),
            passphrase_keyring_ref: None,
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: jump_server.host_fingerprint_sha256.clone(),
        },
    ));

    // ProxyJump 経由のターゲット
    let mut jump_dest = make_target(
        "dest-via-jump",
        RemoteTransportKind::ProxyJump,
        "127.0.0.1",
        dest_server.addr.port(),
        RemoteAuthConfig::PrivateKeyFile {
            key_path: key_file_path.to_string_lossy().into_owned(),
            passphrase_keyring_ref: None,
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: dest_server.host_fingerprint_sha256.clone(),
        },
    );
    jump_dest.jump_target_id = Some("bastion".to_owned());
    resolver.upsert(jump_dest);

    // ProxyCommand 直接 argv 経由のターゲット
    let mut proxy_cmd_target = make_target(
        "dest-via-proxycmd",
        RemoteTransportKind::ProxyCommand,
        "dest.internal",
        22,
        RemoteAuthConfig::PrivateKeyFile {
            key_path: key_file_path.to_string_lossy().into_owned(),
            passphrase_keyring_ref: None,
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: dest_server.host_fingerprint_sha256.clone(),
        },
    );
    proxy_cmd_target.proxy_command_argv = vec![
        tunnel_bin.to_string_lossy().into_owned(),
        "-W".to_owned(),
        "dest.internal:22".to_owned(),
    ];
    resolver.upsert(proxy_cmd_target);

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("dest-via-jump", "tester", "lse_jump", 1);
    verifier.grant("dest-via-proxycmd", "tester", "lse_pcmd", 1);

    let mut extra_env = BTreeMap::new();
    extra_env.insert(
        "NEXUM_TEST_TUNNEL_ADDR".to_owned(),
        dest_server.addr.to_string(),
    );
    let config = RemoteManagerConfig::new(data_dir.path()).with_command_override(
        tunnel_bin.to_string_lossy().into_owned(),
        CommandOverride {
            program: None,
            extra_env,
        },
    );

    let manager = FencedRemoteManager::new(
        config,
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        secrets,
    );

    let jump_out = manager
        .exec(&RemoteExecParams {
            target_id: "dest-via-jump".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: LeaseToken {
                lease_id: "lse_jump".to_owned(),
                lease_epoch: 1,
            },
            command: "echo via-proxy-jump".to_owned(),
            working_dir: None,
            timeout_ms: Some(10_000),
        })
        .await
        .unwrap();
    assert_eq!(jump_out.stdout, "via-proxy-jump\n");

    let pcmd_out = manager
        .exec(&RemoteExecParams {
            target_id: "dest-via-proxycmd".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: LeaseToken {
                lease_id: "lse_pcmd".to_owned(),
                lease_epoch: 1,
            },
            command: "echo via-proxy-command".to_owned(),
            working_dir: None,
            timeout_ms: Some(10_000),
        })
        .await
        .unwrap();
    assert_eq!(pcmd_out.stdout, "via-proxy-command\n");

    manager.shutdown_all().await;
}

// ===========================================================================
// テスト 7: 接続済み双方向コピー中の既存 Loopback TCP ストリーム即時遮断
// ===========================================================================

#[tokio::test]
async fn 双方向コピー中の既存loopbackストリームがフェンシング失効で即時遮断される() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();

    // インプロセス TCP エコーサーバー
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_7", SecretString::new(client_pem))
        .unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(make_target(
        "srv-fwd-live",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_7".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    ));

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-fwd-live", "tester", "lse_live", 1);
    let token = LeaseToken {
        lease_id: "lse_live".to_owned(),
        lease_epoch: 1,
    };

    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        secrets,
    );

    let _forward = manager
        .open_loopback_forward(
            "srv-fwd-live",
            "tester",
            "*",
            &token,
            "127.0.0.1",
            echo_port,
        )
        .await
        .unwrap();

    // 既存 TCP ストリームを接続し、双方向コピーが稼働中であることを確認
    let mut live_stream = TcpStream::connect(_forward.local_addr).await.unwrap();
    live_stream.write_all(b"live-ping").await.unwrap();
    let mut reply = [0u8; 9];
    live_stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"live-ping");

    // 接続を保持したままフェンシング失効を発火
    verifier.revoke("srv-fwd-live", "tester", 2);
    manager
        .on_fence_invalidated("srv-fwd-live", "tester", "lse_live", 1, 2)
        .await;

    // 既存ストリームがタイムアウトせず即時 EOF または切断エラーになることを実証
    let mut probe = [0u8; 16];
    let read_res = tokio::time::timeout(Duration::from_secs(2), live_stream.read(&mut probe))
        .await
        .expect("active loopback stream must close promptly on fence invalidation");
    match read_res {
        Ok(0) | Err(_) => {}
        Ok(n) => panic!("expected closed stream after fence invalidation, got {n} bytes"),
    }
}

// ===========================================================================
// テスト 8: 登録前失効レース（TOCTOU）拒否 & 並列サブスコープ非対象リース継続動作
// ===========================================================================

#[tokio::test]
async fn 登録前失効レースを拒否し並列サブスコープ非対象リースを巻き添え切断しない() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();

    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_8", SecretString::new(client_pem))
        .unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(make_target(
        "srv-subscope",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_8".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    ));

    let verifier = Arc::new(MockFenceVerifier::new());
    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        secrets,
    );

    // --- 8a. 登録前失効レース（TOCTOU）拒否 ---
    // verifier 側がまだ追従していなくても、先に on_fence_invalidated を受信済みなら
    // 失効台帳によりスロット登録前に即 LeaseFencingRejected で拒否されること
    verifier.grant_scope("srv-subscope", "tester", "scope:pre", "lse_pre", 1);
    manager
        .on_fence_invalidated("srv-subscope", "tester", "lse_pre", 1, 2)
        .await;
    let pre_err = manager
        .exec(&RemoteExecParams {
            target_id: "srv-subscope".to_owned(),
            os_user: "tester".to_owned(),
            scope: "scope:pre".to_owned(),
            lease_token: LeaseToken {
                lease_id: "lse_pre".to_owned(),
                lease_epoch: 1,
            },
            command: "echo should-be-rejected".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap_err();
    assert_eq!(pre_err.error_code(), ErrorCode::LeaseFencingRejected);

    // --- 8b. 並列サブスコープ非対象リース (lse_B) の継続動作 ---
    // 同一 (target_id, os_user) 上で lse_B (epoch=1) と lse_A (epoch=2) が並走
    verifier.grant_scope("srv-subscope", "tester", "gpu:1", "lse_B", 1);
    verifier.grant_scope("srv-subscope", "tester", "gpu:0", "lse_A", 2);
    let token_b = LeaseToken {
        lease_id: "lse_B".to_owned(),
        lease_epoch: 1,
    };
    let token_a = LeaseToken {
        lease_id: "lse_A".to_owned(),
        lease_epoch: 2,
    };

    let out_b1 = manager
        .exec(&RemoteExecParams {
            target_id: "srv-subscope".to_owned(),
            os_user: "tester".to_owned(),
            scope: "gpu:1".to_owned(),
            lease_token: token_b.clone(),
            command: "echo b-before".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap();
    assert_eq!(out_b1.stdout, "b-before\n");

    let fwd_b = manager
        .open_loopback_forward(
            "srv-subscope",
            "tester",
            "gpu:1",
            &token_b,
            "127.0.0.1",
            echo_port,
        )
        .await
        .unwrap();

    let out_a1 = manager
        .exec(&RemoteExecParams {
            target_id: "srv-subscope".to_owned(),
            os_user: "tester".to_owned(),
            scope: "gpu:0".to_owned(),
            lease_token: token_a.clone(),
            command: "echo a-before".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap();
    assert_eq!(out_a1.stdout, "a-before\n");

    // lse_A (epoch=2) を失効させ new_floor_epoch=3 を通知（lse_B の epoch=1 < 3）
    verifier.revoke_scope("srv-subscope", "tester", "gpu:0", 3);
    manager
        .on_fence_invalidated("srv-subscope", "tester", "lse_A", 2, 3)
        .await;

    // lse_A は拒否される
    let err_a = manager
        .exec(&RemoteExecParams {
            target_id: "srv-subscope".to_owned(),
            os_user: "tester".to_owned(),
            scope: "gpu:0".to_owned(),
            lease_token: token_a,
            command: "echo a-after".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap_err();
    assert_eq!(err_a.error_code(), ErrorCode::LeaseFencingRejected);

    // lse_B は巻き添え切断されず、既存フォワードも exec も継続成功すること
    let mut client_b = TcpStream::connect(fwd_b.local_addr).await.unwrap();
    client_b.write_all(b"still-alive").await.unwrap();
    let mut reply_b = [0u8; 11];
    client_b.read_exact(&mut reply_b).await.unwrap();
    assert_eq!(&reply_b, b"still-alive");

    let out_b2 = manager
        .exec(&RemoteExecParams {
            target_id: "srv-subscope".to_owned(),
            os_user: "tester".to_owned(),
            scope: "gpu:1".to_owned(),
            lease_token: token_b,
            command: "echo b-after".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap();
    assert_eq!(out_b2.stdout, "b-after\n");

    manager.shutdown_all().await;
}

// ===========================================================================
// テスト 9: 5 MiB 超ファイルに対する sftp_read_file チャンク分割読取
// ===========================================================================

#[tokio::test]
async fn 五mib超ファイルをsftp_read_fileでチャンク分割読取し完全一致を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_dir = tempfile::tempdir().unwrap();

    // 5.5 MiB の決定論的データを作成
    let total_len: usize = 5 * 1024 * 1024 + 512 * 1024;
    let expected: Vec<u8> = (0..total_len)
        .map(|i| ((i * 31 + 17) % 251) as u8)
        .collect();
    fs::write(sandbox_dir.path().join("large.bin"), &expected).unwrap();

    let (client_key, client_pem) = generate_client_keypair();
    let server = MockSshSftpServer::start(
        vec![client_key.public_key().clone()],
        sandbox_dir.path().to_path_buf(),
    )
    .await;

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("ssh_key_9", SecretString::new(client_pem))
        .unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(make_target(
        "srv-large",
        RemoteTransportKind::DirectSsh,
        "127.0.0.1",
        server.addr.port(),
        RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: "ssh_key_9".to_owned(),
        },
        HostKeyPolicy::PinnedSha256 {
            fingerprint: server.host_fingerprint_sha256.clone(),
        },
    ));

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-large", "tester", "lse_large", 1);
    let token = LeaseToken {
        lease_id: "lse_large".to_owned(),
        lease_epoch: 1,
    };

    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        verifier,
        resolver,
        secrets,
    );

    let chunk_size: u32 = 2 * 1024 * 1024;
    let mut offset: u64 = 0;
    let mut collected = Vec::with_capacity(total_len);
    let mut chunk_count = 0usize;

    loop {
        let res = manager
            .sftp_read_file(&SftpReadFileParams {
                target_id: "srv-large".to_owned(),
                os_user: "tester".to_owned(),
                scope: "*".to_owned(),
                lease_token: token.clone(),
                path: "/large.bin".to_owned(),
                offset: Some(offset),
                max_bytes: Some(chunk_size),
            })
            .await
            .unwrap();

        assert_eq!(res.total_size_bytes, total_len as u64);
        let bytes = BASE64_STANDARD.decode(&res.content_base64).unwrap();
        assert_eq!(bytes.len() as u64, res.bytes_read);
        collected.extend_from_slice(&bytes);
        offset += res.bytes_read;
        chunk_count += 1;

        if res.eof {
            break;
        }
        assert!(chunk_count < 10, "too many chunks");
    }

    assert_eq!(chunk_count, 3);
    assert_eq!(collected.len(), expected.len());
    assert_eq!(collected, expected);

    manager.shutdown_all().await;
}

// ===========================================================================
// テスト 10: AwsSsmShell 実行・タイムアウト・フェンシング強制終了
// ===========================================================================

#[tokio::test]
async fn aws_ssm_shellの通常実行とタイムアウトおよびフェンシング強制終了を検証する() {
    let data_dir = tempfile::tempdir().unwrap();
    let tunnel_bin = compiled_mock_cloud_tunnel_bin();

    let mut ssm_target = make_target(
        "srv-ssm-shell",
        RemoteTransportKind::AwsSsmShell,
        "i-0123456789abcdef0",
        22,
        RemoteAuthConfig::CloudIamCli,
        HostKeyPolicy::AcceptNew,
    );
    ssm_target.cloud_preset_id = Some("aws-ssm-shell".to_owned());
    ssm_target
        .cloud_params
        .insert("instance_id".to_owned(), "i-0123456789abcdef0".to_owned());
    ssm_target
        .cloud_params
        .insert("region".to_owned(), "ap-northeast-1".to_owned());

    let resolver = Arc::new(InMemoryTargetResolver::new());
    resolver.upsert(ssm_target);

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("srv-ssm-shell", "tester", "lse_ssm_1", 1);
    let token1 = LeaseToken {
        lease_id: "lse_ssm_1".to_owned(),
        lease_epoch: 1,
    };

    let mut extra_env = BTreeMap::new();
    extra_env.insert("NEXUM_TEST_SSM_SHELL_MODE".to_owned(), "1".to_owned());

    let config = RemoteManagerConfig::new(data_dir.path()).with_command_override(
        "aws",
        CommandOverride {
            program: Some(tunnel_bin.to_string_lossy().into_owned()),
            extra_env,
        },
    );

    let manager = Arc::new(FencedRemoteManager::new(
        config,
        Arc::clone(&verifier) as Arc<dyn LeaseFenceVerifier>,
        resolver,
        Arc::new(InMemorySecretStore::new()),
    ));

    // 10a. 通常実行 (stdout / stderr / exit_code)
    let ok_out = manager
        .exec(&RemoteExecParams {
            target_id: "srv-ssm-shell".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token1.clone(),
            command: "echo_test".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap();
    assert_eq!(ok_out.exit_code, 7);
    assert_eq!(ok_out.stdout, "ssm-stdout-ok\n");
    assert_eq!(ok_out.stderr, "ssm-stderr-warn\n");

    // 10b. タイムアウト強制終了 & 子プロセス回収
    let timeout_started = Instant::now();
    let timeout_err = manager
        .exec(&RemoteExecParams {
            target_id: "srv-ssm-shell".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: token1.clone(),
            command: "sleep_forever".to_owned(),
            working_dir: None,
            timeout_ms: Some(300),
        })
        .await
        .unwrap_err();
    assert_eq!(timeout_err.error_code(), ErrorCode::RemoteConnectionFailed);
    assert!(
        timeout_started.elapsed() < Duration::from_secs(5),
        "aws-ssm-shell timeout took too long: {:?}",
        timeout_started.elapsed()
    );

    // 10c. フェンシング強制終了 + PID 追跡確認 + 子プロセス回収確認
    let mgr_exec = Arc::clone(&manager);
    let token_exec = token1.clone();
    let fence_started = Instant::now();
    let exec_task = tokio::spawn(async move {
        mgr_exec
            .exec(&RemoteExecParams {
                target_id: "srv-ssm-shell".to_owned(),
                os_user: "tester".to_owned(),
                scope: "*".to_owned(),
                lease_token: token_exec,
                command: "sleep_forever".to_owned(),
                working_dir: None,
                timeout_ms: Some(30_000),
            })
            .await
    });

    // 子プロセスが起動し PID が追跡されるまで待機
    let mut tracked_pid = None;
    for _ in 0..40 {
        let pids = manager.active_tunnel_pids(&token1).await;
        if let Some(&pid) = pids.first() {
            tracked_pid = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let child_pid = tracked_pid.expect("aws-ssm-shell child PID must be tracked");

    verifier.revoke("srv-ssm-shell", "tester", 2);
    manager
        .on_fence_invalidated("srv-ssm-shell", "tester", "lse_ssm_1", 1, 2)
        .await;

    let fence_err = exec_task
        .await
        .expect("ssm exec task join")
        .expect_err("ssm exec must abort with LeaseFencingRejected");
    assert_eq!(fence_err.error_code(), ErrorCode::LeaseFencingRejected);
    assert!(
        fence_started.elapsed() < Duration::from_secs(5),
        "aws-ssm-shell fence abort took too long: {:?}",
        fence_started.elapsed()
    );

    let mut exited = false;
    for _ in 0..20 {
        if !is_process_alive(child_pid) {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        exited,
        "aws-ssm-shell child process (pid={child_pid}) must be terminated and reaped"
    );
}

// ===========================================================================
// テスト 11: ProxyJump 自己参照 (A -> A)・循環 (A -> B -> A) 拒否
// ===========================================================================

#[tokio::test]
async fn proxy_jumpの自己参照と循環参照をinvalid_paramsで即拒否する() {
    let data_dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(InMemoryTargetResolver::new());

    let mut self_jump = make_target(
        "jump-self",
        RemoteTransportKind::ProxyJump,
        "127.0.0.1",
        22,
        RemoteAuthConfig::SshAgent,
        HostKeyPolicy::AcceptNew,
    );
    self_jump.jump_target_id = Some("jump-self".to_owned());
    resolver.upsert(self_jump);

    let mut jump_a = make_target(
        "jump-a",
        RemoteTransportKind::ProxyJump,
        "127.0.0.1",
        22,
        RemoteAuthConfig::SshAgent,
        HostKeyPolicy::AcceptNew,
    );
    jump_a.jump_target_id = Some("jump-b".to_owned());
    resolver.upsert(jump_a);

    let mut jump_b = make_target(
        "jump-b",
        RemoteTransportKind::ProxyJump,
        "127.0.0.1",
        22,
        RemoteAuthConfig::SshAgent,
        HostKeyPolicy::AcceptNew,
    );
    jump_b.jump_target_id = Some("jump-a".to_owned());
    resolver.upsert(jump_b);

    let verifier = Arc::new(MockFenceVerifier::new());
    verifier.grant("jump-self", "tester", "lse_self", 1);
    verifier.grant("jump-a", "tester", "lse_cycle", 1);

    let manager = FencedRemoteManager::new(
        RemoteManagerConfig::new(data_dir.path()),
        verifier,
        resolver,
        Arc::new(InMemorySecretStore::new()),
    );

    let self_err = manager
        .exec(&RemoteExecParams {
            target_id: "jump-self".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: LeaseToken {
                lease_id: "lse_self".to_owned(),
                lease_epoch: 1,
            },
            command: "echo never".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap_err();
    assert_eq!(self_err.error_code(), ErrorCode::InvalidParams);

    let cycle_err = manager
        .exec(&RemoteExecParams {
            target_id: "jump-a".to_owned(),
            os_user: "tester".to_owned(),
            scope: "*".to_owned(),
            lease_token: LeaseToken {
                lease_id: "lse_cycle".to_owned(),
                lease_epoch: 1,
            },
            command: "echo never".to_owned(),
            working_dir: None,
            timeout_ms: Some(5_000),
        })
        .await
        .unwrap_err();
    assert_eq!(cycle_err.error_code(), ErrorCode::InvalidParams);
}

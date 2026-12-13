#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs;
use std::time::Duration;

use nexum_core::id::unix_time_ms;
use nexum_worker::{
    RUNTIME_MANIFEST_FILE, RuntimeManifest, ShadowRuntimeManager, WORKER_METADATA_SCHEMA_VERSION,
    WORKER_MIN_COMPATIBLE_VERSION, WORKER_PROTOCOL_VERSION, WorkerError, WorkerInitConfig,
    WorkerKind, WorkerMetadata, WorkerOwner, WorkerToken, WorkerTransport,
    cleanup_stale_worker_dirs, compute_client_proof, compute_file_size_and_sha256,
    compute_server_proof, generate_nonce_hex, read_worker_init, read_worker_metadata,
    read_worker_token, scan_worker_dirs, verify_client_proof, verify_server_proof,
    workers_root_dir, write_worker_init, write_worker_metadata, write_worker_token,
};
use tempfile::TempDir;

#[tokio::test]
async fn shadow_runtimeは遅延複製し同一ハッシュ時はスキップする() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let source_bin = tmp.path().join("nexumd.bin");
    fs::write(&source_bin, b"nexumd-binary-payload-v1.2").expect("write source binary");

    let manager = ShadowRuntimeManager::with_custom_identity(
        data_dir.clone(),
        source_bin.clone(),
        "nexumd-test",
        "1.2.0",
    );
    assert!(manager.cached_runtime_key().is_none());

    let staged = manager.ensure_staged().await.expect("first stage");
    assert!(!staged.reused_existing);
    assert!(staged.binary_path.is_file());
    assert!(staged.runtime_dir.join(RUNTIME_MANIFEST_FILE).is_file());

    let (src_size, src_sha) = compute_file_size_and_sha256(&source_bin).expect("src sha");
    let (dst_size, dst_sha) = compute_file_size_and_sha256(&staged.binary_path).expect("dst sha");
    assert_eq!(src_size, dst_size);
    assert_eq!(src_sha, dst_sha);
    assert_eq!(staged.runtime_key, format!("1.2.0-{}", &src_sha[..12]));
    assert_eq!(
        manager.cached_runtime_key(),
        Some(staged.runtime_key.as_str())
    );

    // 別マネージャが同一バイナリをステージングするとサイズ＋SHA-256 一致により複製スキップされる。
    let manager2 = ShadowRuntimeManager::with_custom_identity(
        data_dir.clone(),
        source_bin.clone(),
        "nexumd-test",
        "1.2.0",
    );
    let staged2 = manager2.ensure_staged().await.expect("second stage");
    assert!(staged2.reused_existing);
    assert_eq!(staged2.runtime_key, staged.runtime_key);
    assert_eq!(staged2.binary_path, staged.binary_path);

    // バイナリ更新時は別ディレクトリへステージングされ旧版を破壊しない。
    fs::write(&source_bin, b"nexumd-binary-payload-v1.2-hotfix").expect("update source binary");
    let manager3 =
        ShadowRuntimeManager::with_custom_identity(data_dir, source_bin, "nexumd-test", "1.2.0");
    let staged3 = manager3.ensure_staged().await.expect("hotfix stage");
    assert!(!staged3.reused_existing);
    assert_ne!(staged3.runtime_key, staged.runtime_key);
    assert!(staged.binary_path.is_file());
    assert!(staged3.binary_path.is_file());
}

#[tokio::test]
async fn shadow_runtime_gcは保護セットと60秒未満を保持し古い未使用版のみ削除する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let source_bin = tmp.path().join("nexumd.bin");
    fs::write(&source_bin, b"current-binary-v1.2").expect("write source");

    let manager = ShadowRuntimeManager::with_custom_identity(
        data_dir.clone(),
        source_bin,
        "nexumd-test",
        "1.2.0",
    );
    let current = manager
        .ensure_staged()
        .await
        .expect("stage current")
        .clone();

    let now_ms = unix_time_ms();
    let old_ms = now_ms.saturating_sub(120_000);
    let recent_ms = now_ms.saturating_sub(10_000);

    let create_dummy_runtime = |key: &str, staged_at_ms: u64| {
        let dir = manager.runtime_root_dir().join(key);
        fs::create_dir_all(&dir).expect("create runtime dir");
        fs::write(dir.join("nexumd-test"), b"old").expect("write bin");
        let manifest = RuntimeManifest {
            version: "1.1.0".to_owned(),
            sha256: "0".repeat(64),
            staged_at_ms,
        };
        fs::write(
            dir.join(RUNTIME_MANIFEST_FILE),
            serde_json::to_vec(&manifest).expect("json"),
        )
        .expect("write manifest");
        dir
    };

    let dir_attached = create_dummy_runtime("1.1.0-attached0001", old_ms);
    let dir_alive_pid = create_dummy_runtime("1.1.0-alivepid0002", old_ms);
    let dir_recent = create_dummy_runtime("1.1.0-recent000003", recent_ms);
    let dir_stale = create_dummy_runtime("1.1.0-stale0000004", old_ms);

    // 生存中 PID（テストプロセス自身）の worker.json を配置して保護対象を確認する。
    let alive_worker_dir = workers_root_dir(&data_dir).join("wrk_alive");
    let alive_meta = WorkerMetadata {
        schema_version: WORKER_METADATA_SCHEMA_VERSION,
        worker_id: "wrk_alive".to_owned(),
        protocol_version: WORKER_PROTOCOL_VERSION,
        min_compatible_version: WORKER_MIN_COMPATIBLE_VERSION,
        worker_semver: "1.1.0".to_owned(),
        runtime_key: "1.1.0-alivepid0002".to_owned(),
        runtime_binary_path: dir_alive_pid.join("nexumd-test"),
        pid: std::process::id(),
        started_at_ms: old_ms,
        owner: WorkerOwner {
            kind: WorkerKind::Session,
            id: "ses_alive".to_owned(),
            driver_id: Some("mock".to_owned()),
        },
        transport: WorkerTransport::TcpLoopback {
            addr: "127.0.0.1:49999".to_owned(),
        },
    };
    write_worker_metadata(&alive_worker_dir, &alive_meta).expect("write alive meta");

    let mut attached_keys = HashSet::new();
    attached_keys.insert("1.1.0-attached0001".to_owned());

    let report = manager
        .gc_unused_runtimes_with_min_age(&attached_keys, Duration::from_secs(60), now_ms)
        .expect("gc");

    assert_eq!(report.removed_keys, vec!["1.1.0-stale0000004".to_owned()]);
    assert!(!dir_stale.exists());
    assert!(current.runtime_dir.exists());
    assert!(dir_attached.exists());
    assert!(dir_alive_pid.exists());
    assert!(dir_recent.exists());
}

#[test]
fn hmac相互認証は正当証明を受理し改ざんやドメイン混用を拒否する() {
    let token = WorkerToken::generate().expect("generate token");
    assert_eq!(token.expose_secret().len(), 64);
    assert_eq!(format!("{token:?}"), "WorkerToken([REDACTED])");
    assert!(WorkerToken::parse("too-short").is_err());

    let other_token = WorkerToken::generate().expect("other token");
    let server_nonce = generate_nonce_hex().expect("server nonce");
    let client_nonce = generate_nonce_hex().expect("client nonce");

    let c2s = compute_client_proof(&token, "wrk_1", &server_nonce, &client_nonce);
    let s2c = compute_server_proof(&token, "wrk_1", &client_nonce, &server_nonce);

    verify_client_proof(&token, "wrk_1", &server_nonce, &client_nonce, &c2s)
        .expect("valid c2s proof");
    verify_server_proof(&token, "wrk_1", &client_nonce, &server_nonce, &s2c)
        .expect("valid s2c proof");

    // ドメイン分離（c2s を s2c として使う / 逆も不可）
    assert!(matches!(
        verify_server_proof(&token, "wrk_1", &client_nonce, &server_nonce, &c2s),
        Err(WorkerError::AuthFailed(_))
    ));
    assert!(matches!(
        verify_client_proof(&token, "wrk_1", &server_nonce, &client_nonce, &s2c),
        Err(WorkerError::AuthFailed(_))
    ));

    // 誤トークン・worker_id 不一致・改ざん hex はすべて拒否される。
    assert!(matches!(
        verify_client_proof(&other_token, "wrk_1", &server_nonce, &client_nonce, &c2s),
        Err(WorkerError::AuthFailed(_))
    ));
    assert!(matches!(
        verify_client_proof(&token, "wrk_other", &server_nonce, &client_nonce, &c2s),
        Err(WorkerError::AuthFailed(_))
    ));
    assert!(matches!(
        verify_client_proof(&token, "wrk_1", &server_nonce, &client_nonce, "zz-not-hex"),
        Err(WorkerError::AuthFailed(_))
    ));
}

#[test]
fn ワーカーメタデータ読み書きと死骸ディレクトリ掃除が正しく動作する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");

    // 生存ワーカー（自 PID）
    let alive_dir = workers_root_dir(&data_dir).join("wrk_alive");
    let token = WorkerToken::generate().expect("token");
    write_worker_token(&alive_dir, &token).expect("write token");
    assert_eq!(read_worker_token(&alive_dir).expect("read token"), token);

    let init = WorkerInitConfig {
        worker_id: "wrk_alive".to_owned(),
        owner: WorkerOwner {
            kind: WorkerKind::Session,
            id: "ses_1".to_owned(),
            driver_id: Some("mock".to_owned()),
        },
        runtime_key: "1.2.0-abcdef012345".to_owned(),
        runtime_binary_path: tmp.path().join("nexumd"),
        daemon_version: "1.2.0".to_owned(),
    };
    write_worker_init(&alive_dir, &init).expect("write init");
    assert_eq!(read_worker_init(&alive_dir).expect("read init"), init);

    let meta = WorkerMetadata {
        schema_version: WORKER_METADATA_SCHEMA_VERSION,
        worker_id: "wrk_alive".to_owned(),
        protocol_version: WORKER_PROTOCOL_VERSION,
        min_compatible_version: WORKER_MIN_COMPATIBLE_VERSION,
        worker_semver: "1.2.0".to_owned(),
        runtime_key: init.runtime_key.clone(),
        runtime_binary_path: init.runtime_binary_path.clone(),
        pid: std::process::id(),
        started_at_ms: unix_time_ms(),
        owner: init.owner.clone(),
        transport: WorkerTransport::TcpLoopback {
            addr: "127.0.0.1:45100".to_owned(),
        },
    };
    write_worker_metadata(&alive_dir, &meta).expect("write meta");
    assert_eq!(read_worker_metadata(&alive_dir).expect("read meta"), meta);

    // 破損したワーカーディレクトリ（worker.json 欠落）
    let broken_dir = workers_root_dir(&data_dir).join("wrk_broken");
    fs::create_dir_all(&broken_dir).expect("create broken dir");
    fs::write(broken_dir.join("worker.json"), b"{not valid json").expect("write corrupt json");

    let scanned = scan_worker_dirs(&data_dir).expect("scan");
    assert_eq!(scanned.len(), 2);

    let removed = cleanup_stale_worker_dirs(&data_dir).expect("cleanup");
    assert_eq!(removed, 1);
    assert!(alive_dir.exists());
    assert!(!broken_dir.exists());
}

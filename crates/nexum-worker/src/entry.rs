//! `<daemon_bin> worker --worker-dir <path>` ワーカープロセスエントリポイント。

use std::path::PathBuf;
use std::sync::Arc;

use nexum_core::brand::manifest_version;
use nexum_core::driver::AgentDriver;
use nexum_core::id::unix_time_ms;

use crate::metadata::{
    read_worker_init, read_worker_token, remove_worker_dir_safely, write_worker_metadata,
};
use crate::protocol::{
    WORKER_METADATA_SCHEMA_VERSION, WORKER_MIN_COMPATIBLE_VERSION, WORKER_PROTOCOL_VERSION,
    WorkerKind, WorkerMetadata,
};
use crate::pty_host::{PtyHostConfig, run_pty_host};
use crate::session_host::{SessionHostConfig, run_session_host};
use crate::spawner::install_worker_signal_guards;
use crate::transport::IpcListener;
use crate::{WorkerCliArgs, WorkerError};

/// `<daemon_bin> worker` プロセスのメイン実行ループ。
///
/// 1. Unix では `SIGHUP` / `SIGINT` 無視ガードを登録
/// 2. `<worker_dir>/worker.init.json` と `<worker_dir>/worker.token` を読み込み
/// 3. OS 既定 IPC リスナー（Unix UDS / Windows Loopback TCP）をバインド
/// 4. `<worker_dir>/worker.json` をアトミック書き込みして `nexumd` へ接続可能を通知
/// 5. `WorkerKind::Session` なら `SessionHost`、`WorkerKind::Pty` なら `PtyHost` を実行
/// 6. クリーン終了時に `<worker_dir>`（および退避ソケット）を安全削除
pub async fn run_worker_process(
    args: WorkerCliArgs,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
) -> Result<(), WorkerError> {
    install_worker_signal_guards();

    let init = read_worker_init(&args.worker_dir)?;
    let token = read_worker_token(&args.worker_dir)?;
    let listener = IpcListener::bind_default(&args.worker_dir, &init.worker_id).await?;
    let transport = listener.transport();

    let metadata = WorkerMetadata {
        schema_version: WORKER_METADATA_SCHEMA_VERSION,
        worker_id: init.worker_id.clone(),
        protocol_version: WORKER_PROTOCOL_VERSION,
        min_compatible_version: WORKER_MIN_COMPATIBLE_VERSION,
        worker_semver: manifest_version(),
        runtime_key: init.runtime_key.clone(),
        runtime_binary_path: init.runtime_binary_path.clone(),
        pid: std::process::id(),
        started_at_ms: unix_time_ms(),
        owner: init.owner.clone(),
        transport,
    };
    write_worker_metadata(&args.worker_dir, &metadata)?;

    // `<data_dir>/workers/<worker_id>` から `<data_dir>` を導出する。
    let data_dir: PathBuf = args
        .worker_dir
        .parent()
        .and_then(|workers| workers.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| args.worker_dir.clone());

    let run_result = match init.owner.kind {
        WorkerKind::Session => {
            let config = SessionHostConfig::new(init.worker_id, data_dir);
            run_session_host(listener, token, config, extra_drivers).await
        }
        WorkerKind::Pty => {
            let config = PtyHostConfig::new(init.worker_id);
            run_pty_host(listener, token, config).await
        }
    };

    remove_worker_dir_safely(&args.worker_dir);
    run_result
}

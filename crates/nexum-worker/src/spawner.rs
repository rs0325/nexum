//! 3OS `#![forbid(unsafe_code)]` デタッチプロセス起動とシグナル保護。
//!
//! - Unix (Linux / macOS): `CommandExt::process_group(0)` + `Stdio::null()`
//! - Windows: `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`
//!   （`ERROR_ACCESS_DENIED (5)` 時は `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` へ自動フォールバック）

use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::WorkerError;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
#[cfg(windows)]
const WINDOWS_ERROR_ACCESS_DENIED: i32 = 5;

/// デタッチ起動されたワーカー子プロセスハンドル。
///
/// Rust 標準ライブラリの `Child` は `Drop` 時に子プロセスを終了させないため、
/// 起動確認後にそのまま手放してもワーカーは独立して生存し続ける。
#[derive(Debug)]
pub struct DetachedWorkerChild {
    child: Child,
    pid: u32,
}

impl DetachedWorkerChild {
    /// ワーカープロセスの OS PID を返す。
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 起動直後に異常終了していないかを非ブロッキングで確認する。
    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, WorkerError> {
        Ok(self.child.try_wait()?)
    }

    /// 起動キャンセル・失敗時に自分が起動した子プロセスのみを強制終了して回収する。
    pub fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// シャドウバイナリから `<daemon_bin> worker --worker-dir <worker_dir>` をデタッチ起動する。
///
/// 秘密トークンや API キーは一切 CLI 引数に含めない。
pub fn spawn_detached_worker(
    binary_path: &Path,
    worker_dir: &Path,
) -> Result<DetachedWorkerChild, WorkerError> {
    let args = ["worker", "--worker-dir"];
    let child = spawn_detached_command(binary_path, &args, worker_dir)?;
    let pid = child.id();
    Ok(DetachedWorkerChild { child, pid })
}

#[cfg(unix)]
fn spawn_detached_command(
    binary_path: &Path,
    prefix_args: &[&str],
    worker_dir: &Path,
) -> Result<Child, WorkerError> {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(binary_path);
    cmd.args(prefix_args)
        .arg(worker_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

    Ok(cmd.spawn()?)
}

#[cfg(windows)]
fn spawn_detached_command(
    binary_path: &Path,
    prefix_args: &[&str],
    worker_dir: &Path,
) -> Result<Child, WorkerError> {
    use std::os::windows::process::CommandExt;

    let primary_flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB;
    let fallback_flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;

    let mut cmd = Command::new(binary_path);
    cmd.args(prefix_args)
        .arg(worker_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(primary_flags);

    match cmd.spawn() {
        Ok(child) => Ok(child),
        Err(err) if err.raw_os_error() == Some(WINDOWS_ERROR_ACCESS_DENIED) => {
            tracing::debug!(
                "CREATE_BREAKAWAY_FROM_JOB denied (ERROR_ACCESS_DENIED); falling back to CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP"
            );
            let mut fallback = Command::new(binary_path);
            fallback
                .args(prefix_args)
                .arg(worker_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(fallback_flags);
            Ok(fallback.spawn()?)
        }
        Err(err) => Err(err.into()),
    }
}

/// ワーカープロセス側で親端末切断由来のシグナル (`SIGHUP` / `SIGINT`) を無視するガードを起動する。
///
/// Unix 環境では `tokio::signal::unix::signal` ストリームをバックグラウンドで読み捨て、
/// 認証済み IPC の `Shutdown` または明示的な `SIGTERM` でのみ終了するようにする。
pub fn install_worker_signal_guards() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        if let Ok(mut sighup) = signal(SignalKind::hangup()) {
            tokio::spawn(async move { while sighup.recv().await.is_some() {} });
        }
        if let Ok(mut sigint) = signal(SignalKind::interrupt()) {
            tokio::spawn(async move { while sigint.recv().await.is_some() {} });
        }
    }
}

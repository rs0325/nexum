#![forbid(unsafe_code)]
//! 同一 `data_dir` に対する `nexumd` 多重起動を OS ファイルロックで防止する排他制御モジュール。
//!
//! - `DaemonDataDirLock::try_acquire`: `<data_dir>/daemon.lock` に非ブロッキング排他ロックを取得する。
//! - `probe_daemon_data_dir_lock`: ロックファイルを作成・改変せず、共有ロック試行で保持中かを判定する。
//! - `Drop` 時は `daemon.lock` を削除（unlink）せず、ファイルハンドル解放による OS カーネル自動解放へ委ねる。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// `<data_dir>` 配下に作成する排他ロックファイル名。
pub const DAEMON_LOCK_FILE_NAME: &str = "daemon.lock";

/// 同一 `data_dir` のロック競合で `nexumd` が終了する際の専用終了コード。
pub const EXIT_CODE_LOCK_CONFLICT: u8 = 73;

/// ポート占有（`AddrInUse`）で `nexumd` が終了する際の専用終了コード。
pub const EXIT_CODE_PORT_IN_USE: u8 = 74;

/// 同一 `data_dir` に対する `nexumd` 排他ロックガード。
///
/// ロック解放時の inode 置換レース（Unix）およびオープン中削除失敗（Windows）を避けるため、
/// `Drop` でロックファイルを削除せず OS カーネルによるハンドル解放時の自動ロック解除に委ねる。
#[derive(Debug)]
pub struct DaemonDataDirLock {
    _file: File,
    path: PathBuf,
}

impl DaemonDataDirLock {
    /// `<data_dir>/daemon.lock` に非ブロッキング排他ロックを取得する。
    ///
    /// - 既に別プロセスまたは別ハンドルが排他ロックを保持している場合は `io::ErrorKind::AlreadyExists` を返す。
    /// - `daemon.lock` がシンボリックリンクや通常ファイル以外の場合は `io::ErrorKind::InvalidInput` を返す。
    pub fn try_acquire(data_dir: &Path) -> io::Result<Self> {
        let data_dir_canon = fs::canonicalize(data_dir)?;
        if !fs::metadata(&data_dir_canon)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "daemon data_dir is not a directory: {}",
                    data_dir_canon.display()
                ),
            ));
        }

        let lock_path = data_dir_canon.join(DAEMON_LOCK_FILE_NAME);
        reject_symlink_or_non_regular_if_exists(&lock_path)?;

        let file = open_lock_file_for_acquire(&lock_path)?;
        verify_opened_lock_file(&data_dir_canon, &lock_path, &file)?;

        match file.try_lock() {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                }
                Ok(Self {
                    _file: file,
                    path: lock_path,
                })
            }
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "daemon data_dir lock is already held: {}",
                    lock_path.display()
                ),
            )),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }

    /// ロックファイルの正規化パスを返す。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// `<data_dir>/daemon.lock` が現在排他ロック保持中かを非破壊でプローブする。
///
/// - `data_dir` または `daemon.lock` が未存在の場合は何も作成せず `Ok(false)` を返す。
/// - `daemon.lock` がシンボリックリンクや通常ファイル以外の場合は `io::ErrorKind::InvalidInput` を返す。
pub fn probe_daemon_data_dir_lock(data_dir: &Path) -> io::Result<bool> {
    let data_dir_canon = match fs::canonicalize(data_dir) {
        Ok(canon) => canon,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !fs::metadata(&data_dir_canon)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "daemon data_dir is not a directory: {}",
                data_dir_canon.display()
            ),
        ));
    }

    let lock_path = data_dir_canon.join(DAEMON_LOCK_FILE_NAME);
    match fs::symlink_metadata(&lock_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "daemon lock path must be a regular file (not symlink): {}",
                        lock_path.display()
                    ),
                ));
            }
        }
    }

    let file = match OpenOptions::new().read(true).open(&lock_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    verify_opened_lock_file(&data_dir_canon, &lock_path, &file)?;

    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            drop(file);
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

fn reject_symlink_or_non_regular_if_exists(lock_path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(lock_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "daemon lock path must be a regular file (not symlink): {}",
                        lock_path.display()
                    ),
                ));
            }
            Ok(())
        }
    }
}

fn open_lock_file_for_acquire(lock_path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(lock_path)
}

fn verify_opened_lock_file(data_dir_canon: &Path, lock_path: &Path, file: &File) -> io::Result<()> {
    let path_meta = fs::symlink_metadata(lock_path)?;
    if path_meta.file_type().is_symlink() || !path_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "daemon lock path must be a regular file (not symlink): {}",
                lock_path.display()
            ),
        ));
    }

    let lock_canon = fs::canonicalize(lock_path)?;
    if !lock_canon.starts_with(data_dir_canon)
        || lock_canon != data_dir_canon.join(DAEMON_LOCK_FILE_NAME)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "daemon lock path escapes data_dir boundary: {}",
                lock_canon.display()
            ),
        ));
    }

    let file_meta = file.metadata()?;
    if !file_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "opened daemon lock handle is not a regular file: {}",
                lock_path.display()
            ),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file_meta.dev() != path_meta.dev() || file_meta.ino() != path_meta.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "daemon lock inode mismatch after open (possible race): {}",
                    lock_path.display()
                ),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("nexum-lock-test-{prefix}-{pid}-{id}"));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn try_acquireは二重取得をalready_existsで拒否し解放後に再取得できる() {
        let tmp = TempDirGuard::new("conflict-reacquire");

        let lock1 = DaemonDataDirLock::try_acquire(&tmp.path).expect("first acquire must succeed");
        assert!(lock1.path().ends_with(DAEMON_LOCK_FILE_NAME));

        let err = DaemonDataDirLock::try_acquire(&tmp.path)
            .expect_err("second acquire on same data_dir must fail");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        drop(lock1);
        // Drop 後も daemon.lock ファイル自体は削除しない設計不変条件を確認
        assert!(tmp.path.join(DAEMON_LOCK_FILE_NAME).is_file());

        let lock2 =
            DaemonDataDirLock::try_acquire(&tmp.path).expect("reacquire after drop must succeed");
        drop(lock2);
    }

    #[test]
    fn probe_daemon_data_dir_lockは未作成時に作成せず保持状態遷移を正確に検知する() {
        let missing_dir = std::env::temp_dir().join(format!(
            "nexum-lock-missing-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&missing_dir);
        assert!(!probe_daemon_data_dir_lock(&missing_dir).expect("probe missing dir"));
        assert!(!missing_dir.exists(), "probe must not create data_dir");

        let tmp = TempDirGuard::new("probe-transition");
        assert!(!probe_daemon_data_dir_lock(&tmp.path).expect("probe before lock"));
        assert!(
            !tmp.path.join(DAEMON_LOCK_FILE_NAME).exists(),
            "probe must not create daemon.lock"
        );

        let lock = DaemonDataDirLock::try_acquire(&tmp.path).expect("acquire lock");
        assert!(probe_daemon_data_dir_lock(&tmp.path).expect("probe while held"));

        drop(lock);
        assert!(!probe_daemon_data_dir_lock(&tmp.path).expect("probe after release"));
    }

    #[test]
    fn daemon_lockがシンボリックリンクの場合はtry_acquireもprobeもinvalid_inputで拒否する() {
        let tmp = TempDirGuard::new("symlink-reject");
        let outside = TempDirGuard::new("symlink-target");
        let target_file = outside.path.join("outside.lock");
        fs::write(&target_file, b"outside").expect("create target file");
        let lock_link = tmp.path.join(DAEMON_LOCK_FILE_NAME);

        #[cfg(unix)]
        let symlink_result = std::os::unix::fs::symlink(&target_file, &lock_link);
        #[cfg(windows)]
        let symlink_result = std::os::windows::fs::symlink_file(&target_file, &lock_link);

        if let Err(err) = symlink_result {
            // Windows の非管理者環境等、シンボリックリンク作成権限がない場合のみスキップ
            #[cfg(windows)]
            if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) {
                return;
            }
            panic!("failed to create symlink for test: {err}");
        }

        let acquire_err = DaemonDataDirLock::try_acquire(&tmp.path)
            .expect_err("symlink daemon.lock must be rejected on acquire");
        assert_eq!(acquire_err.kind(), io::ErrorKind::InvalidInput);

        let probe_err = probe_daemon_data_dir_lock(&tmp.path)
            .expect_err("symlink daemon.lock must be rejected on probe");
        assert_eq!(probe_err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn unixではdaemon_lockのパーミッションが0600に設定・矯正される() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDirGuard::new("unix-mode");
        let lock_path = tmp.path.join(DAEMON_LOCK_FILE_NAME);
        fs::write(&lock_path, b"").expect("precreate lock file");
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644))
            .expect("loosen permissions");

        let lock = DaemonDataDirLock::try_acquire(&tmp.path).expect("acquire lock");
        let mode = fs::metadata(lock.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        drop(lock);
    }
}

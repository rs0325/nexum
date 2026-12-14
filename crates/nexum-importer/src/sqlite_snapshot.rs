//! ロックフリー読み取り専用 SQLite ハイブリッド基盤（ゼロコピー WAL MVCC + TempDir フォールバック）。
//!
//! - 大容量 DB（`> 64 MiB`〜`16 GiB`）: ゼロコピー直接読み取り専用 WAL MVCC
//!   （`read_only(true)` + `create_if_missing(false)` + `PRAGMA query_only = ON`）で
//!   ディスク複製なし・`< 1 ms` 高速指紋算出で安全に読み取る。
//! - 小容量 DB（`<= 64 MiB`）および `-shm` 不在／破損時のフォールバック（`<= 512 MiB`）:
//!   `TempDir` へストリーミング複製したうえで Torn-SHM 復旧付き読み取り専用接続で読み取る。

use std::collections::HashSet;
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use nexum_core::importer::ImportError;
use nexum_core::security::{
    DIRECT_SQLITE_PREFER_THRESHOLD_BYTES, MAX_IMPORT_SQLITE_DIRECT_BYTES,
    MAX_IMPORT_SQLITE_SNAPSHOT_BYTES, validate_import_sqlite_source_path_with_limit,
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

use crate::common::{map_security_error, normalize_display_hint};

const SQLITE_MAGIC_HEADER: &[u8; 16] = b"SQLite format 3\0";
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const FAST_FINGERPRINT_HEAD_BYTES: usize = 4096;
const DIRECT_BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const WINDOWS_RETRY_ATTEMPTS: usize = 3;
const WINDOWS_RETRY_BACKOFF: Duration = Duration::from_millis(15);

/// SQLite スナップショット作成時のメタデータ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteSnapshotMeta {
    /// 正規化済み（シンボリックリンク解決・verbatim 除去済み）の元 DB パス。
    pub canonical_source_path: PathBuf,
    /// 本体 + `-wal` ストリームから算出した SHA-256（小文字 16 進）。
    pub db_family_sha256: String,
    /// 本体 + 随伴 `-wal` / `-shm` の合計複製バイト数。
    pub total_bytes: u64,
    /// 本体または `-wal` の最新更新時刻（UNIX ミリ秒）。
    pub modified_at_ms: Option<u64>,
}

fn companion_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn is_retryable_open_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_SHARING_VIOLATION (32) / ERROR_LOCK_VIOLATION (33)
        if matches!(err.raw_os_error(), Some(32 | 33)) {
            return true;
        }
    }
    false
}

fn open_readonly_with_retry(path: &Path) -> io::Result<File> {
    let mut last_err = None;
    for attempt in 0..WINDOWS_RETRY_ATTEMPTS {
        match File::open(path) {
            Ok(file) => return Ok(file),
            Err(err) if is_retryable_open_error(&err) => {
                last_err = Some(err);
                if attempt + 1 < WINDOWS_RETRY_ATTEMPTS {
                    thread::sleep(WINDOWS_RETRY_BACKOFF);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("failed to open sqlite source file")))
}

fn metadata_modified_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

fn file_modified_ms(path: &Path) -> Option<u64> {
    metadata_modified_ms(&fs::symlink_metadata(path).ok()?)
}

fn read_prefix_bytes(file: &mut File, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; max_bytes];
    let mut total = 0usize;
    while total < max_bytes {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}

struct FastFingerprintInfo {
    meta: SqliteSnapshotMeta,
    has_non_empty_wal: bool,
    has_shm: bool,
    has_valid_shm_header: bool,
}

const SQLITE_WAL_INDEX_VERSION: u32 = 3_007_000;
const SQLITE_WAL_INDEX_HDR_BYTES: usize = 48;
const SHM_HEADER_RETRY_ATTEMPTS: usize = 3;
const SHM_HEADER_RETRY_DELAY: Duration = Duration::from_millis(5);

fn is_valid_wal_shm_header(head: &[u8]) -> bool {
    if head.len() < SQLITE_WAL_INDEX_HDR_BYTES * 2 {
        return false;
    }
    let version = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    // SQLite WalIndexHdr.isInit（先頭 12 バイト目）が非ゼロであることを検証
    let is_init = head[12] != 0;
    version == SQLITE_WAL_INDEX_VERSION
        && is_init
        && head[..SQLITE_WAL_INDEX_HDR_BYTES]
            == head[SQLITE_WAL_INDEX_HDR_BYTES..SQLITE_WAL_INDEX_HDR_BYTES * 2]
}

fn has_valid_wal_shm_header_with_retry(shm_path: &Path) -> bool {
    for attempt in 0..SHM_HEADER_RETRY_ATTEMPTS {
        if let Ok(mut shm_file) = open_readonly_with_retry(shm_path)
            && let Ok(shm_head) = read_prefix_bytes(&mut shm_file, SQLITE_WAL_INDEX_HDR_BYTES * 2)
            && is_valid_wal_shm_header(&shm_head)
        {
            return true;
        }
        if attempt + 1 < SHM_HEADER_RETRY_ATTEMPTS {
            thread::sleep(SHM_HEADER_RETRY_DELAY);
        }
    }
    false
}

/// 先頭 4 KiB の SQLite/WAL ヘッダ + サイズ + mtime + 正規化パスから `< 1 ms` で
/// 決定論的な SHA-256 指紋を算出する（マジックヘッダ検証および随伴 symlink 再検証も実施）。
fn compute_fast_sqlite_fingerprint(
    canonical: &Path,
    display_hint: &str,
) -> Result<FastFingerprintInfo, ImportError> {
    let mut db_file = open_readonly_with_retry(canonical).map_err(|err| {
        ImportError::Io(format!(
            "failed to open SQLite source {display_hint}: {err}"
        ))
    })?;
    let head = read_prefix_bytes(&mut db_file, FAST_FINGERPRINT_HEAD_BYTES).map_err(|err| {
        ImportError::Io(format!(
            "failed to read SQLite header {display_hint}: {err}"
        ))
    })?;
    drop(db_file);

    if head.len() < SQLITE_MAGIC_HEADER.len() {
        return Err(ImportError::UnsupportedFormat(format!(
            "file is too small to be a SQLite 3 database: {display_hint}"
        )));
    }
    if &head[..SQLITE_MAGIC_HEADER.len()] != SQLITE_MAGIC_HEADER {
        return Err(ImportError::UnsupportedFormat(format!(
            "file is not a valid SQLite 3 database: {display_hint}"
        )));
    }

    let db_meta = fs::symlink_metadata(canonical).map_err(|err| {
        ImportError::Io(format!(
            "failed to stat SQLite source {display_hint}: {err}"
        ))
    })?;
    if db_meta.file_type().is_symlink() || !db_meta.file_type().is_file() {
        return Err(ImportError::InvalidSourcePath(format!(
            "SQLite import source must be a regular non-symlink file: {display_hint}"
        )));
    }

    let db_len = db_meta.len();
    let db_mtime_ms = metadata_modified_ms(&db_meta);
    let mut total_bytes = db_len;
    let mut modified_at_ms = db_mtime_ms;
    let mut has_non_empty_wal = false;
    let mut has_shm = false;
    let mut has_valid_shm_header = false;

    let mut hasher = Sha256::new();
    hasher.update(b"nexum-sqlite-direct-v1\0");
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(db_len.to_le_bytes());
    hasher.update(db_mtime_ms.unwrap_or(0).to_le_bytes());
    hasher.update((head.len() as u32).to_le_bytes());
    hasher.update(&head);

    let src_wal = companion_path(canonical, "-wal");
    match fs::symlink_metadata(&src_wal) {
        Ok(wal_meta) => {
            if wal_meta.file_type().is_symlink() {
                return Err(ImportError::InvalidSourcePath(format!(
                    "symbolic link is not permitted for SQLite companion file (-wal): {display_hint}"
                )));
            }
            if wal_meta.file_type().is_file() {
                match open_readonly_with_retry(&src_wal)
                    .and_then(|mut f| read_prefix_bytes(&mut f, FAST_FINGERPRINT_HEAD_BYTES))
                {
                    Ok(wal_head) => {
                        let wal_len = wal_meta.len();
                        let wal_mtime_ms = metadata_modified_ms(&wal_meta);
                        total_bytes = total_bytes.saturating_add(wal_len);
                        if let Some(wm) = wal_mtime_ms {
                            modified_at_ms = Some(modified_at_ms.map_or(wm, |m| m.max(wm)));
                        }
                        has_non_empty_wal = wal_len > 0;
                        hasher.update(b"wal\0");
                        hasher.update(wal_len.to_le_bytes());
                        hasher.update(wal_mtime_ms.unwrap_or(0).to_le_bytes());
                        hasher.update((wal_head.len() as u32).to_le_bytes());
                        hasher.update(&wal_head);
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        // チェックポイント競合で -wal が消失した場合は WAL なしとして継続
                    }
                    Err(err) => {
                        return Err(ImportError::Io(format!(
                            "failed to read SQLite companion (-wal) for {display_hint}: {err}"
                        )));
                    }
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ImportError::Io(format!(
                "failed to stat SQLite companion (-wal) for {display_hint}: {err}"
            )));
        }
    }

    let src_shm = companion_path(canonical, "-shm");
    match fs::symlink_metadata(&src_shm) {
        Ok(shm_meta) => {
            if shm_meta.file_type().is_symlink() {
                return Err(ImportError::InvalidSourcePath(format!(
                    "symbolic link is not permitted for SQLite companion file (-shm): {display_hint}"
                )));
            }
            if shm_meta.file_type().is_file() {
                has_shm = true;
                total_bytes = total_bytes.saturating_add(shm_meta.len());
                has_valid_shm_header = has_valid_wal_shm_header_with_retry(&src_shm);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ImportError::Io(format!(
                "failed to stat SQLite companion (-shm) for {display_hint}: {err}"
            )));
        }
    }

    if total_bytes > MAX_IMPORT_SQLITE_DIRECT_BYTES {
        return Err(ImportError::FileTooLarge {
            path: display_hint.to_owned(),
            size_bytes: total_bytes,
            limit_bytes: MAX_IMPORT_SQLITE_DIRECT_BYTES,
        });
    }

    Ok(FastFingerprintInfo {
        meta: SqliteSnapshotMeta {
            canonical_source_path: canonical.to_path_buf(),
            db_family_sha256: hex::encode(hasher.finalize()),
            total_bytes,
            modified_at_ms,
        },
        has_non_empty_wal,
        has_shm,
        has_valid_shm_header,
    })
}

enum CopyError {
    NotFound(io::Error),
    Import(ImportError),
}

impl CopyError {
    fn into_import_error(self, display_hint: &str) -> ImportError {
        match self {
            Self::NotFound(err) => ImportError::Io(format!(
                "failed to open SQLite source {display_hint}: {err}"
            )),
            Self::Import(err) => err,
        }
    }
}

fn stream_copy_bounded(
    src_path: &Path,
    dst_path: &Path,
    display_hint: &str,
    total_copied: &mut u64,
    mut hasher: Option<&mut Sha256>,
    verify_sqlite_magic: bool,
) -> Result<(), CopyError> {
    let mut src = open_readonly_with_retry(src_path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            CopyError::NotFound(err)
        } else {
            CopyError::Import(ImportError::Io(format!(
                "failed to open SQLite source {display_hint}: {err}"
            )))
        }
    })?;
    let meta = src.metadata().map_err(|err| {
        CopyError::Import(ImportError::Io(format!(
            "failed to stat SQLite source {display_hint}: {err}"
        )))
    })?;
    if !meta.is_file() {
        return Err(CopyError::Import(ImportError::InvalidSourcePath(format!(
            "SQLite import source must be a regular file: {display_hint}"
        ))));
    }

    let mut dst = File::create(dst_path).map_err(|err| {
        CopyError::Import(ImportError::Io(format!(
            "failed to create snapshot temp file: {err}"
        )))
    })?;

    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    let mut header_checked = !verify_sqlite_magic;
    let mut header_buf = [0u8; 16];
    let mut header_len: usize = 0;

    loop {
        let n = src.read(&mut buf).map_err(|err| {
            CopyError::Import(ImportError::Io(format!(
                "failed to read SQLite source {display_hint}: {err}"
            )))
        })?;
        if n == 0 {
            break;
        }

        let chunk = &buf[..n];
        if !header_checked {
            let need = 16 - header_len;
            let take = need.min(chunk.len());
            header_buf[header_len..header_len + take].copy_from_slice(&chunk[..take]);
            header_len += take;
            if header_len == 16 {
                if &header_buf != SQLITE_MAGIC_HEADER {
                    return Err(CopyError::Import(ImportError::UnsupportedFormat(format!(
                        "file is not a valid SQLite 3 database: {display_hint}"
                    ))));
                }
                header_checked = true;
            }
        }

        *total_copied = total_copied.saturating_add(n as u64);
        if *total_copied > MAX_IMPORT_SQLITE_SNAPSHOT_BYTES {
            return Err(CopyError::Import(ImportError::FileTooLarge {
                path: display_hint.to_owned(),
                size_bytes: *total_copied,
                limit_bytes: MAX_IMPORT_SQLITE_SNAPSHOT_BYTES,
            }));
        }

        if let Some(h) = hasher.as_deref_mut() {
            h.update(chunk);
        }

        dst.write_all(chunk).map_err(|err| {
            CopyError::Import(ImportError::Io(format!(
                "failed to write snapshot temp file: {err}"
            )))
        })?;
    }

    if verify_sqlite_magic && !header_checked {
        return Err(CopyError::Import(ImportError::UnsupportedFormat(format!(
            "file is too small to be a SQLite 3 database: {display_hint}"
        ))));
    }

    dst.flush().map_err(|err| {
        CopyError::Import(ImportError::Io(format!(
            "failed to flush snapshot temp file: {err}"
        )))
    })?;
    Ok(())
}

/// ランタイム非依存の同期→非同期ブリッジ。
///
/// 既存の Tokio ランタイム内（`spawn_blocking` や `#[tokio::test]` 等）から呼ばれた場合でも
/// `std::thread::scope` 上の独立スレッドで軽量 `new_current_thread()` ランタイムを起動し、
/// ネスト `block_on` パニックを構造的に防止する。
pub fn run_sqlite_future<F, T>(fut: F) -> Result<T, ImportError>
where
    F: Future<Output = Result<T, ImportError>> + Send,
    T: Send,
{
    let exec = move || -> Result<T, ImportError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                ImportError::Io(format!("failed to build snapshot tokio runtime: {err}"))
            })?;
        rt.block_on(fut)
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        thread::scope(|scope| {
            scope
                .spawn(exec)
                .join()
                .map_err(|_| ImportError::Io("snapshot worker thread panicked".to_owned()))?
        })
    } else {
        exec()
    }
}

async fn open_readonly_snapshot_pool(
    snap_db_path: &Path,
    has_wal: bool,
) -> Result<SqlitePool, ImportError> {
    let ro_opts = SqliteConnectOptions::new()
        .filename(snap_db_path)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(Duration::from_millis(500))
        .pragma("query_only", "ON")
        .pragma("temp_store", "MEMORY");

    let first_attempt = async {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(ro_opts.clone())
            .await?;
        if let Err(err) = sqlx::query_scalar::<_, i64>("SELECT 1 FROM sqlite_master LIMIT 1")
            .fetch_optional(&pool)
            .await
        {
            pool.close().await;
            return Err(err);
        }
        Ok(pool)
    }
    .await;

    match first_attempt {
        Ok(pool) => Ok(pool),
        Err(first_err) if has_wal => {
            // Torn/不在 -shm フォールバック（TempDir 内コピー限定）:
            // 一時ディレクトリ内の -shm のみを削除し、query_only=ON 接続で WAL インデックスを安全再構築後、
            // 再度 read_only(true) で開き直す。元アプリ側ファイルには一切触れない。
            let snap_shm = companion_path(snap_db_path, "-shm");
            let _ = fs::remove_file(&snap_shm);

            let recover_opts = SqliteConnectOptions::new()
                .filename(snap_db_path)
                .read_only(false)
                .create_if_missing(false)
                .busy_timeout(Duration::from_millis(500))
                .pragma("query_only", "ON")
                .pragma("temp_store", "MEMORY");

            if let Ok(recover_pool) = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(recover_opts)
                .await
            {
                let _ = sqlx::query_scalar::<_, i64>("SELECT 1 FROM sqlite_master LIMIT 1")
                    .fetch_optional(&recover_pool)
                    .await;
                recover_pool.close().await;
            }

            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(ro_opts)
                .await
                .map_err(|err| {
                    ImportError::ParseFailed(format!(
                        "failed to open SQLite snapshot after WAL recovery ({first_err}): {err}"
                    ))
                })?;

            if let Err(err) = sqlx::query_scalar::<_, i64>("SELECT 1 FROM sqlite_master LIMIT 1")
                .fetch_optional(&pool)
                .await
            {
                pool.close().await;
                return Err(ImportError::ParseFailed(format!(
                    "failed to query SQLite snapshot after WAL recovery: {err}"
                )));
            }

            Ok(pool)
        }
        Err(err) => Err(ImportError::ParseFailed(format!(
            "failed to open read-only SQLite snapshot: {err}"
        ))),
    }
}

async fn open_direct_readonly_pool(canonical_db_path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let ro_opts = SqliteConnectOptions::new()
        .filename(canonical_db_path)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(DIRECT_BUSY_TIMEOUT)
        .pragma("query_only", "ON")
        .pragma("temp_store", "MEMORY");

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(ro_opts)
        .await?;
    if let Err(err) = sqlx::query_scalar::<_, i64>("SELECT 1 FROM sqlite_master LIMIT 1")
        .fetch_optional(&pool)
        .await
    {
        pool.close().await;
        return Err(err);
    }
    Ok(pool)
}

enum DirectReadOutcome<T, F> {
    Completed(Result<T, ImportError>),
    ProbeFailed { query_fn: F, err_msg: String },
}

fn with_tempdir_snapshot<F, Fut, T>(
    canonical: &Path,
    display_hint: &str,
    query_fn: F,
) -> Result<T, ImportError>
where
    F: FnOnce(SqlitePool, SqliteSnapshotMeta) -> Fut + Send,
    Fut: Future<Output = Result<T, ImportError>> + Send,
    T: Send,
{
    let temp_dir = tempfile::Builder::new()
        .prefix("nexum-import-snap-")
        .tempdir()
        .map_err(|err| ImportError::Io(format!("failed to create snapshot tempdir: {err}")))?;

    let snap_db_path = temp_dir.path().join("snapshot.sqlite");
    let snap_wal_path = companion_path(&snap_db_path, "-wal");
    let snap_shm_path = companion_path(&snap_db_path, "-shm");

    let mut total_copied: u64 = 0;
    let mut hasher = Sha256::new();

    stream_copy_bounded(
        canonical,
        &snap_db_path,
        display_hint,
        &mut total_copied,
        Some(&mut hasher),
        true,
    )
    .map_err(|err| err.into_import_error(display_hint))?;

    let mut modified_at_ms = file_modified_ms(canonical);
    let mut has_wal = false;

    let src_wal = companion_path(canonical, "-wal");
    match fs::symlink_metadata(&src_wal) {
        Ok(wal_meta) => {
            if wal_meta.file_type().is_symlink() {
                return Err(ImportError::InvalidSourcePath(format!(
                    "symbolic link is not permitted for SQLite companion file (-wal): {display_hint}"
                )));
            }
            if wal_meta.file_type().is_file() {
                let mut wal_hasher = Sha256::new();
                let mut wal_copied = total_copied;
                match stream_copy_bounded(
                    &src_wal,
                    &snap_wal_path,
                    display_hint,
                    &mut wal_copied,
                    Some(&mut wal_hasher),
                    false,
                ) {
                    Ok(()) => {
                        total_copied = wal_copied;
                        has_wal = true;
                        hasher.update(b"wal:");
                        hasher.update(wal_hasher.finalize());
                        if let Some(wal_mtime) = file_modified_ms(&src_wal) {
                            modified_at_ms =
                                Some(modified_at_ms.map_or(wal_mtime, |m| m.max(wal_mtime)));
                        }
                    }
                    Err(CopyError::NotFound(_)) => {
                        // チェックポイント直後に -wal が消失したレースは本体のみで継続
                        let _ = fs::remove_file(&snap_wal_path);
                    }
                    Err(CopyError::Import(err)) => {
                        let _ = fs::remove_file(&snap_wal_path);
                        return Err(err);
                    }
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ImportError::Io(format!(
                "failed to stat SQLite companion (-wal) for {display_hint}: {err}"
            )));
        }
    }

    let src_shm = companion_path(canonical, "-shm");
    if has_wal {
        match fs::symlink_metadata(&src_shm) {
            Ok(shm_meta) => {
                if shm_meta.file_type().is_symlink() {
                    return Err(ImportError::InvalidSourcePath(format!(
                        "symbolic link is not permitted for SQLite companion file (-shm): {display_hint}"
                    )));
                }
                if shm_meta.file_type().is_file() {
                    let mut shm_copied = total_copied;
                    match stream_copy_bounded(
                        &src_shm,
                        &snap_shm_path,
                        display_hint,
                        &mut shm_copied,
                        None,
                        false,
                    ) {
                        Ok(()) => {
                            total_copied = shm_copied;
                        }
                        Err(CopyError::NotFound(_)) => {
                            // -shm がレースで消失した場合は TempDir 内フォールバック再構築に委ねる
                            let _ = fs::remove_file(&snap_shm_path);
                        }
                        Err(CopyError::Import(err)) => {
                            let _ = fs::remove_file(&snap_shm_path);
                            return Err(err);
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ImportError::Io(format!(
                    "failed to stat SQLite companion (-shm) for {display_hint}: {err}"
                )));
            }
        }
    }

    let meta = SqliteSnapshotMeta {
        canonical_source_path: canonical.to_path_buf(),
        db_family_sha256: hex::encode(hasher.finalize()),
        total_bytes: total_copied,
        modified_at_ms,
    };

    let result = run_sqlite_future(async move {
        let pool = open_readonly_snapshot_pool(&snap_db_path, has_wal).await?;
        let out = query_fn(pool.clone(), meta).await;
        // Windows ハンドルリーク防止のため TempDir 破棄前に必ず全接続を閉じる
        pool.close().await;
        out
    });

    drop(temp_dir);
    result
}

/// ゼロコピー直接読み取り閾値を明示指定可能な内部読み取り専用 SQLite 実行入口。
///
/// - `total_bytes > direct_threshold_bytes`: ゼロコピー直接読み取り専用 WAL MVCC を優先し、
///   `-shm` 不在／破損等で開けない場合のみ `<= 512 MiB` なら `TempDir` 複製へ自動フォールバックする。
/// - `total_bytes <= direct_threshold_bytes`: 従来の `TempDir` ストリーミング複製経路を使用する。
pub(crate) fn with_sqlite_read_with_threshold<F, Fut, T>(
    source_path: &Path,
    direct_threshold_bytes: u64,
    query_fn: F,
) -> Result<T, ImportError>
where
    F: FnOnce(SqlitePool, SqliteSnapshotMeta) -> Fut + Send,
    Fut: Future<Output = Result<T, ImportError>> + Send,
    T: Send,
{
    let (canonical, validated_total_bytes) =
        validate_import_sqlite_source_path_with_limit(source_path, MAX_IMPORT_SQLITE_DIRECT_BYTES)
            .map_err(map_security_error)?;
    let display_hint = normalize_display_hint(&canonical);

    let fast_info = compute_fast_sqlite_fingerprint(&canonical, &display_hint)?;
    let effective_bytes = validated_total_bytes.max(fast_info.meta.total_bytes);

    if effective_bytes > direct_threshold_bytes {
        // -wal が非空なのに -shm が不在またはヘッダ破損（Torn-SHM）の場合、
        // 直接接続は元ディレクトリへ -shm 生成・復旧書き込みを試みる恐れがあるため、
        // 直接接続を行わず TempDir 複製フォールバック判定へ進む。
        if fast_info.has_non_empty_wal && (!fast_info.has_shm || !fast_info.has_valid_shm_header) {
            if effective_bytes <= MAX_IMPORT_SQLITE_SNAPSHOT_BYTES {
                return with_tempdir_snapshot(&canonical, &display_hint, query_fn);
            }
            return Err(ImportError::ParseFailed(format!(
                "large SQLite database has unrecovered WAL without valid -shm ({effective_bytes} bytes > snapshot fallback limit): {display_hint}"
            )));
        }

        let direct_path = canonical.clone();
        let direct_meta = fast_info.meta;
        let outcome = run_sqlite_future(async move {
            match open_direct_readonly_pool(&direct_path).await {
                Ok(pool) => {
                    let out = query_fn(pool.clone(), direct_meta).await;
                    // Windows ハンドルリーク防止のため成否に関わらず必ず全接続を閉じる
                    pool.close().await;
                    Ok(DirectReadOutcome::Completed(out))
                }
                Err(err) => Ok(DirectReadOutcome::ProbeFailed {
                    query_fn,
                    err_msg: err.to_string(),
                }),
            }
        })?;

        return match outcome {
            DirectReadOutcome::Completed(res) => res,
            DirectReadOutcome::ProbeFailed { query_fn, err_msg } => {
                if effective_bytes <= MAX_IMPORT_SQLITE_SNAPSHOT_BYTES {
                    with_tempdir_snapshot(&canonical, &display_hint, query_fn)
                } else {
                    Err(ImportError::ParseFailed(format!(
                        "failed to open large SQLite database in direct read-only mode ({effective_bytes} bytes > snapshot fallback limit): {err_msg}"
                    )))
                }
            }
        };
    }

    with_tempdir_snapshot(&canonical, &display_hint, query_fn)
}

/// 対象 SQLite ファイルをハイブリッド戦略（`> 64 MiB` はゼロコピー直接読み取り専用 WAL MVCC、
/// `<= 64 MiB` および失敗時の `<= 512 MiB` は `TempDir` ストリーミング複製）で安全に読み取る。
///
/// 全経路でクエリ完了後に必ず `pool.close().await` を完了させるため
/// Windows でもファイルハンドルリーク・一時ファイル残留が発生しない。
pub fn with_sqlite_snapshot<F, Fut, T>(source_path: &Path, query_fn: F) -> Result<T, ImportError>
where
    F: FnOnce(SqlitePool, SqliteSnapshotMeta) -> Fut + Send,
    Fut: Future<Output = Result<T, ImportError>> + Send,
    T: Send,
{
    with_sqlite_read_with_threshold(source_path, DIRECT_SQLITE_PREFER_THRESHOLD_BYTES, query_fn)
}

/// スナップショット DB 内の全テーブル名を動的に列挙する。
pub async fn list_tables(pool: &SqlitePool) -> Result<HashSet<String>, ImportError> {
    let rows = sqlx::query("SELECT name FROM sqlite_master WHERE type = 'table'")
        .fetch_all(pool)
        .await
        .map_err(|err| ImportError::ParseFailed(format!("failed to list SQLite tables: {err}")))?;

    let mut tables = HashSet::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get(0).map_err(|err| {
            ImportError::ParseFailed(format!(
                "failed to read table name from sqlite_master: {err}"
            ))
        })?;
        tables.insert(name);
    }
    Ok(tables)
}

fn is_safe_sqlite_identifier(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// 指定テーブルのカラム名集合を `PRAGMA table_info("<table>")` で動的に取得する。
///
/// テーブル識別子は英数字・`_` のみに厳格制限し、不正識別子は `ImportError::ParseFailed` で拒否する。
pub async fn table_columns(pool: &SqlitePool, table: &str) -> Result<HashSet<String>, ImportError> {
    if !is_safe_sqlite_identifier(table) {
        return Err(ImportError::ParseFailed(format!(
            "unsafe SQLite table identifier: {table}"
        )));
    }

    let sql = format!("PRAGMA table_info(\"{table}\")");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
        .map_err(|err| {
            ImportError::ParseFailed(format!(
                "failed to inspect columns of table '{table}': {err}"
            ))
        })?;

    let mut cols = HashSet::with_capacity(rows.len());
    for row in rows {
        let col_name: String = row.try_get("name").map_err(|err| {
            ImportError::ParseFailed(format!(
                "failed to read column name for table '{table}': {err}"
            ))
        })?;
        cols.insert(col_name);
    }
    Ok(cols)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn create_live_wal_db(db_path: &Path) -> SqlitePool {
        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(opts)
            .await
            .expect("open live wal db");

        sqlx::query("PRAGMA wal_autocheckpoint = 0;")
            .execute(&pool)
            .await
            .expect("disable autocheckpoint");
        sqlx::query("CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT NOT NULL);")
            .execute(&pool)
            .await
            .expect("create table");
        sqlx::query("INSERT INTO threads (id, title) VALUES ('t1', 'Uncheckpointed WAL Thread');")
            .execute(&pool)
            .await
            .expect("insert row into wal");
        pool
    }

    #[tokio::test]
    async fn 稼働中walモードdbをロックゼロ書き込みゼロでスナップショット読取できる() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("statev2.sqlite");

        // 元アプリが DB を開いたまま未チェックポイント書き込みを保持している状態を再現
        let live_pool = create_live_wal_db(&db_path).await;
        let wal_path = companion_path(&db_path, "-wal");
        assert!(wal_path.is_file(), "WAL file must exist");

        let before_db = fs::read(&db_path).expect("read db before");
        let before_wal = fs::read(&wal_path).expect("read wal before");

        // Tokio ランタイム内から同期 API を呼んでもパニックせず WAL 書き込みを含めて読めること
        let (title, tables, cols, sha) =
            with_sqlite_snapshot(&db_path, |snap_pool, meta| async move {
                let tables = list_tables(&snap_pool).await?;
                let cols = table_columns(&snap_pool, "threads").await?;
                let title: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 't1'")
                    .fetch_one(&snap_pool)
                    .await
                    .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
                Ok((title, tables, cols, meta.db_family_sha256))
            })
            .expect("snapshot query must succeed");

        assert_eq!(title, "Uncheckpointed WAL Thread");
        assert!(tables.contains("threads"));
        assert!(cols.contains("id"));
        assert!(cols.contains("title"));
        assert_eq!(sha.len(), 64);

        // 元ファイルへの書き込みゼロ検証
        assert_eq!(fs::read(&db_path).expect("read db after"), before_db);
        assert_eq!(fs::read(&wal_path).expect("read wal after"), before_wal);

        live_pool.close().await;
    }

    #[test]
    fn 同期テストから不在shmおよび破損shmのwal付きdbを安全復旧して読取でき非sqliteや不正識別子を拒否する()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let live_dir = dir.path().join("live");
        fs::create_dir_all(&live_dir).expect("create live dir");
        let live_db = live_dir.join("opencode.db");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test tokio runtime");

        // live_pool を開いたまま未チェックポイント WAL を保持する
        let live_pool = rt.block_on(create_live_wal_db(&live_db));
        let live_wal = companion_path(&live_db, "-wal");
        assert!(live_wal.is_file(), "live WAL file must exist");

        // ケース A: -shm 不在（未チェックポイント WAL のみ存在）
        let missing_dir = dir.path().join("missing-shm");
        fs::create_dir_all(&missing_dir).expect("create missing-shm dir");
        let missing_db = missing_dir.join("opencode.db");
        let missing_wal = companion_path(&missing_db, "-wal");
        let missing_shm = companion_path(&missing_db, "-shm");
        fs::copy(&live_db, &missing_db).expect("copy db for missing-shm");
        fs::copy(&live_wal, &missing_wal).expect("copy wal for missing-shm");

        assert!(missing_wal.is_file(), "copied WAL must exist (case A)");
        assert!(!missing_shm.exists(), "copied -shm must not exist (case A)");

        let before_missing_db = fs::read(&missing_db).expect("read case A db before");
        let before_missing_wal = fs::read(&missing_wal).expect("read case A wal before");

        let title_a: String = with_sqlite_snapshot(&missing_db, |snap_pool, _meta| async move {
            let bad_ident = table_columns(&snap_pool, "threads; DROP TABLE threads").await;
            assert!(matches!(bad_ident, Err(ImportError::ParseFailed(_))));

            let title: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 't1'")
                .fetch_one(&snap_pool)
                .await
                .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
            Ok(title)
        })
        .expect("snapshot with missing -shm must recover and read WAL row");

        assert_eq!(title_a, "Uncheckpointed WAL Thread");
        assert!(
            !missing_shm.exists(),
            "元ディレクトリに -shm を新規生成してはならない (case A)"
        );
        assert_eq!(
            fs::read(&missing_db).expect("read case A db after"),
            before_missing_db
        );
        assert_eq!(
            fs::read(&missing_wal).expect("read case A wal after"),
            before_missing_wal
        );

        // ケース B: 破損バイトを書き込んだ Torn -shm
        let torn_dir = dir.path().join("torn-shm");
        fs::create_dir_all(&torn_dir).expect("create torn-shm dir");
        let torn_db = torn_dir.join("opencode.db");
        let torn_wal = companion_path(&torn_db, "-wal");
        let torn_shm = companion_path(&torn_db, "-shm");
        fs::copy(&live_db, &torn_db).expect("copy db for torn-shm");
        fs::copy(&live_wal, &torn_wal).expect("copy wal for torn-shm");
        let torn_bytes: Vec<u8> = [0xDE_u8, 0xAD, 0xBE, 0xEF].repeat(1024);
        fs::write(&torn_shm, &torn_bytes).expect("write torn -shm");

        assert!(torn_wal.is_file(), "copied WAL must exist (case B)");
        assert!(torn_shm.is_file(), "copied torn -shm must exist (case B)");

        let before_torn_db = fs::read(&torn_db).expect("read case B db before");
        let before_torn_wal = fs::read(&torn_wal).expect("read case B wal before");
        let before_torn_shm = fs::read(&torn_shm).expect("read case B shm before");

        let title_b: String = with_sqlite_snapshot(&torn_db, |snap_pool, _meta| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 't1'")
                .fetch_one(&snap_pool)
                .await
                .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
            Ok(title)
        })
        .expect("snapshot with torn -shm must recover and read WAL row");

        assert_eq!(title_b, "Uncheckpointed WAL Thread");
        assert_eq!(
            fs::read(&torn_db).expect("read case B db after"),
            before_torn_db
        );
        assert_eq!(
            fs::read(&torn_wal).expect("read case B wal after"),
            before_torn_wal
        );
        assert_eq!(
            fs::read(&torn_shm).expect("read case B shm after"),
            before_torn_shm
        );

        // テスト終了時に live_pool を確実に閉じる
        rt.block_on(live_pool.close());

        // 非 SQLite ファイルは UnsupportedFormat
        let fake_db = dir.path().join("not_a_db.sqlite");
        fs::write(&fake_db, b"this is not sqlite data").expect("write fake db");
        let err = with_sqlite_snapshot(&fake_db, |_pool, _meta| async { Ok(()) })
            .expect_err("non-sqlite magic must be rejected");
        assert!(matches!(err, ImportError::UnsupportedFormat(_)));

        // 空ファイルも UnsupportedFormat
        let empty_db = dir.path().join("empty.vscdb");
        fs::write(&empty_db, b"").expect("write empty db");
        let err_empty = with_sqlite_snapshot(&empty_db, |_pool, _meta| async { Ok(()) })
            .expect_err("empty file must be rejected");
        assert!(matches!(err_empty, ImportError::UnsupportedFormat(_)));
    }

    #[tokio::test]
    async fn 大容量512mib超およびthreshold0のゼロコピー直接wal読取とtorn_shmフォールバックが動作する()
     {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. 512 MiB 超の有効な SQLite DB をゼロコピー直接読取で高速処理でき、Windows でも即座に削除・リネーム可能
        let large_db = dir.path().join("large_statev2.sqlite");
        {
            let opts = SqliteConnectOptions::new()
                .filename(&large_db)
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .expect("create large db");
            sqlx::query("CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT NOT NULL);")
                .execute(&pool)
                .await
                .expect("create table");
            sqlx::query("INSERT INTO threads (id, title) VALUES ('big-1', 'Zero-Copy 512MiB+');")
                .execute(&pool)
                .await
                .expect("insert row");
            pool.close().await;
        }
        // 512 MiB + 4 KiB へ拡張（SQLite ヘッダの page count 外の末尾ゼロ領域は読み取り専用接続で無害）
        let target_len = MAX_IMPORT_SQLITE_SNAPSHOT_BYTES + 4096;
        {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(&large_db)
                .expect("open large db for set_len");
            f.set_len(target_len).expect("extend large db > 512 MiB");
        }
        let before_meta_len = fs::metadata(&large_db).expect("stat large db").len();
        assert_eq!(before_meta_len, target_len);

        let started = std::time::Instant::now();
        let (title, meta) = with_sqlite_snapshot(&large_db, |pool, meta| async move {
            let title: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 'big-1'")
                .fetch_one(&pool)
                .await
                .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
            Ok((title, meta))
        })
        .expect("512 MiB+ DB must succeed via zero-copy direct read");
        let elapsed = started.elapsed();

        assert_eq!(title, "Zero-Copy 512MiB+");
        assert_eq!(meta.db_family_sha256.len(), 64);
        assert_eq!(meta.total_bytes, target_len);
        assert!(
            elapsed < Duration::from_secs(2),
            "zero-copy direct read took too long: {elapsed:?}"
        );
        assert_eq!(
            fs::metadata(&large_db).expect("stat after").len(),
            before_meta_len
        );
        // ハンドルリークゼロ検証: 即座にリネーム・削除できること
        let renamed = dir.path().join("large_renamed.sqlite");
        fs::rename(&large_db, &renamed).expect("rename after direct read must succeed");
        fs::remove_file(&renamed).expect("remove after direct read must succeed");

        // 2. threshold = 0 で稼働中 WAL DB をゼロコピー直接読取し、追記で高速指紋が変化する
        let wal_db = dir.path().join("direct_wal.sqlite");
        let live_pool = create_live_wal_db(&wal_db).await;
        let wal_path = companion_path(&wal_db, "-wal");
        let before_db_bytes = fs::read(&wal_db).expect("read wal_db before");
        let before_wal_bytes = fs::read(&wal_path).expect("read wal before");

        let (t1, sha1) = with_sqlite_read_with_threshold(&wal_db, 0, |pool, meta| async move {
            let t: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 't1'")
                .fetch_one(&pool)
                .await
                .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
            Ok((t, meta.db_family_sha256))
        })
        .expect("direct WAL read with threshold=0 must succeed");
        assert_eq!(t1, "Uncheckpointed WAL Thread");
        assert_eq!(sha1.len(), 64);
        assert_eq!(
            fs::read(&wal_db).expect("read wal_db after"),
            before_db_bytes
        );
        assert_eq!(
            fs::read(&wal_path).expect("read wal after"),
            before_wal_bytes
        );

        sqlx::query("INSERT INTO threads (id, title) VALUES ('t2', 'Second WAL Row');")
            .execute(&live_pool)
            .await
            .expect("insert second wal row");
        let (t2, sha2) = with_sqlite_read_with_threshold(&wal_db, 0, |pool, meta| async move {
            let t: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 't2'")
                .fetch_one(&pool)
                .await
                .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
            Ok((t, meta.db_family_sha256))
        })
        .expect("second direct WAL read must see new row");
        assert_eq!(t2, "Second WAL Row");
        assert_ne!(sha1, sha2, "fast fingerprint must change after WAL append");

        // 3. threshold = 0 かつ Torn -shm（<= 512 MiB）時は TempDir フォールバックで自動復旧できる
        let torn_dir = dir.path().join("direct-torn");
        fs::create_dir_all(&torn_dir).expect("create direct-torn dir");
        let torn_db = torn_dir.join("statev2.sqlite");
        let torn_wal = companion_path(&torn_db, "-wal");
        let torn_shm = companion_path(&torn_db, "-shm");
        fs::copy(&wal_db, &torn_db).expect("copy db");
        fs::copy(&wal_path, &torn_wal).expect("copy wal");
        fs::write(&torn_shm, [0xDE_u8, 0xAD, 0xBE, 0xEF].repeat(1024)).expect("write torn shm");
        let before_torn_shm = fs::read(&torn_shm).expect("read torn shm");

        let recovered: String =
            with_sqlite_read_with_threshold(&torn_db, 0, |pool, _meta| async move {
                let t: String = sqlx::query_scalar("SELECT title FROM threads WHERE id = 't2'")
                    .fetch_one(&pool)
                    .await
                    .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
                Ok(t)
            })
            .expect("direct read must fall back to TempDir recovery on torn -shm");
        assert_eq!(recovered, "Second WAL Row");
        assert_eq!(
            fs::read(&torn_shm).expect("read torn shm after"),
            before_torn_shm
        );

        live_pool.close().await;
    }

    #[tokio::test]
    async fn 大容量512mib超で非空walかつ不在または破損shmの場合は元ディレクトリ無変更でparse_failedを返す()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let live_dir = dir.path().join("live");
        fs::create_dir_all(&live_dir).expect("create live dir");
        let live_db = live_dir.join("statev2.sqlite");
        let live_pool = create_live_wal_db(&live_db).await;
        let live_wal = companion_path(&live_db, "-wal");
        assert!(live_wal.is_file(), "live WAL must exist");

        let target_len = MAX_IMPORT_SQLITE_SNAPSHOT_BYTES + 4096;

        // ケース A: > 512 MiB + 非空 -wal + -shm 不在 -> 元ディレクトリへ -shm を作らず ParseFailed
        let missing_dir = dir.path().join("large-missing-shm");
        fs::create_dir_all(&missing_dir).expect("create missing dir");
        let missing_db = missing_dir.join("statev2.sqlite");
        let missing_wal = companion_path(&missing_db, "-wal");
        let missing_shm = companion_path(&missing_db, "-shm");
        fs::copy(&live_db, &missing_db).expect("copy db for missing-shm");
        fs::copy(&live_wal, &missing_wal).expect("copy wal for missing-shm");
        {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(&missing_db)
                .expect("open missing_db for set_len");
            f.set_len(target_len).expect("extend missing_db > 512 MiB");
        }
        assert!(!missing_shm.exists(), "missing -shm must not exist before");

        let err_missing = with_sqlite_snapshot(&missing_db, |_pool, _meta| async { Ok(()) })
            .expect_err("> 512 MiB DB with non-empty WAL and missing -shm must fail");
        assert!(
            matches!(err_missing, ImportError::ParseFailed(_)),
            "expected ParseFailed, got: {err_missing:?}"
        );
        assert!(
            !missing_shm.exists(),
            "元ディレクトリへ -shm を新規生成してはならない"
        );

        // ケース B: > 512 MiB + 非空 -wal + isInit=0（未初期化/破損）な -shm -> 無変更で ParseFailed
        let torn_dir = dir.path().join("large-torn-shm");
        fs::create_dir_all(&torn_dir).expect("create torn dir");
        let torn_db = torn_dir.join("statev2.sqlite");
        let torn_wal = companion_path(&torn_db, "-wal");
        let torn_shm = companion_path(&torn_db, "-shm");
        fs::copy(&live_db, &torn_db).expect("copy db for torn-shm");
        fs::copy(&live_wal, &torn_wal).expect("copy wal for torn-shm");
        {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(&torn_db)
                .expect("open torn_db for set_len");
            f.set_len(target_len).expect("extend torn_db > 512 MiB");
        }
        let mut uninit_hdr = vec![0u8; SQLITE_WAL_INDEX_HDR_BYTES * 2];
        let ver_bytes = SQLITE_WAL_INDEX_VERSION.to_le_bytes();
        uninit_hdr[0..4].copy_from_slice(&ver_bytes);
        uninit_hdr[SQLITE_WAL_INDEX_HDR_BYTES..SQLITE_WAL_INDEX_HDR_BYTES + 4]
            .copy_from_slice(&ver_bytes);
        // head[12] (isInit) == 0 のまま -> is_valid_wal_shm_header が false になること
        assert!(!is_valid_wal_shm_header(&uninit_hdr));
        fs::write(&torn_shm, &uninit_hdr).expect("write uninit -shm");
        let before_torn_shm = fs::read(&torn_shm).expect("read torn -shm before");

        let err_torn = with_sqlite_snapshot(&torn_db, |_pool, _meta| async { Ok(()) })
            .expect_err("> 512 MiB DB with non-empty WAL and uninit -shm must fail");
        assert!(
            matches!(err_torn, ImportError::ParseFailed(_)),
            "expected ParseFailed, got: {err_torn:?}"
        );
        assert_eq!(
            fs::read(&torn_shm).expect("read torn -shm after"),
            before_torn_shm
        );

        live_pool.close().await;
    }
}

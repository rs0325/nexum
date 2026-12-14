//! ロックフリー読み取り専用 SQLite スナップショット共通基盤。
//!
//! 稼働中アプリ（T3 Code / OpenCode / Cursor 等）の内部 SQLite DB に対して
//! 本体ファイルへ一切接続・書き込みを行わず、`TempDir` へストリーミング複製したうえで
//! `read_only(true)` + `PRAGMA query_only = ON` で安全に読み取る。

use std::collections::HashSet;
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use nexum_core::importer::ImportError;
use nexum_core::security::{MAX_IMPORT_SQLITE_SNAPSHOT_BYTES, validate_import_sqlite_source_path};
use sha2::{Digest, Sha256};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

use crate::common::{map_security_error, normalize_display_hint};

const SQLITE_MAGIC_HEADER: &[u8; 16] = b"SQLite format 3\0";
const COPY_BUFFER_BYTES: usize = 64 * 1024;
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

fn file_modified_ms(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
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

/// 対象 SQLite ファイルを一時 `TempDir` へロックフリー複製し、読み取り専用プールでクエリを実行する。
///
/// クエリ完了後、`TempDir` の破棄前に必ず `pool.close().await` を完了させるため
/// Windows でもファイルハンドルリーク・一時ファイル残留が発生しない。
pub fn with_sqlite_snapshot<F, Fut, T>(source_path: &Path, query_fn: F) -> Result<T, ImportError>
where
    F: FnOnce(SqlitePool, SqliteSnapshotMeta) -> Fut + Send,
    Fut: Future<Output = Result<T, ImportError>> + Send,
    T: Send,
{
    let canonical = validate_import_sqlite_source_path(source_path).map_err(map_security_error)?;
    let display_hint = normalize_display_hint(&canonical);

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
        &canonical,
        &snap_db_path,
        &display_hint,
        &mut total_copied,
        Some(&mut hasher),
        true,
    )
    .map_err(|err| err.into_import_error(&display_hint))?;

    let mut modified_at_ms = file_modified_ms(&canonical);
    let mut has_wal = false;

    let src_wal = companion_path(&canonical, "-wal");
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
                    &display_hint,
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

    let src_shm = companion_path(&canonical, "-shm");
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
                        &display_hint,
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
        canonical_source_path: canonical,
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
}

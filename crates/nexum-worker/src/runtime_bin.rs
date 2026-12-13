//! `<data_dir>/runtime/<semver>-<sha256_12>/` 遅延シャドウランタイム管理と自動 GC。
//!
//! 稼働中ワーカーがインストール先バイナリを掴まないようにすることで、
//! Windows NSIS 上書きロックや macOS 署名キャッシュ不整合を回避する。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use nexum_core::brand::{BrandConfig, manifest_version};
use nexum_core::id::{new_id, unix_time_ms};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use crate::WorkerError;
use crate::metadata::{
    atomic_write_json, ensure_private_dir, is_pid_alive, read_json_file, scan_worker_dirs,
};
use crate::protocol::RuntimeManifest;

/// `runtime.json` ファイル名。
pub const RUNTIME_MANIFEST_FILE: &str = "runtime.json";

/// 旧ランタイムディレクトリを GC 対象とするまでの最小保護時間（60 秒）。
pub const DEFAULT_GC_MIN_AGE: Duration = Duration::from_secs(60);

/// ステージング済みのシャドウランタイム情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRuntimeBinary {
    /// `<semver>-<sha256_12>` 形式のランタイム識別キー。
    pub runtime_key: String,
    /// `<data_dir>/runtime/<runtime_key>` ディレクトリパス。
    pub runtime_dir: PathBuf,
    /// 複製済み実行ファイルパス。
    pub binary_path: PathBuf,
    /// 実行ファイル全体の SHA-256（64 文字小文字 hex）。
    pub sha256: String,
    /// ステージング時刻（UNIX ミリ秒）。
    pub staged_at_ms: u64,
    /// 既存一致によりコピーをスキップしたか（観測・テスト用）。
    pub reused_existing: bool,
}

/// シャドウランタイム GC の実行結果サマリ。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeGcReport {
    /// 削除した旧 `runtime_key` 一覧。
    pub removed_keys: Vec<String>,
    /// 保護対象・経過時間未満・OS ロック等によりスキップした `runtime_key` 一覧。
    pub skipped_keys: Vec<String>,
}

/// シャドウランタイムの遅延ステージングおよび安全な自動 GC を司るマネージャ。
#[derive(Debug)]
pub struct ShadowRuntimeManager {
    data_dir: PathBuf,
    source_binary: PathBuf,
    daemon_binary_name: String,
    semver: String,
    staged: OnceCell<StagedRuntimeBinary>,
}

impl ShadowRuntimeManager {
    /// `BrandConfig` と `VERSION` に基づいてマネージャを構築する。
    pub fn new(data_dir: PathBuf, source_binary: PathBuf) -> Self {
        let brand = BrandConfig::load();
        Self::with_custom_identity(
            data_dir,
            source_binary,
            brand.daemon_binary_name(),
            manifest_version(),
        )
    }

    /// 明示的なバイナリ名・版数でマネージャを構築する（単体テスト・フォーク検証向け）。
    pub fn with_custom_identity(
        data_dir: PathBuf,
        source_binary: PathBuf,
        daemon_binary_name: impl Into<String>,
        semver: impl Into<String>,
    ) -> Self {
        Self {
            data_dir,
            source_binary,
            daemon_binary_name: daemon_binary_name.into(),
            semver: semver.into(),
            staged: OnceCell::new(),
        }
    }

    /// `<data_dir>/runtime` ルートパスを返す。
    pub fn runtime_root_dir(&self) -> PathBuf {
        self.data_dir.join("runtime")
    }

    /// 既にステージング済みであればキャッシュ済みの `runtime_key` を返す（未実行時は `None`）。
    pub fn cached_runtime_key(&self) -> Option<&str> {
        self.staged.get().map(|s| s.runtime_key.as_str())
    }

    /// 遅延（`OnceCell`）でシャドウバイナリをステージングし、キャッシュ参照を返す。
    ///
    /// 既存バイナリのサイズと SHA-256 が `source_binary` と一致する場合はコピーをスキップする。
    pub async fn ensure_staged(&self) -> Result<&StagedRuntimeBinary, WorkerError> {
        self.staged
            .get_or_try_init(|| async {
                let data_dir = self.data_dir.clone();
                let source_binary = self.source_binary.clone();
                let daemon_binary_name = self.daemon_binary_name.clone();
                let semver = self.semver.clone();
                tokio::task::spawn_blocking(move || {
                    stage_runtime_binary_blocking(
                        &data_dir,
                        &source_binary,
                        &daemon_binary_name,
                        &semver,
                    )
                })
                .await
                .map_err(|err| WorkerError::Protocol(format!("staging task join failed: {err}")))?
            })
            .await
    }

    /// 既定の 60 秒保護ルールで未使用の旧シャドウランタイムを自動 GC する。
    pub fn gc_unused_runtimes(
        &self,
        attached_runtime_keys: &HashSet<String>,
    ) -> Result<RuntimeGcReport, WorkerError> {
        self.gc_unused_runtimes_with_min_age(
            attached_runtime_keys,
            DEFAULT_GC_MIN_AGE,
            unix_time_ms(),
        )
    }

    /// 最小経過時間と現在時刻を注入可能な GC 実装（決定論的単体テスト向け）。
    pub fn gc_unused_runtimes_with_min_age(
        &self,
        attached_runtime_keys: &HashSet<String>,
        min_age: Duration,
        now_ms: u64,
    ) -> Result<RuntimeGcReport, WorkerError> {
        let mut protected: HashSet<String> = attached_runtime_keys.clone();

        if let Some(current_key) = self.cached_runtime_key() {
            protected.insert(current_key.to_owned());
        } else if self.source_binary.is_file()
            && let Ok((_, sha256)) = compute_file_size_and_sha256(&self.source_binary)
        {
            protected.insert(format!("{}-{}", self.semver, &sha256[..12]));
        }

        if let Ok(workers) = scan_worker_dirs(&self.data_dir) {
            for worker in workers {
                if let Some(meta) = worker.metadata
                    && !meta.runtime_key.is_empty()
                    && is_pid_alive(meta.pid)
                {
                    protected.insert(meta.runtime_key);
                }
            }
        }

        let runtime_root = self.runtime_root_dir();
        if !runtime_root.exists() {
            return Ok(RuntimeGcReport::default());
        }

        let min_age_ms = u64::try_from(min_age.as_millis()).unwrap_or(u64::MAX);
        let mut report = RuntimeGcReport::default();

        for entry in fs::read_dir(&runtime_root)? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let entry_path = entry.path();
            if !entry_path.is_dir() {
                continue;
            }
            let Some(dir_name) = entry_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
            else {
                continue;
            };

            if protected.contains(&dir_name) {
                report.skipped_keys.push(dir_name);
                continue;
            }

            let staged_at_ms = read_runtime_staged_at_ms(&entry_path);
            if now_ms.saturating_sub(staged_at_ms) < min_age_ms {
                report.skipped_keys.push(dir_name);
                continue;
            }

            match fs::remove_dir_all(&entry_path) {
                Ok(()) => report.removed_keys.push(dir_name),
                Err(err) if is_benign_gc_lock_error(&err) => {
                    report.skipped_keys.push(dir_name);
                }
                Err(err) => {
                    tracing::debug!(
                        runtime_key = %dir_name,
                        error = %err,
                        "failed to remove stale shadow runtime directory; skipping"
                    );
                    report.skipped_keys.push(dir_name);
                }
            }
        }

        Ok(report)
    }
}

fn stage_runtime_binary_blocking(
    data_dir: &Path,
    source_binary: &Path,
    daemon_binary_name: &str,
    semver: &str,
) -> Result<StagedRuntimeBinary, WorkerError> {
    let (source_size, sha256) = compute_file_size_and_sha256(source_binary)?;
    let sha_prefix = &sha256[..12];
    let runtime_key = format!("{semver}-{sha_prefix}");
    let runtime_dir = data_dir.join("runtime").join(&runtime_key);
    let binary_path = runtime_dir.join(daemon_binary_name);
    let manifest_path = runtime_dir.join(RUNTIME_MANIFEST_FILE);

    if binary_path.is_file()
        && let Ok((existing_size, existing_sha)) = compute_file_size_and_sha256(&binary_path)
        && existing_size == source_size
        && existing_sha == sha256
    {
        let staged_at_ms = match read_json_file::<RuntimeManifest>(&manifest_path) {
            Ok(manifest) if manifest.staged_at_ms > 0 => manifest.staged_at_ms,
            _ => {
                let now = unix_time_ms();
                let manifest = RuntimeManifest {
                    version: semver.to_owned(),
                    sha256: sha256.clone(),
                    staged_at_ms: now,
                };
                let _ = atomic_write_json(&manifest_path, &manifest);
                now
            }
        };
        return Ok(StagedRuntimeBinary {
            runtime_key,
            runtime_dir,
            binary_path,
            sha256,
            staged_at_ms,
            reused_existing: true,
        });
    }

    ensure_private_dir(&runtime_dir)?;

    let tmp_name = format!(
        ".{daemon_binary_name}.tmp.{}.{}",
        std::process::id(),
        new_id("s")
    );
    let tmp_path = runtime_dir.join(tmp_name);

    let copy_result = (|| -> Result<(), WorkerError> {
        let mut reader = BufReader::new(File::open(source_binary)?);
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        writer.sync_all()?;
        drop(writer);
        set_executable_permissions(&tmp_path)?;
        Ok(())
    })();

    if let Err(err) = copy_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = rename_staged_binary(&tmp_path, &binary_path) {
        let _ = fs::remove_file(&tmp_path);
        // 競合する他プロセスが同一ハッシュバイナリを既に配置済みの場合は正常扱いする。
        if binary_path.is_file()
            && let Ok((existing_size, existing_sha)) = compute_file_size_and_sha256(&binary_path)
            && existing_size == source_size
            && existing_sha == sha256
        {
            let staged_at_ms = read_runtime_staged_at_ms(&runtime_dir);
            return Ok(StagedRuntimeBinary {
                runtime_key,
                runtime_dir,
                binary_path,
                sha256,
                staged_at_ms,
                reused_existing: true,
            });
        }
        return Err(err.into());
    }

    let staged_at_ms = unix_time_ms();
    let manifest = RuntimeManifest {
        version: semver.to_owned(),
        sha256: sha256.clone(),
        staged_at_ms,
    };
    atomic_write_json(&manifest_path, &manifest)?;

    Ok(StagedRuntimeBinary {
        runtime_key,
        runtime_dir,
        binary_path,
        sha256,
        staged_at_ms,
        reused_existing: false,
    })
}

/// ストリーム読み取りでファイルサイズと SHA-256（小文字 hex）を算出する。
pub fn compute_file_size_and_sha256(path: &Path) -> Result<(u64, String), WorkerError> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hex::encode(hasher.finalize());
    Ok((size, digest))
}

fn read_runtime_staged_at_ms(runtime_dir: &Path) -> u64 {
    let manifest_path = runtime_dir.join(RUNTIME_MANIFEST_FILE);
    if let Ok(manifest) = read_json_file::<RuntimeManifest>(&manifest_path)
        && manifest.staged_at_ms > 0
    {
        return manifest.staged_at_ms;
    }
    fs::metadata(runtime_dir)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn set_executable_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn rename_staged_binary(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if dst.exists() {
            let _ = fs::remove_file(dst);
        }
    }
    fs::rename(src, dst)
}

fn is_benign_gc_lock_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5) / ERROR_SHARING_VIOLATION (32)
        if matches!(err.raw_os_error(), Some(5) | Some(32)) {
            return true;
        }
    }
    false
}

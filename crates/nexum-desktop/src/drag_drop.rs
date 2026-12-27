#![forbid(unsafe_code)]
//! ネイティブ `WebviewEvent::DragDrop` ブリッジおよび一時ドロップ許可証付きファイル読取。
//!
//! OS ネイティブ D&D で実際にドロップされた正規化パスのみをメモリ内に TTL 60 秒・件数上限付きで保持し、
//! WebView JS からの任意ホストファイル読み取りを構造的に防止する。

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexum_core::security::{path_is_within, strip_windows_verbatim_prefix};
use serde::{Deserialize, Serialize};
use tauri::{State, Webview};

use crate::external_open::{validate_raw_path, validate_resolved_path};
use crate::state::AppRuntimeState;
use crate::window::ensure_authorized_main_webview;

/// ドロップ許可証の有効期限（60 秒）。
pub const DROPPED_PATH_TTL: Duration = Duration::from_secs(60);

/// メモリ内に保持するドロップ許可パスの最大件数。
pub const MAX_RECENT_DROPPED_PATHS: usize = 32;

/// `desktop_read_dropped_file` が読み取りを許可する最大ファイルサイズ（10 MiB）。
pub const MAX_DROPPED_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// `desktop_read_dropped_file` の同時並列読み取り上限（メモリスパイク防止）。
pub const MAX_CONCURRENT_DROPPED_FILE_READS: usize = 4;

/// デスクトップネイティブ D&D で受け取った単一ドロップ項目メタデータ（`env.d.ts` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopDroppedEntry {
    pub path: String,
    pub name: String,
    pub is_directory: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_length: Option<u64>,
}

/// デスクトップネイティブ D&D イベントフェーズ（`env.d.ts` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopFileDropPhase {
    Enter,
    Over,
    Drop,
    Leave,
}

/// デスクトップシェルから WebView へ配信される座標付きファイルドロップ通知（`env.d.ts` と一致）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopFileDropPayload {
    pub phase: DesktopFileDropPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<DesktopDroppedEntry>>,
}

/// ドロップ許可証付きで読み取ったワークスペース外ファイル内容（`env.d.ts` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopDroppedFileContent {
    pub file_name: String,
    pub mime_type: String,
    pub byte_length: u64,
    pub data_base64: String,
}

/// OS から実際にドロップされた正規化ファイルパスを一時保持するマネージド状態。
#[derive(Debug, Clone)]
pub struct RecentDroppedPaths {
    inner: Arc<Mutex<HashMap<PathBuf, Instant>>>,
    read_semaphore: Arc<tokio::sync::Semaphore>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for RecentDroppedPaths {
    fn default() -> Self {
        Self::new()
    }
}

impl RecentDroppedPaths {
    /// 既定設定（TTL 60 秒・最大 32 件）で初期化する。
    pub fn new() -> Self {
        Self::with_ttl_and_capacity(DROPPED_PATH_TTL, MAX_RECENT_DROPPED_PATHS)
    }

    /// 任意の TTL と最大件数上限で初期化する（単体テスト用）。
    pub fn with_ttl_and_capacity(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            read_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_DROPPED_FILE_READS,
            )),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    /// 同時読み取り並列数上限のセマフォ許可証を取得する。
    pub async fn acquire_read_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        Arc::clone(&self.read_semaphore)
            .acquire_owned()
            .await
            .map_err(|_| "dropped file reader semaphore closed".to_owned())
    }

    /// `Drop` イベントで受け取ったパス群を検証・登録し、WebView へ渡すメタデータ一覧を返す。
    ///
    /// 管理 worktree 以外のデータ領域と UNC / デバイス名前空間 / 制御文字パスは除外する。
    /// 大量ファイル一括ドロップによる UI スレッド DoS と先頭追い出し不整合を防ぐため、
    /// 処理件数は `self.max_entries` で打ち切る。
    pub fn record_dropped_paths(
        &self,
        paths: &[PathBuf],
        data_dir: &Path,
    ) -> Vec<DesktopDroppedEntry> {
        self.record_dropped_paths_at(paths, data_dir, Instant::now())
    }

    /// 基準時刻 `now` を明示してドロップパスを検証・登録する（決定論的テスト用）。
    pub fn record_dropped_paths_at(
        &self,
        paths: &[PathBuf],
        data_dir: &Path,
        now: Instant,
    ) -> Vec<DesktopDroppedEntry> {
        let mut entries = Vec::new();
        let mut guard = self
            .inner
            .lock()
            .expect("recent_dropped_paths mutex poisoned");
        prune_expired_locked(&mut guard, self.ttl, now);

        for raw_path in paths.iter().take(self.max_entries) {
            // fs::canonicalize 発行前に UNC / デバイス名前空間 / 制御文字等を拒否し、
            // SMB ネットワーク I/O を UI スレッド上で発生させない。
            let Some(raw_str) = raw_path.to_str() else {
                continue;
            };
            if validate_raw_path(raw_str).is_err() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(raw_path) else {
                continue;
            };
            let Ok(cleaned) = validate_resolved_path(&canonical) else {
                continue;
            };
            if is_protected_drop_path(&cleaned, data_dir) {
                continue;
            }
            let Ok(meta) = fs::metadata(&cleaned) else {
                continue;
            };
            if !meta.is_file() && !meta.is_dir() {
                continue;
            }

            let Some(entry) = build_dropped_entry(&cleaned, &meta) else {
                continue;
            };

            // 読み取り許可証は通常ファイルのみへ付与する（ディレクトリは WS 内 HostPath のみ利用）。
            if meta.is_file() {
                if !guard.contains_key(&cleaned) && guard.len() >= self.max_entries {
                    evict_oldest_locked(&mut guard);
                }
                guard.insert(cleaned, now);
            }

            entries.push(entry);
        }

        entries
    }

    /// 正規化済みパスが有効期限内のドロップ許可証を持つか判定する。
    pub fn is_allowed(&self, canonical_path: &Path) -> bool {
        self.is_allowed_at(canonical_path, Instant::now())
    }

    /// 基準時刻 `now` において、正規化済みパスが有効期限内のドロップ許可証を持つか判定する。
    pub fn is_allowed_at(&self, canonical_path: &Path, now: Instant) -> bool {
        let normalized = strip_windows_verbatim_prefix(canonical_path.to_path_buf());
        let mut guard = self
            .inner
            .lock()
            .expect("recent_dropped_paths mutex poisoned");
        prune_expired_locked(&mut guard, self.ttl, now);
        guard.contains_key(&normalized)
    }

    /// 現在有効な登録件数を返す。
    pub fn len_at(&self, now: Instant) -> usize {
        let mut guard = self
            .inner
            .lock()
            .expect("recent_dropped_paths mutex poisoned");
        prune_expired_locked(&mut guard, self.ttl, now);
        guard.len()
    }
}

fn prune_expired_locked(map: &mut HashMap<PathBuf, Instant>, ttl: Duration, now: Instant) {
    map.retain(|_, &mut recorded_at| now.saturating_duration_since(recorded_at) <= ttl);
}

fn evict_oldest_locked(map: &mut HashMap<PathBuf, Instant>) {
    if let Some(oldest_key) = map
        .iter()
        .min_by_key(|&(_, &recorded_at)| recorded_at)
        .map(|(k, _)| k.clone())
    {
        map.remove(&oldest_key);
    }
}

fn build_dropped_entry(canonical: &Path, meta: &fs::Metadata) -> Option<DesktopDroppedEntry> {
    let cleaned = strip_windows_verbatim_prefix(canonical.to_path_buf());
    let path_str = cleaned.to_str()?.to_owned();
    let name = cleaned
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&path_str)
        .to_owned();
    let is_directory = meta.is_dir();
    let byte_length = if meta.is_file() {
        Some(meta.len())
    } else {
        None
    };

    Some(DesktopDroppedEntry {
        path: path_str,
        name,
        is_directory,
        byte_length,
    })
}

/// `Enter` イベント用の軽量メタデータ一覧を生成する（許可証レジストリへは未登録のままにする）。
///
/// `Drop` / `read_dropped_file_at` と完全に同一のパス受理条件を適用し、
/// 処理件数は `MAX_RECENT_DROPPED_PATHS` で打ち切る。
pub fn inspect_drag_enter_entries(paths: &[PathBuf], data_dir: &Path) -> Vec<DesktopDroppedEntry> {
    let mut entries = Vec::new();
    for raw_path in paths.iter().take(MAX_RECENT_DROPPED_PATHS) {
        let Some(raw_str) = raw_path.to_str() else {
            continue;
        };
        if validate_raw_path(raw_str).is_err() {
            continue;
        }
        let Ok(canonical) = fs::canonicalize(raw_path) else {
            continue;
        };
        let Ok(cleaned) = validate_resolved_path(&canonical) else {
            continue;
        };
        if is_protected_drop_path(&cleaned, data_dir) {
            continue;
        }
        let Ok(meta) = fs::metadata(&cleaned) else {
            continue;
        };
        if !meta.is_file() && !meta.is_dir() {
            continue;
        }
        if let Some(entry) = build_dropped_entry(&cleaned, &meta) {
            entries.push(entry);
        }
    }
    entries
}

/// OS の物理ピクセル座標を `window.scale_factor()` で論理 CSS ピクセル座標へ変換する。
///
/// `x` / `y` が非有限（`NaN` / `±Inf`）の場合は `0.0` へフォールバックする。
pub fn physical_to_logical(x: f64, y: f64, scale_factor: f64) -> (f64, f64) {
    let safe_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let lx = if x.is_finite() { x / safe_scale } else { 0.0 };
    let ly = if y.is_finite() { y / safe_scale } else { 0.0 };
    (
        if lx.is_finite() { lx } else { 0.0 },
        if ly.is_finite() { ly } else { 0.0 },
    )
}

/// 拡張子から安全な MIME タイプを推定する。
pub fn guess_mime_type(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return "application/octet-stream";
    };
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" | "env" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "tsx" | "jsx" => "text/plain",
        "rs" | "py" | "go" | "java" | "c" | "h" | "cpp" | "hpp" | "sh" | "ps1" => "text/plain",
        "toml" | "yaml" | "yml" | "ini" | "cfg" => "text/plain",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// 標準 RFC 4648 Base64 エンコーダ（外部クレート追加なしで純 MIT 実装）。
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);

    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }

    out
}

fn is_protected_drop_path(path: &Path, data_dir: &Path) -> bool {
    let Ok(root) = fs::canonicalize(data_dir) else {
        return true;
    };
    // worktrees 自体が機密領域へのリンクでも例外を広げない。
    path_is_within(path, &root) && !path_is_within(path, &root.join("worktrees"))
}

/// ドロップ許可証・データ領域の制限・通常ファイル・10 MiB 上限を満たす場合のみ Base64 内容を返す。
pub fn read_dropped_file_at(
    raw_path: &str,
    data_dir: &Path,
    registry: &RecentDroppedPaths,
    now: Instant,
) -> Result<DesktopDroppedFileContent, String> {
    let raw_path = validate_raw_path(raw_path)?;
    let canonical = fs::canonicalize(Path::new(raw_path))
        .map_err(|err| format!("dropped file not found or cannot be resolved: {err}"))?;
    let cleaned = validate_resolved_path(&canonical)?;

    if is_protected_drop_path(&cleaned, data_dir) {
        return Err("reading files inside nexum data directory is denied".to_owned());
    }

    if !registry.is_allowed_at(&cleaned, now) {
        return Err("path was not recently dropped or drop permission expired".to_owned());
    }

    // TOCTOU 対策: 開いた FD のメタデータを再検証し、有界 `Read::take` で読み取る。
    let file =
        fs::File::open(&cleaned).map_err(|err| format!("failed to open dropped file: {err}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("failed to inspect dropped file metadata: {err}"))?;
    if !meta.is_file() {
        return Err("dropped target is not a regular file".to_owned());
    }
    if meta.len() > MAX_DROPPED_FILE_BYTES {
        return Err(format!(
            "dropped file exceeds maximum size limit of {} bytes",
            MAX_DROPPED_FILE_BYTES
        ));
    }

    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_DROPPED_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read dropped file: {err}"))?;
    if (bytes.len() as u64) > MAX_DROPPED_FILE_BYTES {
        return Err(format!(
            "dropped file exceeds maximum size limit of {} bytes",
            MAX_DROPPED_FILE_BYTES
        ));
    }

    let file_name = cleaned
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "dropped file name contains invalid UTF-8".to_owned())?
        .to_owned();
    let mime_type = guess_mime_type(&cleaned).to_owned();
    let byte_length = bytes.len() as u64;
    let data_base64 = encode_base64(&bytes);

    Ok(DesktopDroppedFileContent {
        file_name,
        mime_type,
        byte_length,
        data_base64,
    })
}

/// ドロップ許可証付きでワークスペース外の通常ファイルを読み取る Tauri コマンド。
#[tauri::command]
pub async fn desktop_read_dropped_file(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    dropped_paths: State<'_, RecentDroppedPaths>,
    path: String,
) -> Result<DesktopDroppedFileContent, String> {
    ensure_authorized_main_webview(&webview)?;
    let permit = dropped_paths.acquire_read_permit().await?;
    let data_dir = state.data_dir().to_path_buf();
    let registry = dropped_paths.inner().clone();
    let now = Instant::now();

    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read_dropped_file_at(&path, &data_dir, &registry, now)
    })
    .await
    .map_err(|err| format!("dropped file reader task failed: {err}"))?
}

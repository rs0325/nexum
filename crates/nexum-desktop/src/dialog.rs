//! OS ネイティブフォルダ／ファイル選択ダイアログ統合（非ブロッキング・単一フライト制御）。

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use nexum_core::security::strip_windows_verbatim_prefix;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tokio::sync::oneshot;

use crate::window::{MAIN_WINDOW_LABEL, is_allowed_webview_url};

/// ファイル選択ダイアログへ登録できるフィルタの最大件数。
pub const MAX_DIALOG_FILTERS: usize = 8;

/// 1 フィルタあたりに許可する拡張子の最大件数。
pub const MAX_EXTENSIONS_PER_FILTER: usize = 16;

/// フィルタ表示名の最大文字数。
const MAX_FILTER_NAME_CHARS: usize = 64;

/// 拡張子 1 件あたりの最大文字数。
const MAX_EXTENSION_CHARS: usize = 32;

/// ダイアログタイトルの最大文字数。
const MAX_DIALOG_TITLE_CHARS: usize = 128;

/// ファイル選択ダイアログの拡張子フィルタ入力（Web 側 `desktop-dialog.ts` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialogFileFilterInput {
    /// フィルタ表示名（例: `"SQLite Database"`）。
    pub name: String,
    /// 先頭ドットなしの拡張子配列（例: `["sqlite", "db", "sqlite3"]`）。先頭 `.` 付き入力も正規化する。
    #[serde(default)]
    pub extensions: Vec<String>,
}

/// OS ネイティブダイアログの選択結果（Web 側 `desktop-dialog.ts` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickPathResult {
    /// ユーザーがキャンセルまたはウィンドウ破棄で終了した場合 `true`。
    pub canceled: bool,
    /// 選択されたローカルパス（キャンセル時は `None`）。
    pub path: Option<String>,
}

impl PickPathResult {
    /// キャンセル結果を構築する。
    pub fn canceled() -> Self {
        Self {
            canceled: true,
            path: None,
        }
    }

    /// 選択完了結果を構築する。
    pub fn selected(path: String) -> Self {
        Self {
            canceled: false,
            path: Some(path),
        }
    }
}

/// ダイアログの多重起動を防ぐ Tauri 管理状態（単一フライト制御）。
#[derive(Debug, Default)]
pub struct DialogState {
    busy: AtomicBool,
}

impl DialogState {
    /// ダイアログが現在表示中かどうかを返す。
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }
}

/// ダイアログ表示中の排他制御 RAII ガード。
///
/// キャンセル・エラー・パニック時を含め、`Drop` で必ず占有フラグを解放する。
#[derive(Debug)]
pub struct DialogBusyGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> DialogBusyGuard<'a> {
    /// 非ブロッキングで単一フライト枠を獲得する。既に表示中なら即エラーを返す。
    pub fn try_acquire(state: &'a DialogState) -> Result<Self, String> {
        state
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self { flag: &state.busy })
            .map_err(|_| "another file dialog is already open".to_owned())
    }
}

impl Drop for DialogBusyGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// 許可オリジンのメインウィンドウからの呼び出しのみを通過させる検証ヘルパー。
fn ensure_authorized_main_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != MAIN_WINDOW_LABEL
        || !window
            .url()
            .ok()
            .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return Err("unauthorized webview origin".to_owned());
    }
    Ok(())
}

/// Windows verbatim プレフィックスを除去し、OS 正規区切り文字へ統一したディレクトリパスを返す。
fn normalize_os_dir_path(path: PathBuf) -> PathBuf {
    strip_windows_verbatim_prefix(path).components().collect()
}

/// OS 環境変数から実在するユーザーホームディレクトリを解決する。
fn resolve_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let candidate = std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE")?;
            let path = std::env::var_os("HOMEPATH")?;
            if drive.is_empty() || path.is_empty() {
                return None;
            }
            let mut combined = drive;
            combined.push(path);
            Some(PathBuf::from(combined))
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });

    #[cfg(not(windows))]
    let candidate = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    candidate
        .filter(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()))
        .map(normalize_os_dir_path)
}

/// Windows 予約デバイス名（`CON`, `NUL`, `COM1` 等、末尾空白付きも含む）かどうかを判定する。
///
/// クロスプラットフォームで入力防御とテスト挙動を一貫させるため、非 Windows 環境でも
/// 同一の判定を適用し、該当する入力は安全側としてホームディレクトリへフォールバックする。
fn is_windows_reserved_device_name(segment: &str) -> bool {
    let trimmed = segment.trim_end();
    let stem = trimmed.split('.').next().unwrap_or(trimmed).trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// NUL バイト・制御文字・Windows UNC・デバイス名前空間・予約デバイス名を含む危険な入力を判定する。
fn is_unsafe_dialog_path(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return true;
    }

    // Windows UNC (\\server\share, //server/share) およびデバイス名前空間 (\\.\, \\?\)
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return true;
    }

    for component in Path::new(raw).components() {
        match component {
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                if matches!(
                    prefix.kind(),
                    Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                        | Prefix::VerbatimDisk(..)
                        | Prefix::DeviceNS(..)
                        | Prefix::Verbatim(..)
                ) {
                    return true;
                }
            }
            Component::Normal(seg) => {
                let text = seg.to_string_lossy();
                if is_windows_reserved_device_name(&text) {
                    return true;
                }
            }
            _ => {}
        }
    }

    false
}

/// `~` および `~/...`（`~\...`）をホームディレクトリへ展開する。
fn expand_tilde(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix(r"~\")) {
        let home_dir = home?;
        let trimmed_rest = rest.trim_start_matches(['/', '\\']);
        if trimmed_rest.is_empty() {
            return Some(home_dir.to_path_buf());
        }
        return Some(home_dir.join(trimmed_rest));
    }
    Some(PathBuf::from(raw))
}

/// ダイアログ初期表示ディレクトリを安全に解決する。
///
/// - NUL バイト・制御文字・UNC (`\\server\...`, `//server/...`)・デバイス名前空間 (`\\?\`, `\\.\`)
///   はファイルシステム I/O を発行せずに拒否し、ホームディレクトリへフォールバックする。
/// - `~` / `~/...` はユーザーホームディレクトリへ展開する。
/// - 既存ディレクトリはそのパス、既存ファイルは親ディレクトリ、未存在パスは最寄りの既存祖先ディレクトリを返す。
/// - 未指定・空文字・解決不能時は実在するホームディレクトリへフォールバックする。
pub fn resolve_initial_dialog_dir(default_path: Option<&str>) -> Option<PathBuf> {
    let home = resolve_home_dir();

    let Some(raw) = default_path.map(str::trim) else {
        return home;
    };

    if is_unsafe_dialog_path(raw) {
        return home;
    }

    let Some(candidate) = expand_tilde(raw, home.as_deref()).map(normalize_os_dir_path) else {
        return home;
    };

    if let Ok(meta) = fs::metadata(&candidate) {
        if meta.is_dir() {
            return Some(normalize_os_dir_path(candidate));
        }
        if meta.is_file()
            && let Some(parent) = candidate.parent()
            && fs::metadata(parent).is_ok_and(|m| m.is_dir())
        {
            return Some(normalize_os_dir_path(parent.to_path_buf()));
        }
    }

    for ancestor in candidate.ancestors().skip(1) {
        if !ancestor.as_os_str().is_empty() && fs::metadata(ancestor).is_ok_and(|m| m.is_dir()) {
            return Some(normalize_os_dir_path(ancestor.to_path_buf()));
        }
    }

    home
}

/// フィルタ入力配列をサニタイズし、安全な `(表示名, 拡張子配列)` のリストへ変換する。
///
/// - フィルタ数は最大 [`MAX_DIALOG_FILTERS`] 件、各フィルタの拡張子数は最大 [`MAX_EXTENSIONS_PER_FILTER`] 件。
/// - 先頭 `.` を除去し、ASCII 英数字・`-`・`_` のみで構成される拡張子のみを小文字化して許可する。
/// - 有効な拡張子が 0 件になったフィルタは除外する。
pub fn sanitize_dialog_filters(
    filters: Option<Vec<DialogFileFilterInput>>,
) -> Vec<(String, Vec<String>)> {
    let Some(raw_filters) = filters else {
        return Vec::new();
    };

    let mut sanitized = Vec::new();

    for filter in raw_filters {
        if sanitized.len() >= MAX_DIALOG_FILTERS {
            break;
        }

        let mut extensions = Vec::new();
        for raw_ext in filter.extensions {
            if extensions.len() >= MAX_EXTENSIONS_PER_FILTER {
                break;
            }
            let cleaned = raw_ext.trim().trim_start_matches('.');
            if cleaned.is_empty() || cleaned.len() > MAX_EXTENSION_CHARS {
                continue;
            }
            if !cleaned
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            {
                continue;
            }
            let normalized = cleaned.to_ascii_lowercase();
            if !extensions.contains(&normalized) {
                extensions.push(normalized);
            }
        }

        if extensions.is_empty() {
            continue;
        }

        let cleaned_name: String = filter
            .name
            .trim()
            .chars()
            .filter(|ch| !ch.is_control())
            .take(MAX_FILTER_NAME_CHARS)
            .collect();
        let name = if cleaned_name.is_empty() {
            "Files".to_owned()
        } else {
            cleaned_name
        };

        sanitized.push((name, extensions));
    }

    sanitized
}

/// ダイアログタイトル文字列をサニタイズする（制御文字除去・最大長制限）。
fn sanitize_dialog_title(title: Option<String>) -> Option<String> {
    let raw = title?;
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_DIALOG_TITLE_CHARS)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// `tauri_plugin_dialog::FilePath` をローカルファイルシステムパスへ変換し、
/// Windows `\\?\` verbatim プレフィックスを除去して UTF-8 文字列化する。
pub fn normalize_picked_file_path(picked: FilePath) -> Result<String, String> {
    let path = picked
        .into_path()
        .map_err(|err| format!("selected entry is not a local filesystem path: {err}"))?;
    let cleaned = strip_windows_verbatim_prefix(path);
    cleaned
        .into_os_string()
        .into_string()
        .map_err(|_| "selected path contains invalid UTF-8".to_owned())
}

/// OS ネイティブのフォルダ選択ダイアログを非ブロッキングで起動する Tauri コマンド。
#[tauri::command]
pub async fn desktop_pick_directory(
    window: WebviewWindow,
    app: AppHandle,
    state: State<'_, DialogState>,
    default_path: Option<String>,
    title: Option<String>,
) -> Result<PickPathResult, String> {
    ensure_authorized_main_window(&window)?;
    let Ok(_guard) = DialogBusyGuard::try_acquire(&state) else {
        return Ok(PickPathResult::canceled());
    };

    let mut builder = app.dialog().file().set_parent(&window);
    if let Some(sanitized_title) = sanitize_dialog_title(title) {
        builder = builder.set_title(sanitized_title);
    }
    if let Some(initial_dir) = resolve_initial_dialog_dir(default_path.as_deref()) {
        builder = builder.set_directory(initial_dir);
    }

    let (tx, rx) = oneshot::channel();
    builder.pick_folder(move |picked| {
        let _ = tx.send(picked);
    });

    match rx.await {
        Ok(Some(file_path)) => Ok(PickPathResult::selected(normalize_picked_file_path(
            file_path,
        )?)),
        Ok(None) | Err(_) => Ok(PickPathResult::canceled()),
    }
}

/// OS ネイティブのファイル選択ダイアログを非ブロッキングで起動する Tauri コマンド。
#[tauri::command]
pub async fn desktop_pick_file(
    window: WebviewWindow,
    app: AppHandle,
    state: State<'_, DialogState>,
    default_path: Option<String>,
    title: Option<String>,
    filters: Option<Vec<DialogFileFilterInput>>,
) -> Result<PickPathResult, String> {
    ensure_authorized_main_window(&window)?;
    let Ok(_guard) = DialogBusyGuard::try_acquire(&state) else {
        return Ok(PickPathResult::canceled());
    };

    let mut builder = app.dialog().file().set_parent(&window);
    if let Some(sanitized_title) = sanitize_dialog_title(title) {
        builder = builder.set_title(sanitized_title);
    }
    if let Some(initial_dir) = resolve_initial_dialog_dir(default_path.as_deref()) {
        builder = builder.set_directory(initial_dir);
    }
    for (name, extensions) in sanitize_dialog_filters(filters) {
        let ext_refs: Vec<&str> = extensions.iter().map(String::as_str).collect();
        builder = builder.add_filter(name, &ext_refs);
    }

    let (tx, rx) = oneshot::channel();
    builder.pick_file(move |picked| {
        let _ = tx.send(picked);
    });

    match rx.await {
        Ok(Some(file_path)) => Ok(PickPathResult::selected(normalize_picked_file_path(
            file_path,
        )?)),
        Ok(None) | Err(_) => Ok(PickPathResult::canceled()),
    }
}

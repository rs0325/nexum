#![forbid(unsafe_code)]
//! 外部エディタ検出・起動、エクスプローラー表示、外部 URL およびローカル HTML 起動コマンド。
//!
//! 外部起動時はコマンド文字列を組み立てず、
//! ホワイトリスト・ローカルパス安全検証（UNC / デバイス名前空間 / ADS / 予約デバイス名 / 引数インジェクション遮断）・
//! URL スキーム検証を通過した対象のみを直接起動する。

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};

use nexum_contracts::{ExecutionTarget, SessionListParams, SessionListResult, WorkspaceListResult};
use nexum_core::security::{path_is_within, strip_windows_verbatim_prefix};
use serde::{Deserialize, Serialize};
use tauri::{State, Webview};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

use crate::daemon;
use crate::state::AppRuntimeState;
use crate::window::ensure_authorized_main_webview;

/// Windows で外部プロセス起動時にコンソールウィンドウを抑止するフラグ。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 外部エディタ起動の厳格ホワイトリスト種別（`apps/web/src/env.d.ts` の `EditorKind` と厳密一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EditorKind {
    #[serde(rename = "vscode")]
    VsCode,
    #[serde(rename = "intellij")]
    IntellijIdea,
    #[serde(rename = "cursor")]
    Cursor,
    #[serde(rename = "zed")]
    Zed,
}

impl EditorKind {
    /// サポート対象の全外部エディタ一覧（UI 表示順）。
    pub const ALL: [Self; 4] = [Self::VsCode, Self::IntellijIdea, Self::Cursor, Self::Zed];

    /// UI 表示用の人間可読名。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::VsCode => "VS Code",
            Self::IntellijIdea => "IntelliJ IDEA",
            Self::Cursor => "Cursor",
            Self::Zed => "Zed",
        }
    }

    /// 既定ショートカット表記ヒント。
    pub const fn shortcut_hint(self) -> Option<&'static str> {
        match self {
            Self::VsCode => {
                if cfg!(target_os = "macos") {
                    Some("⌘O")
                } else {
                    Some("Ctrl+O")
                }
            }
            Self::IntellijIdea | Self::Cursor | Self::Zed => None,
        }
    }
}

/// ホスト OS 上で検出された外部エディタ情報（`env.d.ts` の `DetectedEditorInfo` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedEditorInfo {
    pub kind: EditorKind,
    pub display_name: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut_hint: Option<String>,
}

/// Windows 予約デバイス名（`CON`, `NUL`, `COM1..9`, `LPT1..9` 等）かどうかを判定する。
fn is_windows_reserved_device_name(segment: &str) -> bool {
    let trimmed = segment.trim_end_matches([' ', '.']);
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches([' ', '.']);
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

/// `\\?\C:\...` / `\\?\C:/...` 形式の正規ローカルドライブ verbatim プレフィックスを剥がした本体を返す。
fn strip_verbatim_disk_prefix(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix(r"\\?\")?;
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        Some(rest)
    } else {
        None
    }
}

fn resolve_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(profile);
            if p.is_dir() {
                return Some(strip_windows_verbatim_prefix(p));
            }
        }
        if let (Some(drive), Some(path)) = (
            std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty()),
            std::env::var_os("HOMEPATH").filter(|v| !v.is_empty()),
        ) {
            let mut combined = drive;
            combined.push(path);
            let p = PathBuf::from(combined);
            if p.is_dir() {
                return Some(strip_windows_verbatim_prefix(p));
            }
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(home);
            if p.is_dir() {
                return Some(strip_windows_verbatim_prefix(p));
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
    }
}

fn expand_tilde_path(raw: &str) -> Result<PathBuf, String> {
    if raw == "~" {
        return resolve_home_dir()
            .ok_or_else(|| "not_found: home directory could not be resolved".to_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix(r"~\")) {
        let home = resolve_home_dir()
            .ok_or_else(|| "not_found: home directory could not be resolved".to_owned())?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn has_non_drive_url_scheme(raw: &str) -> bool {
    let Some(colon_idx) = raw.find(':') else {
        return false;
    };
    if colon_idx <= 1 {
        return false;
    }
    let scheme = &raw[..colon_idx];
    let bytes = scheme.as_bytes();
    bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn reject_disallowed_file_url_encodings(raw_url: &str) -> Result<(), String> {
    let bytes = raw_url.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'%'
            && !bytes
                .get(idx + 1..idx + 3)
                .is_some_and(|hex| hex.len() == 2 && hex.iter().all(u8::is_ascii_hexdigit))
        {
            return Err("path_denied: file:// URL contains invalid percent-encoding".to_owned());
        }
    }
    let lower = raw_url.to_ascii_lowercase();
    if lower.contains("%00") {
        return Err(
            "path_denied: file:// URL must not contain percent-encoded NUL bytes".to_owned(),
        );
    }
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(
            "path_denied: percent-encoded traversal or path separators are denied in file:// URLs"
                .to_owned(),
        );
    }
    Ok(())
}

/// 外部起動コマンド向けに入力パス文字列を正規化・事前検証する。
///
/// - 空文字・NUL・制御文字・二重引用符 `"` を拒否
/// - ローカル `file:///` / `file://localhost/...` をローカルパスへ変換（リモートホスト・不正エンコード・非 `file:` スキームを拒否）
/// - 先頭の正規ローカルドライブ Verbatim（`\\?\<Drive>:\` / `\\?\<Drive>:/`）を除去
/// - `~` / `~/...` / `~\...` をホームディレクトリへ展開
/// - 展開後のパスに `validate_raw_path` を適用
pub fn normalize_external_open_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("path_denied: path must not be empty".to_owned());
    }
    if raw.bytes().any(|b| b == 0) || raw.chars().any(char::is_control) {
        return Err("path_denied: path must not contain NUL or control characters".to_owned());
    }
    if raw.contains('"') {
        return Err("path_denied: path must not contain double quotes".to_owned());
    }

    let trimmed = raw.trim();
    let stripped = strip_verbatim_disk_prefix(trimmed).unwrap_or(trimmed);

    if stripped
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        reject_disallowed_file_url_encodings(stripped)?;
        let parsed = tauri::Url::parse(stripped)
            .map_err(|err| format!("path_denied: invalid file:// URL: {err}"))?;
        if let Some(host) = parsed.host_str()
            && !host.is_empty()
            && !host.eq_ignore_ascii_case("localhost")
        {
            return Err("path_denied: remote file:// hosts are denied".to_owned());
        }
        let local_path = parsed.to_file_path().map_err(|()| {
            "path_denied: file:// URL could not be converted to a local file path".to_owned()
        })?;
        let local_str = local_path
            .to_str()
            .ok_or_else(|| "path_denied: file:// URL resolved to invalid UTF-8".to_owned())?;
        let normalized_local = strip_verbatim_disk_prefix(local_str).unwrap_or(local_str);
        validate_raw_path(normalized_local)?;
        return Ok(PathBuf::from(normalized_local));
    }

    if has_non_drive_url_scheme(stripped) {
        return Err(
            "path_denied: only local file paths and local file:// URLs are supported".to_owned(),
        );
    }

    validate_raw_path(stripped)?;
    let expanded = expand_tilde_path(stripped)?;
    if expanded != Path::new(stripped) {
        let expanded_str = expanded
            .to_str()
            .ok_or_else(|| "path_denied: expanded home path contains invalid UTF-8".to_owned())?;
        let normalized_expanded = strip_verbatim_disk_prefix(expanded_str).unwrap_or(expanded_str);
        validate_raw_path(normalized_expanded)?;
        return Ok(PathBuf::from(normalized_expanded));
    }

    Ok(expanded)
}

/// `ScratchOffloader::session_scratch_dir` と同一のディレクトリ名サニタイズ規則。
fn sanitize_scratch_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unknown".to_owned()
    } else if is_windows_reserved_device_name(&cleaned) {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

/// Windows ドライブレター接頭辞（例: `C:\` / `C:/`）を除いた部分に NTFS ADS コロン `:` が含まれるか判定する。
fn has_ntfs_ads_colon(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let rest = if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
    {
        &raw[2..]
    } else {
        raw
    };
    rest.contains(':')
}

/// `workspace_id` / `session_id` 識別子の基本的な安全性を検証する。
pub fn validate_scope_id(value: &str, field_name: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_name} must not be empty"));
    }
    if trimmed.len() > 128 {
        return Err(format!("{field_name} exceeds maximum length"));
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || ch.is_control() || ch == '/' || ch == '\\')
        || trimmed.contains("..")
    {
        return Err(format!("{field_name} contains disallowed characters"));
    }
    Ok(())
}

/// ファイルシステム I/O 発行前に生パス文字列を厳格検証する（第 1 層防御）。
///
/// - 空文字・NUL・制御文字・二重引用符 `"` を拒否
/// - 引数インジェクション防止のため先頭 `-` を拒否
/// - `file:` URI スキームを拒否
/// - Windows UNC (`\\server\...`, `//server/...`)・デバイス名前空間 (`\\.\`, `\\?\`) を拒否
/// - NTFS 代替データストリーム（ADS `:`）および Windows 予約デバイス名を拒否
pub fn validate_raw_path(raw: &str) -> Result<&str, String> {
    if raw.trim().is_empty() {
        return Err("path_denied: path must not be empty".to_owned());
    }
    if raw.bytes().any(|b| b == 0) || raw.chars().any(|ch| ch.is_control()) {
        return Err("path_denied: path must not contain NUL or control characters".to_owned());
    }
    if raw.contains('"') {
        return Err("path_denied: path must not contain double quotes".to_owned());
    }
    if raw.trim_start().starts_with('-') {
        return Err("path_denied: path must not start with '-'".to_owned());
    }
    if raw
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return Err("path_denied: file: URI is not accepted as a filesystem path".to_owned());
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err("path_denied: UNC and device namespace paths are denied".to_owned());
    }
    if has_ntfs_ads_colon(raw) {
        return Err("path_denied: NTFS alternate data streams are denied".to_owned());
    }

    for component in Path::new(raw).components() {
        match component {
            Component::Prefix(prefix) => {
                if matches!(
                    prefix.kind(),
                    Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                        | Prefix::VerbatimDisk(..)
                        | Prefix::DeviceNS(..)
                        | Prefix::Verbatim(..)
                ) {
                    return Err(
                        "path_denied: UNC and verbatim device prefixes are denied".to_owned()
                    );
                }
            }
            Component::Normal(seg) => {
                let text = seg.to_string_lossy();
                if is_windows_reserved_device_name(&text) {
                    return Err("path_denied: Windows reserved device names are denied".to_owned());
                }
            }
            _ => {}
        }
    }

    // 非 Windows 環境でもバックスラッシュ区切りの予約デバイス名（例: `C:\tmp\CON`）を一貫拒否する。
    for seg in raw.split(['/', '\\']) {
        if !seg.is_empty() && is_windows_reserved_device_name(seg) {
            return Err("path_denied: Windows reserved device names are denied".to_owned());
        }
    }

    Ok(raw)
}

/// `fs::canonicalize` 解決後の実体パスに対して UNC / Verbatim / DeviceNS / ADS / 予約デバイス名 /
/// 引数インジェクション文字を再検証し、`\\?\` プレフィックス除去済みの安全な `PathBuf` を返す（第 2 層防御）。
///
/// 260 文字超のため `strip_windows_verbatim_prefix` 後も `Prefix::VerbatimDisk` (`\\?\C:\...`) が
/// 残る正規ローカルドライブパスは UNC 扱いせず許容する。
pub fn validate_resolved_path(canonical: &Path) -> Result<PathBuf, String> {
    // 1. `strip_windows_verbatim_prefix` 適用前に、`\\?\UNC\...` や `\\.\...` 等の危険プレフィックスを拒否する。
    //    ローカルドライブの `\\?\C:\...`（`Prefix::VerbatimDisk`）と通常ドライブ `Prefix::Disk` のみ通過させる。
    for component in canonical.components() {
        if let Component::Prefix(prefix) = component
            && matches!(
                prefix.kind(),
                Prefix::UNC(..)
                    | Prefix::VerbatimUNC(..)
                    | Prefix::DeviceNS(..)
                    | Prefix::Verbatim(..)
            )
        {
            return Err("path_denied: resolved path points to UNC or device namespace".to_owned());
        }
    }

    let cleaned = strip_windows_verbatim_prefix(canonical.to_path_buf());
    let cleaned_str = cleaned
        .to_str()
        .ok_or_else(|| "path_denied: resolved path contains invalid UTF-8".to_owned())?;

    if cleaned_str.trim().is_empty() {
        return Err("path_denied: resolved path must not be empty".to_owned());
    }
    if cleaned_str.bytes().any(|b| b == 0) || cleaned_str.chars().any(|ch| ch.is_control()) {
        return Err("path_denied: resolved path contains NUL or control characters".to_owned());
    }
    if cleaned_str.contains('"') || cleaned_str.trim_start().starts_with('-') {
        return Err("path_denied: resolved path contains disallowed characters".to_owned());
    }

    let verbatim_disk_body = strip_verbatim_disk_prefix(cleaned_str);
    if verbatim_disk_body.is_none()
        && (cleaned_str.starts_with(r"\\") || cleaned_str.starts_with("//"))
    {
        return Err("path_denied: resolved path points to UNC or device namespace".to_owned());
    }

    let body_str = verbatim_disk_body.unwrap_or(cleaned_str);
    if has_ntfs_ads_colon(body_str) {
        return Err("path_denied: resolved path contains NTFS alternate data stream".to_owned());
    }

    for component in cleaned.components() {
        match component {
            Component::Prefix(prefix) => {
                if matches!(
                    prefix.kind(),
                    Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                        | Prefix::DeviceNS(..)
                        | Prefix::Verbatim(..)
                ) {
                    return Err("path_denied: resolved path contains disallowed prefix".to_owned());
                }
            }
            Component::Normal(seg) => {
                let text = seg.to_string_lossy();
                if is_windows_reserved_device_name(&text) {
                    return Err(
                        "path_denied: resolved path contains Windows reserved device name"
                            .to_owned(),
                    );
                }
            }
            _ => {}
        }
    }

    for seg in body_str.split(['/', '\\']) {
        if !seg.is_empty() && is_windows_reserved_device_name(seg) {
            return Err(
                "path_denied: resolved path contains Windows reserved device name".to_owned(),
            );
        }
    }

    Ok(cleaned)
}

/// 正規化済み対象パスが `<data_dir>` 配下に含まれるかを判定する。
///
/// `data_dir` 自体の `canonicalize` に失敗した場合はフェイルクローズで `true`（拒否対象）を返す。
pub fn is_within_data_dir(canonical_target: &Path, data_dir: &Path) -> bool {
    let Ok(canonical_data_dir) = fs::canonicalize(data_dir) else {
        return true;
    };
    path_is_within(canonical_target, &canonical_data_dir)
}

fn resolve_relative_scratch_candidate(input_path: &Path, scratch_root: &Path) -> Option<PathBuf> {
    let own_dir_name = scratch_root.file_name()?;
    let mut comps = input_path.components();
    match comps.next()? {
        Component::Normal(first) if first == "scratch" => {}
        _ => return None,
    }
    match comps.next()? {
        Component::Normal(second) if second == own_dir_name => {}
        _ => return None,
    }
    let mut candidate = scratch_root.to_path_buf();
    for comp in comps {
        match comp {
            Component::Normal(seg) => candidate.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(candidate)
}

fn resolve_canonical_local_target(candidate: &Path) -> Result<PathBuf, String> {
    let canonical_target = fs::canonicalize(candidate).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => {
            format!("not_found: target path does not exist or cannot be resolved: {err}")
        }
        io::ErrorKind::PermissionDenied => {
            format!("permission_denied: target path cannot be accessed: {err}")
        }
        _ => format!("path_denied: target path cannot be resolved: {err}"),
    })?;
    let cleaned_target = validate_resolved_path(&canonical_target)?;

    let meta = fs::metadata(&cleaned_target).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => {
            format!("not_found: failed to inspect target path metadata: {err}")
        }
        io::ErrorKind::PermissionDenied => {
            format!("permission_denied: failed to inspect target path metadata: {err}")
        }
        _ => format!("path_denied: failed to inspect target path metadata: {err}"),
    })?;
    if !meta.is_file() && !meta.is_dir() {
        return Err("path_denied: target path must be a regular file or directory".to_owned());
    }

    Ok(cleaned_target)
}

fn ensure_local_html_file(cleaned: PathBuf) -> Result<PathBuf, String> {
    let meta = fs::metadata(&cleaned)
        .map_err(|err| format!("not_found: failed to inspect local HTML metadata: {err}"))?;
    if !meta.is_file() {
        return Err("path_denied: local HTML target must be a regular file".to_owned());
    }

    let ext_ok = cleaned
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"));
    if !ext_ok {
        return Err(
            "path_denied: only .html and .htm files can be opened in the browser".to_owned(),
        );
    }

    Ok(cleaned)
}

/// ワークスペース相対パス解決用のスコープ情報。
pub struct WorkspacePathScope<'a> {
    pub workspace_id: &'a str,
    pub workspace_root: &'a Path,
    pub is_scratch_workspace: bool,
    pub session_id: Option<&'a str>,
    pub session_working_dir: Option<&'a Path>,
    pub registered_worktrees: &'a [PathBuf],
    pub data_dir: &'a Path,
}

/// 入力パスを正規化・相対解決し、symlink 解決後の実体パスが安全なローカルファイル／ディレクトリであることを検証する。
pub fn resolve_and_validate_workspace_path_with_scope(
    raw_path: &str,
    scope: &WorkspacePathScope<'_>,
) -> Result<PathBuf, String> {
    validate_scope_id(scope.workspace_id, "workspaceId")?;
    if let Some(sid) = scope.session_id {
        validate_scope_id(sid, "sessionId")?;
    }
    let normalized = normalize_external_open_path(raw_path)?;

    if normalized.is_absolute() {
        return resolve_canonical_local_target(&normalized);
    }

    let validated_session_dir = scope
        .session_working_dir
        .and_then(|swd| fs::canonicalize(swd).ok())
        .and_then(|canon| validate_resolved_path(&canon).ok())
        .filter(|cleaned| fs::metadata(cleaned).is_ok_and(|m| m.is_dir()));

    let scratch_root = scope.session_id.and_then(|sid| {
        let scratch_name = sanitize_scratch_component(sid);
        let dir = scope.data_dir.join("scratch").join(scratch_name);
        fs::canonicalize(&dir)
            .ok()
            .and_then(|canon| validate_resolved_path(&canon).ok())
            .filter(|cleaned| fs::metadata(cleaned).is_ok_and(|m| m.is_dir()))
    });

    let cleaned_ws_root = fs::canonicalize(scope.workspace_root)
        .ok()
        .and_then(|canon| validate_resolved_path(&canon).ok())
        .filter(|cleaned| fs::metadata(cleaned).is_ok_and(|m| m.is_dir()));

    let candidate = if let Some(ref base) = validated_session_dir {
        let via_session = base.join(&normalized);
        if fs::symlink_metadata(&via_session).is_ok() {
            via_session
        } else if let Some(ref scratch) = scratch_root
            && let Some(via_scratch) = resolve_relative_scratch_candidate(&normalized, scratch)
            && fs::symlink_metadata(&via_scratch).is_ok()
        {
            via_scratch
        } else if let Some(ref ws_root) = cleaned_ws_root {
            ws_root.join(&normalized)
        } else {
            via_session
        }
    } else if let Some(ref scratch) = scratch_root
        && let Some(via_scratch) = resolve_relative_scratch_candidate(&normalized, scratch)
        && fs::symlink_metadata(&via_scratch).is_ok()
    {
        via_scratch
    } else if let Some(ref ws_root) = cleaned_ws_root {
        ws_root.join(&normalized)
    } else {
        return Err("not_found: workspace root path cannot be resolved".to_owned());
    };

    resolve_canonical_local_target(&candidate)
}

/// 登録済みワークスペース・セッション作業ディレクトリ基準でパスを解決し、
/// symlink 解決済みの安全な実体パスを返す。
pub fn resolve_and_validate_workspace_path(
    raw_path: &str,
    workspace_id: &str,
    workspace_root: &Path,
    session_working_dir: Option<&Path>,
    data_dir: &Path,
) -> Result<PathBuf, String> {
    resolve_and_validate_workspace_path_with_scope(
        raw_path,
        &WorkspacePathScope {
            workspace_id,
            workspace_root,
            is_scratch_workspace: false,
            session_id: None,
            session_working_dir,
            registered_worktrees: &[],
            data_dir,
        },
    )
}

/// 拡張スコープ対応のローカル HTML ブラウザ起動向けパス検証（`.html`/`.htm` 通常ファイル限定）。
pub fn validate_local_html_path_with_scope(
    raw_path: &str,
    scope: &WorkspacePathScope<'_>,
) -> Result<PathBuf, String> {
    let cleaned = resolve_and_validate_workspace_path_with_scope(raw_path, scope)?;
    ensure_local_html_file(cleaned)
}

/// ローカル HTML ブラウザ起動向けに、ワークスペース境界内・symlink 解決後 `.html`/`.htm` 通常ファイル限定で検証する。
pub fn validate_local_html_path(
    raw_path: &str,
    workspace_id: &str,
    workspace_root: &Path,
    session_working_dir: Option<&Path>,
    data_dir: &Path,
) -> Result<PathBuf, String> {
    validate_local_html_path_with_scope(
        raw_path,
        &WorkspacePathScope {
            workspace_id,
            workspace_root,
            is_scratch_workspace: false,
            session_id: None,
            session_working_dir,
            registered_worktrees: &[],
            data_dir,
        },
    )
}

/// 外部 URL を厳格検証し、RFC 3986 正規化済みの `http:` / `https:` URL 文字列を返す。
///
/// - `http:` / `https:` 以外のスキーム（`javascript:`, `file:`, `data:`, `smb:` 等）を拒否
/// - 制御文字・NUL・空白文字を拒否
/// - `username` / `password` 埋め込み認証情報を拒否
/// - ホスト部欠落を拒否
pub fn validate_external_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("external URL must not be empty".to_owned());
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || ch.is_control() || ch.is_whitespace())
    {
        return Err("external URL must not contain control or whitespace characters".to_owned());
    }

    // WHATWG URL は `http:example.com` や `https:///foo` を暗黙正規化するため、
    // 明示的な `http://` / `https://` プレフィックスを要求し、直後のスラッシュ・バックスラッシュも事前拒否する。
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .ok_or_else(|| {
            "disallowed external URL scheme; only explicit http:// and https:// URLs are allowed"
                .to_owned()
        })?;
    if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
        return Err("external URL must specify a valid host".to_owned());
    }

    let parsed =
        tauri::Url::parse(trimmed).map_err(|err| format!("invalid external URL: {err}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "disallowed external URL scheme '{other}'; only http and https are allowed"
            ));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("external URL must not contain embedded credentials".to_owned());
    }

    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("external URL must specify a valid host".to_owned());
    }

    let canonical = parsed.as_str().to_owned();
    if canonical
        .chars()
        .any(|ch| ch == '\0' || ch.is_control() || ch.is_whitespace() || ch == '"')
    {
        return Err("canonical external URL contains disallowed characters".to_owned());
    }

    Ok(canonical)
}

/// 外部エディタ起動用の固定引数配列を構築する（シェル非経由・引数インジェクション対策済み）。
pub fn build_editor_args(
    kind: EditorKind,
    canonical_path: &str,
    is_dir: bool,
    line: Option<u32>,
    column: Option<u32>,
) -> Result<Vec<String>, String> {
    if canonical_path.is_empty() || canonical_path.starts_with('-') {
        return Err("target path is invalid for editor invocation".to_owned());
    }

    let safe_line = line.filter(|&l| l >= 1);
    let safe_col = column.filter(|&c| c >= 1);

    let args = match kind {
        EditorKind::VsCode | EditorKind::Cursor => {
            if !is_dir && let Some(l) = safe_line {
                let target = match safe_col {
                    Some(c) => format!("{canonical_path}:{l}:{c}"),
                    None => format!("{canonical_path}:{l}"),
                };
                vec!["--goto".to_owned(), target]
            } else {
                vec![canonical_path.to_owned()]
            }
        }
        EditorKind::IntellijIdea => {
            if !is_dir && let Some(l) = safe_line {
                let mut v = vec!["--line".to_owned(), l.to_string()];
                if let Some(c) = safe_col {
                    v.push("--column".to_owned());
                    v.push(c.to_string());
                }
                v.push(canonical_path.to_owned());
                v
            } else {
                vec![canonical_path.to_owned()]
            }
        }
        EditorKind::Zed => {
            if !is_dir && let Some(l) = safe_line {
                let target = match safe_col {
                    Some(c) => format!("{canonical_path}:{l}:{c}"),
                    None => format!("{canonical_path}:{l}"),
                };
                vec![target]
            } else {
                vec![canonical_path.to_owned()]
            }
        }
    };

    Ok(args)
}

/// Linux の `xdg-open` へ非ディレクトリファイルを直接渡すことによる任意実行を防ぐため、
/// 常に実在ディレクトリ（ファイルの場合は親ディレクトリ）へ解決する。
pub fn resolve_linux_reveal_dir(canonical_target: &Path) -> Result<PathBuf, String> {
    let meta = fs::metadata(canonical_target)
        .map_err(|err| format!("failed to inspect reveal target: {err}"))?;
    if meta.is_dir() {
        return Ok(canonical_target.to_path_buf());
    }
    let parent = canonical_target
        .parent()
        .ok_or_else(|| "reveal target has no parent directory".to_owned())?;
    let parent_meta =
        fs::metadata(parent).map_err(|err| format!("failed to inspect parent directory: {err}"))?;
    if !parent_meta.is_dir() {
        return Err("reveal parent path is not a directory".to_owned());
    }
    Ok(parent.to_path_buf())
}

/// ホスト OS 上で利用可能な許可リスト外部エディタ一覧を検出して返す。
pub fn detect_editors() -> Vec<DetectedEditorInfo> {
    EditorKind::ALL
        .into_iter()
        .map(|kind| DetectedEditorInfo {
            kind,
            display_name: kind.display_name().to_owned(),
            available: resolve_editor_executable(kind).is_some(),
            shortcut_hint: kind.shortcut_hint().map(str::to_owned),
        })
        .collect()
}

/// 指定 `EditorKind` のシェル非経由で直接起動可能な実体実行ファイルパスを解決する。
pub fn resolve_editor_executable(kind: EditorKind) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        resolve_editor_executable_windows(kind)
    }
    #[cfg(target_os = "macos")]
    {
        resolve_editor_executable_macos(kind)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        resolve_editor_executable_linux(kind)
    }
}

#[cfg(target_os = "windows")]
fn is_exe_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

#[cfg(target_os = "windows")]
fn find_exe_in_path(names: &[&str], cmd_parent_exe: Option<(&str, &str)>) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if is_exe_file(&candidate) {
                return Some(candidate);
            }
        }
        // `bin\code.cmd` 等が PATH にある場合、`.cmd` ではなく親ディレクトリの本体 `.exe` を解決する。
        if let Some((cmd_name, parent_exe)) = cmd_parent_exe {
            let cmd_path = dir.join(cmd_name);
            if cmd_path.is_file()
                && let Some(parent) = dir.parent()
            {
                let exe = parent.join(parent_exe);
                if is_exe_file(&exe) {
                    return Some(exe);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn resolve_editor_executable_windows(kind: EditorKind) -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);

    let mut candidates: Vec<PathBuf> = Vec::new();
    match kind {
        EditorKind::VsCode => {
            if let Some(ref base) = local_app_data {
                candidates.push(base.join(r"Programs\Microsoft VS Code\Code.exe"));
            }
            if let Some(ref base) = program_files {
                candidates.push(base.join(r"Microsoft VS Code\Code.exe"));
            }
            if let Some(ref base) = program_files_x86 {
                candidates.push(base.join(r"Microsoft VS Code\Code.exe"));
            }
        }
        EditorKind::IntellijIdea => {
            if let Some(ref base) = local_app_data {
                for rel in [
                    r"Programs\IntelliJ IDEA Ultimate\bin\idea64.exe",
                    r"Programs\IntelliJ IDEA Community Edition\bin\idea64.exe",
                    r"Programs\IntelliJ IDEA\bin\idea64.exe",
                ] {
                    candidates.push(base.join(rel));
                }
            }
            if let Some(ref base) = program_files {
                let jb_dir = base.join("JetBrains");
                if let Ok(entries) = fs::read_dir(jb_dir) {
                    let mut dirs: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with("IntelliJ IDEA"))
                        })
                        .collect();
                    dirs.sort();
                    dirs.reverse();
                    for dir in dirs {
                        candidates.push(dir.join(r"bin\idea64.exe"));
                    }
                }
            }
        }
        EditorKind::Cursor => {
            if let Some(ref base) = local_app_data {
                candidates.push(base.join(r"Programs\cursor\Cursor.exe"));
            }
            if let Some(ref base) = program_files {
                candidates.push(base.join(r"cursor\Cursor.exe"));
            }
        }
        EditorKind::Zed => {
            if let Some(ref base) = local_app_data {
                candidates.push(base.join(r"Programs\Zed\Zed.exe"));
                candidates.push(base.join(r"Zed\zed.exe"));
            }
        }
    }

    if let Some(found) = candidates.into_iter().find(|p| is_exe_file(p)) {
        return Some(found);
    }

    match kind {
        EditorKind::VsCode => find_exe_in_path(&["Code.exe"], Some(("code.cmd", "Code.exe"))),
        EditorKind::IntellijIdea => find_exe_in_path(&["idea64.exe", "idea.exe"], None),
        EditorKind::Cursor => find_exe_in_path(&["Cursor.exe"], Some(("cursor.cmd", "Cursor.exe"))),
        EditorKind::Zed => find_exe_in_path(&["Zed.exe", "zed.exe"], None),
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(unix)]
fn find_unix_executable_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn resolve_editor_executable_macos(kind: EditorKind) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let rel_paths: &[&str] = match kind {
        EditorKind::VsCode => &["Visual Studio Code.app/Contents/Resources/app/bin/code"],
        EditorKind::IntellijIdea => &[
            "IntelliJ IDEA.app/Contents/MacOS/idea",
            "IntelliJ IDEA CE.app/Contents/MacOS/idea",
        ],
        EditorKind::Cursor => &["Cursor.app/Contents/Resources/app/bin/cursor"],
        EditorKind::Zed => &["Zed.app/Contents/MacOS/cli"],
    };

    for rel in rel_paths {
        let sys_candidate = Path::new("/Applications").join(rel);
        if is_executable_file(&sys_candidate) {
            return Some(sys_candidate);
        }
        if let Some(ref home_dir) = home {
            let user_candidate = home_dir.join("Applications").join(rel);
            if is_executable_file(&user_candidate) {
                return Some(user_candidate);
            }
        }
    }

    let path_names: &[&str] = match kind {
        EditorKind::VsCode => &["code"],
        EditorKind::IntellijIdea => &["idea"],
        EditorKind::Cursor => &["cursor"],
        EditorKind::Zed => &["zed"],
    };
    find_unix_executable_in_path(path_names)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn resolve_editor_executable_linux(kind: EditorKind) -> Option<PathBuf> {
    let names: &[&str] = match kind {
        EditorKind::VsCode => &["code"],
        EditorKind::IntellijIdea => &["idea", "intellij-idea-ultimate", "intellij-idea-community"],
        EditorKind::Cursor => &["cursor"],
        EditorKind::Zed => &["zed", "zeditor"],
    };

    if let Some(found) = find_unix_executable_in_path(names) {
        return Some(found);
    }

    for dir in ["/usr/bin", "/usr/local/bin", "/snap/bin"] {
        for name in names {
            let candidate = Path::new(dir).join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn spawn_detached(mut cmd: Command) -> Result<(), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .map(|_| ())
        .map_err(|err| format!("failed to launch external process: {err}"))
}

#[cfg(target_os = "windows")]
fn resolve_windows_system_exe(exe_name: &str) -> PathBuf {
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        let candidate = PathBuf::from(system_root).join("System32").join(exe_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(exe_name)
}

#[cfg(target_os = "windows")]
fn resolve_windows_explorer_exe() -> PathBuf {
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        let candidate = PathBuf::from(system_root).join("explorer.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("explorer.exe")
}

/// 検証済みの URL または絶対パスを OS の既定アプリで開く。
fn launch_default_handler(target: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        // `cmd.exe` を一切経由せず `rundll32.exe url.dll,FileProtocolHandler <url>` を直接起動する。
        let mut cmd = Command::new(resolve_windows_system_exe("rundll32.exe"));
        cmd.arg("url.dll,FileProtocolHandler").arg(target);
        spawn_detached(cmd)
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg(target);
        spawn_detached(cmd)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(target);
        spawn_detached(cmd)
    }
}

/// 検証済みパスを OS ファイルマネージャーで表示する（シェル非経由）。
fn launch_file_manager_reveal(canonical_target: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        let target_str = canonical_target
            .to_str()
            .ok_or_else(|| "resolved path contains invalid UTF-8".to_owned())?;
        let mut cmd = Command::new(resolve_windows_explorer_exe());
        if target_str.ends_with('\\') {
            // ドライブ直下等（例: `C:\`）は `/select,"C:\"` で末尾 `\"` がクォートを破壊するため、
            // 直接ディレクトリを開く。
            cmd.arg(target_str);
        } else {
            cmd.raw_arg(format!("/select,\"{target_str}\""));
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map(|_| ())
            .map_err(|err| format!("failed to launch explorer.exe: {err}"))
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg("-R").arg(canonical_target);
        spawn_detached(cmd)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let reveal_dir = resolve_linux_reveal_dir(canonical_target)?;
        let mut cmd = Command::new("xdg-open");
        cmd.arg(reveal_dir);
        spawn_detached(cmd)
    }
}

struct ResolvedWorkspaceScope {
    workspace_root: PathBuf,
    session_working_dir: Option<PathBuf>,
}

/// 認証付きループバック RPC で `workspace_id`（および指定時 `session_id`）の実在・所属を検証し、
/// 相対パス解決用の `workspace.root_path`・`session.working_dir` を取得する。
async fn resolve_workspace_scope(
    state: &AppRuntimeState,
    workspace_id: &str,
    session_id: Option<&str>,
) -> Result<ResolvedWorkspaceScope, String> {
    let bootstrap = state
        .get_or_refresh_bootstrap(false)
        .await
        .map_err(|err| format!("failed to connect to nexumd for workspace verification: {err}"))?;

    let ws_list: WorkspaceListResult =
        daemon::call_daemon_rpc(&bootstrap, "workspace.list", None::<&()>)
            .await
            .map_err(|err| format!("failed to query registered workspaces: {err}"))?;

    let workspace = ws_list
        .workspaces
        .into_iter()
        .find(|w| w.workspace_id == workspace_id)
        .ok_or_else(|| format!("not_found: workspace '{workspace_id}' is not registered"))?;

    let session_working_dir = if let Some(sid) = session_id {
        let params = SessionListParams {
            workspace_id: Some(workspace_id.to_owned()),
            project_id: None,
            include_completed: Some(true),
        };
        let session_list: SessionListResult =
            daemon::call_daemon_rpc(&bootstrap, "session.list", Some(&params))
                .await
                .map_err(|err| format!("failed to query workspace sessions: {err}"))?;

        let session = session_list
            .sessions
            .into_iter()
            .find(|s| s.session_id == sid && s.workspace_id == workspace_id)
            .ok_or_else(|| {
                format!(
                    "permission_denied: session '{sid}' does not belong to workspace '{workspace_id}'"
                )
            })?;

        match session.target {
            ExecutionTarget::Local { working_dir } => Some(PathBuf::from(working_dir)),
            ExecutionTarget::SshLease { .. } => None,
        }
    } else {
        None
    };

    Ok(ResolvedWorkspaceScope {
        workspace_root: PathBuf::from(workspace.root_path),
        session_working_dir,
    })
}

/// ホスト OS 上で利用可能な許可リスト外部エディタ一覧を返す Tauri コマンド。
#[tauri::command]
pub async fn desktop_detect_editors(webview: Webview) -> Result<Vec<DetectedEditorInfo>, String> {
    ensure_authorized_main_webview(&webview)?;
    tokio::task::spawn_blocking(detect_editors)
        .await
        .map_err(|err| format!("editor detection task failed: {err}"))
}

/// 検証通過後のファイル／ディレクトリを指定外部エディタでシェル非経由起動する Tauri コマンド。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn desktop_open_file_with(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
    editor: EditorKind,
    line: Option<u32>,
    column: Option<u32>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview).map_err(|err| format!("permission_denied: {err}"))?;
    validate_scope_id(&workspace_id, "workspaceId")?;
    if let Some(ref sid) = session_id {
        validate_scope_id(sid, "sessionId")?;
    }
    let normalized = normalize_external_open_path(&path)?;

    let scope = if normalized.is_absolute() {
        None
    } else {
        Some(resolve_workspace_scope(state.inner(), &workspace_id, session_id.as_deref()).await?)
    };
    let data_dir = state.data_dir().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let cleaned = match scope {
            None => resolve_canonical_local_target(&normalized)?,
            Some(scope) => resolve_and_validate_workspace_path_with_scope(
                &path,
                &WorkspacePathScope {
                    workspace_id: &workspace_id,
                    workspace_root: &scope.workspace_root,
                    is_scratch_workspace: false,
                    session_id: session_id.as_deref(),
                    session_working_dir: scope.session_working_dir.as_deref(),
                    registered_worktrees: &[],
                    data_dir: &data_dir,
                },
            )?,
        };
        let is_dir = fs::metadata(&cleaned).is_ok_and(|m| m.is_dir());
        let cleaned_str = cleaned
            .to_str()
            .ok_or_else(|| "path_denied: resolved path contains invalid UTF-8".to_owned())?;

        let exe = resolve_editor_executable(editor).ok_or_else(|| {
            format!(
                "not_found: editor '{}' is not installed or not found",
                editor.display_name()
            )
        })?;
        let args = build_editor_args(editor, cleaned_str, is_dir, line, column)?;

        let mut cmd = Command::new(exe);
        cmd.args(args);
        spawn_detached(cmd)
    })
    .await
    .map_err(|err| format!("open file with editor task failed: {err}"))?
}

/// 検証通過後のファイル／ディレクトリを OS のファイルマネージャーで表示する Tauri コマンド。
#[tauri::command]
pub async fn desktop_reveal_in_explorer(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview).map_err(|err| format!("permission_denied: {err}"))?;
    validate_scope_id(&workspace_id, "workspaceId")?;
    if let Some(ref sid) = session_id {
        validate_scope_id(sid, "sessionId")?;
    }
    let normalized = normalize_external_open_path(&path)?;

    let scope = if normalized.is_absolute() {
        None
    } else {
        Some(resolve_workspace_scope(state.inner(), &workspace_id, session_id.as_deref()).await?)
    };
    let data_dir = state.data_dir().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let cleaned = match scope {
            None => resolve_canonical_local_target(&normalized)?,
            Some(scope) => resolve_and_validate_workspace_path_with_scope(
                &path,
                &WorkspacePathScope {
                    workspace_id: &workspace_id,
                    workspace_root: &scope.workspace_root,
                    is_scratch_workspace: false,
                    session_id: session_id.as_deref(),
                    session_working_dir: scope.session_working_dir.as_deref(),
                    registered_worktrees: &[],
                    data_dir: &data_dir,
                },
            )?,
        };
        launch_file_manager_reveal(&cleaned)
    })
    .await
    .map_err(|err| format!("reveal in explorer task failed: {err}"))?
}

/// 厳格検証済み `http:` / `https:` URL を OS 既定ブラウザでシェル非経由起動する Tauri コマンド。
#[tauri::command]
pub async fn desktop_open_external_url(webview: Webview, url: String) -> Result<(), String> {
    ensure_authorized_main_webview(&webview).map_err(|err| format!("permission_denied: {err}"))?;
    let validated = validate_external_url(&url)?;
    tokio::task::spawn_blocking(move || launch_default_handler(&validated))
        .await
        .map_err(|err| format!("open external URL task failed: {err}"))?
}

/// `.html` / `.htm` 通常ファイルのみを OS 既定ブラウザで起動する Tauri コマンド。
#[tauri::command]
pub async fn desktop_open_local_html_in_browser(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview).map_err(|err| format!("permission_denied: {err}"))?;
    validate_scope_id(&workspace_id, "workspaceId")?;
    if let Some(ref sid) = session_id {
        validate_scope_id(sid, "sessionId")?;
    }
    let normalized = normalize_external_open_path(&path)?;

    let scope = if normalized.is_absolute() {
        None
    } else {
        Some(resolve_workspace_scope(state.inner(), &workspace_id, session_id.as_deref()).await?)
    };
    let data_dir = state.data_dir().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let cleaned = match scope {
            None => ensure_local_html_file(resolve_canonical_local_target(&normalized)?)?,
            Some(scope) => validate_local_html_path_with_scope(
                &path,
                &WorkspacePathScope {
                    workspace_id: &workspace_id,
                    workspace_root: &scope.workspace_root,
                    is_scratch_workspace: false,
                    session_id: session_id.as_deref(),
                    session_working_dir: scope.session_working_dir.as_deref(),
                    registered_worktrees: &[],
                    data_dir: &data_dir,
                },
            )?,
        };
        let file_url = tauri::Url::from_file_path(&cleaned).map_err(|()| {
            "path_denied: failed to convert local HTML path to file URL".to_owned()
        })?;
        launch_default_handler(file_url.as_str())
    })
    .await
    .map_err(|err| format!("open local HTML task failed: {err}"))?
}

/// 実体パスに対して内部データとその親フォルダの持ち出しを禁止する。
pub fn validate_file_action_target(target: &Path, data_dir: &Path) -> Result<(), String> {
    let data = fs::canonicalize(data_dir)
        .map_err(|_| "path_denied: データディレクトリを確認できません".to_owned())?;
    if path_is_within(&data, target)
        || (path_is_within(target, &data)
            && !["attachments", "scratch", "worktrees"]
                .iter()
                .any(|name| path_is_within(target, &data.join(name))))
    {
        return Err("path_denied: 内部データは操作できません".to_owned());
    }
    Ok(())
}

pub const IMAGE_VIEWER_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif", "tif", "tiff", "heic", "heif",
];

/// 正規化済みの実体が画像ビューアに渡せる通常ファイルか判定する。
pub fn is_image_viewer_target(target: &Path) -> bool {
    target.is_file()
        && target
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                IMAGE_VIEWER_EXTENSIONS
                    .iter()
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
            })
}

/// ローカルのスコープ検証を通過した画像を OS の既定アプリで開く。
#[tauri::command]
pub async fn desktop_open_image_in_viewer(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> Result<(), String> {
    let target = file_action_path(&webview, state.inner(), workspace_id, session_id, path).await?;
    tokio::task::spawn_blocking(move || {
        if !is_image_viewer_target(&target) {
            return Err("path_denied: 画像ビューアの対象外です".to_owned());
        }
        #[cfg(windows)]
        {
            crate::windows_shell::open_file(&target)
        }
        #[cfg(not(windows))]
        {
            launch_default_handler(&target)
        }
    })
    .await
    .map_err(|err| err.to_string())?
}

/// 正規化済みの実体がホスト OS で実行を許可されたファイルか判定する。
pub fn is_execution_target(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|v| v.to_str()) else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    if cfg!(target_os = "macos") && ext == "app" {
        return path.is_dir();
    }
    path.is_file()
        && match std::env::consts::OS {
            "windows" => matches!(ext.as_str(), "exe" | "bat" | "cmd" | "ps1"),
            "macos" => matches!(ext.as_str(), "sh" | "bash" | "zsh" | "command"),
            "linux" => matches!(ext.as_str(), "sh" | "bash" | "zsh" | "appimage"),
            _ => false,
        }
}

pub(crate) async fn file_action_path(
    webview: &Webview,
    state: &AppRuntimeState,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> Result<PathBuf, String> {
    ensure_authorized_main_webview(webview).map_err(|err| format!("permission_denied: {err}"))?;
    validate_scope_id(&workspace_id, "workspaceId")?;
    if let Some(sid) = &session_id {
        validate_scope_id(sid, "sessionId")?;
    }
    let scope = resolve_workspace_scope(state, &workspace_id, session_id.as_deref()).await?;
    if session_id.is_some() && scope.session_working_dir.is_none() {
        return Err("path_denied: リモートセッションのパスは操作できません".to_owned());
    }
    let data_dir = state.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || {
        let target = resolve_and_validate_workspace_path_with_scope(
            &path,
            &WorkspacePathScope {
                workspace_id: &workspace_id,
                workspace_root: &scope.workspace_root,
                is_scratch_workspace: false,
                session_id: session_id.as_deref(),
                session_working_dir: scope.session_working_dir.as_deref(),
                registered_worktrees: &[],
                data_dir: &data_dir,
            },
        )?;
        validate_file_action_target(&target, &data_dir)?;
        Ok(target)
    })
    .await
    .map_err(|err| err.to_string())?
}

/// 実体パスと作業フォルダをネイティブダイアログで確認し、承認時だけ起動する。
#[tauri::command]
pub async fn desktop_execute_file(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> Result<(), String> {
    let target = file_action_path(&webview, state.inner(), workspace_id, session_id, path).await?;
    if !is_execution_target(&target) {
        return Err("path_denied: 実行対象外です".to_owned());
    }
    let parent = target
        .parent()
        .ok_or("path_denied: 作業フォルダがありません")?
        .to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let window = webview.window();
    window
        .dialog()
        .message(format!(
            "実行対象パス / File to run\n{}\n\n作業フォルダ / Working directory\n{}",
            target.display(),
            parent.display()
        ))
        .parent(&window)
        .title("このファイルを実行しますか？ / Run this file?")
        .buttons(MessageDialogButtons::OkCancelCustom(
            "実行 / Run".into(),
            "キャンセル / Cancel".into(),
        ))
        .show(move |approved| {
            let _ = tx.send(approved);
        });
    let approved = rx.await.map_err(|err| err.to_string())?;
    tokio::task::spawn_blocking(move || {
        let Some(mut command) = confirmed_command(&target, approved)? else {
            return Ok(());
        };
        let mut child = command
            .current_dir(parent)
            .spawn()
            .map_err(|err| err.to_string())?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
}

fn confirmed_command(target: &Path, approved: bool) -> Result<Option<Command>, String> {
    if !approved {
        return Ok(None);
    }
    if resolve_canonical_local_target(target)? != target || !is_execution_target(target) {
        return Err("path_denied: 実行対象が変更されました".to_owned());
    }
    let ext = target
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    execution_command(target, &ext).map(Some)
}

#[cfg(windows)]
fn execution_command(path: &Path, ext: &str) -> Result<Command, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x10;

    let mut command = if ext == "ps1" {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut ps = Command::new(
            PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
        );
        ps.args(["-NoLogo", "-NoProfile", "-File"]).arg(path);
        ps
    } else {
        Command::new(path)
    };
    if ext != "exe" {
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn execution_command(path: &Path, ext: &str) -> Result<Command, String> {
    if ext == "app" {
        let mut command = Command::new("/usr/bin/open");
        command.arg(path);
        return Ok(command);
    }
    // パスは AppleScript のソースに埋め込まず、Terminal に渡す時点で個別に引用する。
    const SCRIPT: &str = r#"on run argv
    set folderPath to quoted form of (item 1 of argv)
    set filePath to quoted form of (item 2 of argv)
    tell application "Terminal"
        do script ("cd " & folderPath & " && " & filePath)
        activate
    end tell
end run"#;
    let mut command = Command::new("/usr/bin/osascript");
    command
        .args(["-e", SCRIPT])
        .arg(path.parent().ok_or("作業フォルダがありません")?)
        .arg(path);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn execution_command(path: &Path, ext: &str) -> Result<Command, String> {
    if ext == "appimage" {
        return Ok(Command::new(path));
    }
    for (name, flag) in [
        ("x-terminal-emulator", "-e"),
        ("gnome-terminal", "--"),
        ("konsole", "-e"),
        ("xfce4-terminal", "-x"),
        ("xterm", "-e"),
    ] {
        if let Some(bin) = find_unix_executable_in_path(&[name]).filter(|p| p.is_absolute()) {
            let mut command = Command::new(bin);
            command.arg(flag).arg(format!("/bin/{ext}")).arg(path);
            return Ok(command);
        }
    }
    Err("端末エミュレータが見つかりません".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_requires_approval_and_rechecks_target() {
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) {
            "run.ps1"
        } else if cfg!(target_os = "macos") {
            "run.sh"
        } else {
            "run.AppImage"
        };
        let path = dir.path().join(name);
        fs::write(&path, []).unwrap();
        let target = resolve_canonical_local_target(&path).unwrap();
        assert!(confirmed_command(&target, false).unwrap().is_none());
        assert!(confirmed_command(&target, true).unwrap().is_some());
        fs::remove_file(&path).unwrap();
        assert!(confirmed_command(&target, true).is_err());
    }
}

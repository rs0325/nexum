#![forbid(unsafe_code)]
//! 外部エディタ検出・起動、エクスプローラー表示、外部 URL およびローカル HTML 起動コマンド。
//!
//! すべての外部起動はシェル（`cmd.exe` / `powershell` / `sh`）を一切経由せず、
//! 厳格なホワイトリスト・パス境界検証・URL スキーム検証を通過した対象のみを直接起動する。

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};

use nexum_contracts::{
    ExecutionTarget, SessionListParams, SessionListResult, WorkspaceListResult, WorktreeListParams,
    WorktreeListResult,
};
use nexum_core::security::{
    is_verified_git_worktree, path_is_within, paths_equal, strip_windows_verbatim_prefix,
};
use serde::{Deserialize, Serialize};
use tauri::{State, Webview};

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

/// `\\?\C:\...` 形式の正規ローカルドライブ verbatim プレフィックスを剥がした本体を返す。
fn strip_verbatim_disk_prefix(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix(r"\\?\")?;
    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        Some(rest)
    } else {
        None
    }
}

fn is_symlink_or_reparse_point(sym_meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        sym_meta.file_type().is_symlink()
            || (sym_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    #[cfg(not(windows))]
    {
        sym_meta.file_type().is_symlink()
    }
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
            Component::ParentDir => {
                return Err("path_denied: parent directory traversal ('..') is denied".to_owned());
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

    // 非 Windows 環境でもバックスラッシュ区切りの `..` および予約デバイス名（例: `C:\tmp\CON`）を一貫拒否する。
    for seg in raw.split(['/', '\\']) {
        if seg == ".." {
            return Err("path_denied: parent directory traversal ('..') is denied".to_owned());
        }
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

/// `<data_dir>/<subdir_name>/<dir_name>` が親・対象ともに非 symlink 実体ディレクトリであり、
/// `<data_dir>` 配下の期待パスと一致する場合のみ正規化パスを返す。
fn resolve_verified_data_subdir(
    cleaned_data_dir: &Path,
    subdir_name: &str,
    dir_name: &str,
) -> Option<PathBuf> {
    let parent_dir = cleaned_data_dir.join(subdir_name);
    let parent_meta = fs::symlink_metadata(&parent_dir).ok()?;
    if is_symlink_or_reparse_point(&parent_meta) || !parent_meta.is_dir() {
        return None;
    }
    let canon_parent = fs::canonicalize(&parent_dir).ok()?;
    let cleaned_parent = validate_resolved_path(&canon_parent).ok()?;
    if !paths_equal(&cleaned_parent, &parent_dir) {
        return None;
    }

    let candidate = cleaned_parent.join(dir_name);
    let cand_meta = fs::symlink_metadata(&candidate).ok()?;
    if is_symlink_or_reparse_point(&cand_meta) || !cand_meta.is_dir() {
        return None;
    }
    let canon_cand = fs::canonicalize(&candidate).ok()?;
    let cleaned_cand = validate_resolved_path(&canon_cand).ok()?;
    if !paths_equal(&cleaned_cand, &candidate) {
        return None;
    }
    Some(cleaned_cand)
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

/// ワークスペース境界検証の拡張スコープ（外部 Git Worktree・Scratch WS・セッション添付/スクラッチ対応）。
pub struct WorkspacePathScope<'a> {
    pub workspace_id: &'a str,
    pub workspace_root: &'a Path,
    pub is_scratch_workspace: bool,
    pub session_id: Option<&'a str>,
    pub session_working_dir: Option<&'a Path>,
    pub registered_worktrees: &'a [PathBuf],
    pub data_dir: &'a Path,
}

/// 登録済みワークスペース境界・外部 Git Worktree・Scratch ワークスペース・
/// セッション添付/スクラッチ領域を厳格検証し、symlink 解決済みの安全な実体パスを返す。
pub fn resolve_and_validate_workspace_path_with_scope(
    raw_path: &str,
    scope: &WorkspacePathScope<'_>,
) -> Result<PathBuf, String> {
    validate_scope_id(scope.workspace_id, "workspaceId")?;
    if let Some(sid) = scope.session_id {
        validate_scope_id(sid, "sessionId")?;
    }
    let raw_path = validate_raw_path(raw_path)?;

    // data_dir の正規化に失敗した場合はフェイルクローズで拒否する。
    let canonical_data_dir = fs::canonicalize(scope.data_dir)
        .map_err(|err| format!("path_denied: nexum data directory cannot be resolved: {err}"))?;
    let cleaned_data_dir = validate_resolved_path(&canonical_data_dir)?;

    let canonical_ws_root = fs::canonicalize(scope.workspace_root)
        .map_err(|err| format!("not_found: workspace root path cannot be resolved: {err}"))?;
    let cleaned_ws_root = validate_resolved_path(&canonical_ws_root)?;
    let ws_meta = fs::metadata(&cleaned_ws_root)
        .map_err(|err| format!("not_found: failed to inspect workspace root metadata: {err}"))?;
    if !ws_meta.is_dir() {
        return Err("path_denied: workspace root path is not a directory".to_owned());
    }

    // Scratch ワークスペースは <data_dir>/scratch-workspace の非 symlink 実体一致時のみ例外許可
    let allowed_scratch_ws_root = if scope.is_scratch_workspace {
        let expected_scratch_ws = cleaned_data_dir.join("scratch-workspace");
        fs::symlink_metadata(&expected_scratch_ws)
            .ok()
            .filter(|meta| !is_symlink_or_reparse_point(meta) && meta.is_dir())
            .and_then(|_| fs::canonicalize(&expected_scratch_ws).ok())
            .and_then(|canon| validate_resolved_path(&canon).ok())
            .filter(|cleaned| paths_equal(&cleaned_ws_root, cleaned))
    } else {
        None
    };

    let allowed_worktree_root =
        resolve_verified_data_subdir(&cleaned_data_dir, "worktrees", scope.workspace_id);

    // 登録済み外部 Git Worktree を双方向 .git 所属検証付きで正規化。
    // 無関係な外部ディレクトリや <data_dir> 配下（自 WS 管理 Worktree を除く）を指す細工は除外
    let allowed_registered_worktrees: Vec<PathBuf> = scope
        .registered_worktrees
        .iter()
        .filter_map(|wt_path| {
            if !is_verified_git_worktree(wt_path, &cleaned_ws_root) {
                return None;
            }
            let canon = fs::canonicalize(wt_path).ok()?;
            let cleaned = validate_resolved_path(&canon).ok()?;
            if !fs::metadata(&cleaned).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            let in_data_dir = path_is_within(&cleaned, &cleaned_data_dir);
            let in_own_wt = allowed_worktree_root
                .as_deref()
                .is_some_and(|own| path_is_within(&cleaned, own));
            if in_data_dir && !in_own_wt {
                return None;
            }
            Some(cleaned)
        })
        .collect();

    let (allowed_att_root, allowed_scratch_root) = if let Some(sid) = scope.session_id {
        let att = resolve_verified_data_subdir(&cleaned_data_dir, "attachments", sid);
        let scratch_name = sanitize_scratch_component(sid);
        let scratch = resolve_verified_data_subdir(&cleaned_data_dir, "scratch", &scratch_name);
        (att, scratch)
    } else {
        (None, None)
    };

    let is_in_allowed_boundary = |candidate: &Path| -> Result<(), String> {
        let in_own_worktree = allowed_worktree_root
            .as_deref()
            .is_some_and(|wt_root| path_is_within(candidate, wt_root));
        let in_session_attachments = allowed_att_root
            .as_deref()
            .is_some_and(|att_root| path_is_within(candidate, att_root));
        let in_session_scratch = allowed_scratch_root
            .as_deref()
            .is_some_and(|scratch_root| path_is_within(candidate, scratch_root));
        let in_scratch_workspace = allowed_scratch_ws_root
            .as_deref()
            .is_some_and(|scratch_ws| path_is_within(candidate, scratch_ws));

        if path_is_within(candidate, &cleaned_data_dir)
            && !in_own_worktree
            && !in_session_attachments
            && !in_session_scratch
            && !in_scratch_workspace
        {
            return Err(
                "path_denied: access to paths inside nexum data directory is denied".to_owned(),
            );
        }

        let in_workspace = path_is_within(candidate, &cleaned_ws_root);
        let in_registered_worktree = allowed_registered_worktrees
            .iter()
            .any(|wt_root| path_is_within(candidate, wt_root));

        if !in_workspace
            && !in_own_worktree
            && !in_registered_worktree
            && !in_session_attachments
            && !in_session_scratch
        {
            return Err(
                "path_denied: target path is outside registered workspace boundary".to_owned(),
            );
        }
        Ok(())
    };

    // session_working_dir が指定された場合は、許可境界内に正規化される正当なディレクトリであることを事前検証する。
    let validated_session_dir = if let Some(swd) = scope.session_working_dir {
        let swd_str = swd.to_str().ok_or_else(|| {
            "path_denied: session working directory contains invalid UTF-8".to_owned()
        })?;
        validate_raw_path(swd_str)?;
        let canonical_swd = fs::canonicalize(swd).map_err(|err| {
            format!("not_found: session working directory cannot be resolved: {err}")
        })?;
        let cleaned_swd = validate_resolved_path(&canonical_swd)?;
        let swd_meta = fs::metadata(&cleaned_swd).map_err(|err| {
            format!("not_found: failed to inspect session working directory: {err}")
        })?;
        if !swd_meta.is_dir() {
            return Err("path_denied: session working directory is not a directory".to_owned());
        }
        is_in_allowed_boundary(&cleaned_swd).map_err(|_| {
            "path_denied: session working directory is outside workspace boundary".to_owned()
        })?;
        Some(cleaned_swd)
    } else {
        None
    };

    let candidate = {
        let p = Path::new(raw_path);
        if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(ref base) = validated_session_dir {
            let via_session = base.join(p);
            if fs::symlink_metadata(&via_session).is_ok() {
                via_session
            } else if let Some(ref scratch_root) = allowed_scratch_root
                && let Some(via_scratch) = resolve_relative_scratch_candidate(p, scratch_root)
                && fs::symlink_metadata(&via_scratch).is_ok()
            {
                via_scratch
            } else {
                cleaned_ws_root.join(p)
            }
        } else if let Some(ref scratch_root) = allowed_scratch_root
            && let Some(via_scratch) = resolve_relative_scratch_candidate(p, scratch_root)
            && fs::symlink_metadata(&via_scratch).is_ok()
        {
            via_scratch
        } else {
            cleaned_ws_root.join(p)
        }
    };

    let canonical_target = fs::canonicalize(&candidate).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => {
            format!("not_found: target path does not exist or cannot be resolved: {err}")
        }
        io::ErrorKind::PermissionDenied => {
            format!("permission_denied: target path cannot be accessed: {err}")
        }
        _ => format!("path_denied: target path cannot be resolved: {err}"),
    })?;
    let cleaned_target = validate_resolved_path(&canonical_target)?;

    is_in_allowed_boundary(&cleaned_target)?;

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

/// 登録済みワークスペース境界・セッション作業ディレクトリ・管理 Worktree 境界を厳格検証し、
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

/// 検証済み URL（`http:`/`https:` またはローカル `.html` の `file:`）をシェル非経由で既定ブラウザ起動する。
fn launch_default_browser(validated_url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        // `cmd.exe` を一切経由せず `rundll32.exe url.dll,FileProtocolHandler <url>` を直接起動する。
        let mut cmd = Command::new(resolve_windows_system_exe("rundll32.exe"));
        cmd.arg("url.dll,FileProtocolHandler").arg(validated_url);
        spawn_detached(cmd)
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg(validated_url);
        spawn_detached(cmd)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(validated_url);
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
    is_scratch_workspace: bool,
    session_working_dir: Option<PathBuf>,
    registered_worktrees: Vec<PathBuf>,
}

/// 認証付きループバック RPC で `workspace_id`（および指定時 `session_id`）の実在・所属を検証し、
/// 登録済み `workspace.root_path`・`is_scratch_workspace`・`registered_worktrees`・`session.working_dir` を取得する。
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

    let registered_worktrees = if workspace.is_git_repo {
        let params = WorktreeListParams {
            workspace_id: workspace_id.to_owned(),
        };
        daemon::call_daemon_rpc::<_, WorktreeListResult>(&bootstrap, "worktree.list", Some(&params))
            .await
            .map(|res| {
                res.worktrees
                    .into_iter()
                    .map(|wt| PathBuf::from(wt.path))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let is_scratch_workspace = workspace.is_scratch_workspace();

    Ok(ResolvedWorkspaceScope {
        workspace_root: PathBuf::from(workspace.root_path),
        is_scratch_workspace,
        session_working_dir,
        registered_worktrees,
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

/// 境界検証通過後のファイル／ディレクトリを指定外部エディタでシェル非経由起動する Tauri コマンド。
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
    validate_raw_path(&path)?;

    let scope =
        resolve_workspace_scope(state.inner(), &workspace_id, session_id.as_deref()).await?;
    let data_dir = state.data_dir().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let cleaned = resolve_and_validate_workspace_path_with_scope(
            &path,
            &WorkspacePathScope {
                workspace_id: &workspace_id,
                workspace_root: &scope.workspace_root,
                is_scratch_workspace: scope.is_scratch_workspace,
                session_id: session_id.as_deref(),
                session_working_dir: scope.session_working_dir.as_deref(),
                registered_worktrees: &scope.registered_worktrees,
                data_dir: &data_dir,
            },
        )?;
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

/// 境界検証通過後のファイル／ディレクトリを OS のファイルマネージャーで表示する Tauri コマンド。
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
    validate_raw_path(&path)?;

    let scope =
        resolve_workspace_scope(state.inner(), &workspace_id, session_id.as_deref()).await?;
    let data_dir = state.data_dir().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let cleaned = resolve_and_validate_workspace_path_with_scope(
            &path,
            &WorkspacePathScope {
                workspace_id: &workspace_id,
                workspace_root: &scope.workspace_root,
                is_scratch_workspace: scope.is_scratch_workspace,
                session_id: session_id.as_deref(),
                session_working_dir: scope.session_working_dir.as_deref(),
                registered_worktrees: &scope.registered_worktrees,
                data_dir: &data_dir,
            },
        )?;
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
    tokio::task::spawn_blocking(move || launch_default_browser(&validated))
        .await
        .map_err(|err| format!("open external URL task failed: {err}"))?
}

/// 境界内の `.html` / `.htm` 通常ファイルのみを OS 既定ブラウザで起動する Tauri コマンド。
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
    validate_raw_path(&path)?;

    let scope =
        resolve_workspace_scope(state.inner(), &workspace_id, session_id.as_deref()).await?;
    let data_dir = state.data_dir().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let cleaned = validate_local_html_path_with_scope(
            &path,
            &WorkspacePathScope {
                workspace_id: &workspace_id,
                workspace_root: &scope.workspace_root,
                is_scratch_workspace: scope.is_scratch_workspace,
                session_id: session_id.as_deref(),
                session_working_dir: scope.session_working_dir.as_deref(),
                registered_worktrees: &scope.registered_worktrees,
                data_dir: &data_dir,
            },
        )?;
        let file_url = tauri::Url::from_file_path(&cleaned).map_err(|()| {
            "path_denied: failed to convert local HTML path to file URL".to_owned()
        })?;
        launch_default_browser(file_url.as_str())
    })
    .await
    .map_err(|err| format!("open local HTML task failed: {err}"))?
}

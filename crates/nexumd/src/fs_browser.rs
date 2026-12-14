#![forbid(unsafe_code)]
//! `fs.browse_local` 読み取り専用ローカルファイルシステム参照 RPC ハンドラ。
//!
//! Web ブラウザ直アクセス／リモート PWA 向けのパス選択フォールバック用。
//! ファイル内容は一切読み取らず、ディレクトリ／ファイルの最小メタデータのみを
//! `spawn_blocking` + タイムアウト保護付きで返却する。

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use nexum_contracts::{
    ErrorCode, ExecutionTarget, FsBrowseEntry, FsBrowseEntryKind, FsBrowseLocalParams,
    FsBrowseLocalResult, FsPreviewImageParams, FsPreviewImageResult, FsQuickRoot, FsQuickRootKind,
    rpc_methods,
};
use nexum_core::security::strip_windows_verbatim_prefix;
use serde_json::Value;

use crate::AppState;
use crate::auth::AuthContext;
use crate::orchestrator::path_is_within;
use crate::rpc::RpcError;

const DEFAULT_BROWSE_LIMIT: u32 = 500;
const MIN_BROWSE_LIMIT: u32 = 1;
const MAX_BROWSE_LIMIT: u32 = 1_000;
const MAX_SCAN_ENTRIES: usize = 10_000;
const BROWSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PREVIEW_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// ローカルファイルシステム参照系 RPC メソッドをディスパッチする。
pub(crate) async fn try_dispatch_fs_browser_method(
    state: &Arc<AppState>,
    _auth_ctx: &AuthContext,
    method: &str,
    params: Option<Value>,
) -> Option<Result<Value, RpcError>> {
    match method {
        rpc_methods::FS_BROWSE_LOCAL => Some(match parse_optional_params(params) {
            Ok(p) => handle_fs_browse_local(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::FS_PREVIEW_IMAGE => Some(match parse_preview_image_params(params) {
            Ok(p) => handle_fs_preview_image(state, p).await,
            Err(err) => Err(err),
        }),
        _ => None,
    }
}

fn parse_optional_params(params: Option<Value>) -> Result<FsBrowseLocalParams, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(FsBrowseLocalParams::default()),
        Some(value) => serde_json::from_value(value).map_err(|err| {
            RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}"))
        }),
    }
}

fn parse_preview_image_params(params: Option<Value>) -> Result<FsPreviewImageParams, RpcError> {
    let value = params
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing required params object"))?;
    serde_json::from_value(value)
        .map_err(|err| RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}")))
}

async fn handle_fs_browse_local(
    state: &Arc<AppState>,
    params: FsBrowseLocalParams,
) -> Result<Value, RpcError> {
    // I/O を発行する前にパス文字列のセキュリティ検証を完了させる。
    if let Some(raw_path) = params.path.as_deref() {
        validate_raw_browse_path(raw_path)?;
    }

    let workspace_roots: Vec<(String, String)> = state
        .storage
        .list_workspaces()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|ws| (ws.name, ws.root_path))
        .collect();

    let limit = params
        .limit
        .unwrap_or(DEFAULT_BROWSE_LIMIT)
        .clamp(MIN_BROWSE_LIMIT, MAX_BROWSE_LIMIT) as usize;

    let normalized_extensions: HashSet<String> = params
        .extensions
        .iter()
        .filter_map(|ext| {
            let trimmed = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
        .collect();

    let raw_path_owned = params.path;
    let include_files = params.include_files;
    let include_hidden = params.include_hidden;

    let join_fut = tokio::task::spawn_blocking(move || {
        browse_local_blocking(
            raw_path_owned.as_deref(),
            include_files,
            include_hidden,
            &normalized_extensions,
            limit,
            &workspace_roots,
        )
    });

    let result = tokio::time::timeout(BROWSE_TIMEOUT, join_fut)
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorCode::InternalError,
                "fs.browse_local timed out while scanning directory",
            )
        })?
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("fs.browse_local worker failed: {err}"),
            )
        })??;

    serde_json::to_value(result).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize fs.browse_local result: {err}"),
        )
    })
}

/// I/O 発行前のパス検証（NUL・制御文字・Windows UNC・デバイス名前空間・予約デバイス名を拒否）。
pub(crate) fn validate_raw_browse_path(raw: &str) -> Result<(), RpcError> {
    if raw.bytes().any(|b| b == 0) || raw.chars().any(|c| c.is_control()) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "path must not contain NUL or control characters",
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    // Windows UNC ネットワークパスおよびデバイス名前空間（3OS 共通で拒否）
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "UNC network paths and device namespaces are not allowed",
        ));
    }

    // Path::components によるプレフィックス検査（Windows 固有プレフィックスも二重防御）
    for comp in Path::new(trimmed).components() {
        if let Component::Prefix(prefix_comp) = comp {
            match prefix_comp.kind() {
                Prefix::UNC(_, _)
                | Prefix::VerbatimUNC(_, _)
                | Prefix::DeviceNS(_)
                | Prefix::Verbatim(_)
                | Prefix::VerbatimDisk(_) => {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "UNC network paths and device namespaces are not allowed",
                    ));
                }
                Prefix::Disk(_) => {}
            }
        }
    }

    // 各パスセグメントの Windows 予約デバイス名を拒否
    for segment in trimmed.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            continue;
        }
        // ドライブ指定子（例: `C:`）は許可
        let bytes = segment.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            continue;
        }
        if is_windows_reserved_device_name(segment) {
            return Err(RpcError::new(
                ErrorCode::PathDenied,
                format!("reserved device name is not allowed: {segment}"),
            ));
        }
    }

    Ok(())
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment
        .split(['.', ':'])
        .next()
        .unwrap_or(segment)
        .trim_end_matches(' ');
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

fn default_fallback_root() -> Option<PathBuf> {
    if let Some(home) = resolve_home_dir() {
        return Some(home);
    }

    #[cfg(windows)]
    {
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:\\", letter as char);
            let p = PathBuf::from(&drive);
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        let root = PathBuf::from("/");
        if root.is_dir() { Some(root) } else { None }
    }
}

fn expand_tilde_path(raw: &str) -> Result<PathBuf, RpcError> {
    if raw == "~" {
        return resolve_home_dir().ok_or_else(|| {
            RpcError::new(ErrorCode::NotFound, "home directory could not be resolved")
        });
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix(r"~\")) {
        let home = resolve_home_dir().ok_or_else(|| {
            RpcError::new(ErrorCode::NotFound, "home directory could not be resolved")
        })?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn resolve_target_directory(raw_path: Option<&str>) -> Result<PathBuf, RpcError> {
    let trimmed = raw_path.map(str::trim).filter(|s| !s.is_empty());
    let candidate = match trimmed {
        None => default_fallback_root().ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                "could not resolve default browse directory",
            )
        })?,
        Some(raw) => expand_tilde_path(raw)?,
    };

    let target_dir = match fs::metadata(&candidate) {
        Ok(meta) if meta.is_dir() => candidate,
        Ok(meta) if meta.is_file() => candidate
            .parent()
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::NotFound,
                    format!(
                        "parent directory not found for file: {}",
                        candidate.to_string_lossy()
                    ),
                )
            })?,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return Err(map_fs_error(&candidate, err));
        }
        _ => candidate
            .ancestors()
            .skip(1)
            .find(|anc| !anc.as_os_str().is_empty() && anc.is_dir())
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::NotFound,
                    format!("directory not found: {}", candidate.to_string_lossy()),
                )
            })?,
    };

    let canonical = fs::canonicalize(&target_dir).map_err(|err| map_fs_error(&target_dir, err))?;
    Ok(strip_windows_verbatim_prefix(canonical))
}

fn map_fs_error(path: &Path, err: io::Error) -> RpcError {
    match err.kind() {
        io::ErrorKind::PermissionDenied => RpcError::new(
            ErrorCode::PermissionDenied,
            format!("permission denied: {}", path.to_string_lossy()),
        ),
        io::ErrorKind::NotFound => RpcError::new(
            ErrorCode::NotFound,
            format!("directory not found: {}", path.to_string_lossy()),
        ),
        _ => RpcError::new(
            ErrorCode::InternalError,
            format!("filesystem error on {}: {err}", path.to_string_lossy()),
        ),
    }
}

fn is_hidden_entry(name: &str, sym_meta: &fs::Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        (sym_meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0
    }

    #[cfg(not(windows))]
    {
        let _ = sym_meta;
        false
    }
}

fn collect_quick_roots(workspace_roots: &[(String, String)]) -> Vec<FsQuickRoot> {
    let mut roots = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_unique = |label: String, path: String, kind: FsQuickRootKind| {
        #[cfg(windows)]
        let key = path.to_ascii_lowercase();
        #[cfg(not(windows))]
        let key = path.clone();

        if seen.insert(key) {
            roots.push(FsQuickRoot { label, path, kind });
        }
    };

    if let Some(home) = resolve_home_dir() {
        let canonical = fs::canonicalize(&home).unwrap_or(home);
        let clean = strip_windows_verbatim_prefix(canonical)
            .to_string_lossy()
            .into_owned();
        push_unique("Home".to_owned(), clean, FsQuickRootKind::Home);
    }

    for (ws_name, ws_root) in workspace_roots {
        let p = Path::new(ws_root);
        if p.is_dir() {
            let canonical = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let clean = strip_windows_verbatim_prefix(canonical)
                .to_string_lossy()
                .into_owned();
            push_unique(ws_name.clone(), clean, FsQuickRootKind::Root);
        }
    }

    #[cfg(windows)]
    {
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:\\", letter as char);
            if Path::new(&drive).exists() {
                push_unique(drive.clone(), drive, FsQuickRootKind::Drive);
            }
        }
    }

    #[cfg(not(windows))]
    {
        if Path::new("/").is_dir() {
            push_unique("/".to_owned(), "/".to_owned(), FsQuickRootKind::Root);
        }
    }

    roots
}

fn browse_local_blocking(
    raw_path: Option<&str>,
    include_files: bool,
    include_hidden: bool,
    normalized_extensions: &HashSet<String>,
    limit: usize,
    workspace_roots: &[(String, String)],
) -> Result<FsBrowseLocalResult, RpcError> {
    let current_dir = resolve_target_directory(raw_path)?;
    let parent_path = current_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| {
            strip_windows_verbatim_prefix(p.to_path_buf())
                .to_string_lossy()
                .into_owned()
        });

    let read_dir = fs::read_dir(&current_dir).map_err(|err| map_fs_error(&current_dir, err))?;

    let mut entries: Vec<FsBrowseEntry> = Vec::new();
    let mut scan_truncated = false;

    for (scanned, dir_entry_res) in read_dir.enumerate() {
        if scanned >= MAX_SCAN_ENTRIES {
            scan_truncated = true;
            break;
        }

        let Ok(dir_entry) = dir_entry_res else {
            continue;
        };
        let entry_path = dir_entry.path();
        let name = dir_entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }

        let Ok(sym_meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        let is_symlink = sym_meta.file_type().is_symlink();
        let is_hidden = is_hidden_entry(&name, &sym_meta);

        if !include_hidden && is_hidden {
            continue;
        }

        let kind = if is_symlink {
            match fs::metadata(&entry_path) {
                Ok(target_meta) if target_meta.is_dir() => FsBrowseEntryKind::Directory,
                Ok(target_meta) if target_meta.is_file() => FsBrowseEntryKind::File,
                _ => continue,
            }
        } else if sym_meta.is_dir() {
            FsBrowseEntryKind::Directory
        } else if sym_meta.is_file() {
            FsBrowseEntryKind::File
        } else {
            continue;
        };

        if kind == FsBrowseEntryKind::File {
            if !include_files {
                continue;
            }
            if !normalized_extensions.is_empty() {
                let matched_ext = entry_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .is_some_and(|ext| normalized_extensions.contains(&ext));
                if !matched_ext {
                    continue;
                }
            }
        }

        let clean_path = strip_windows_verbatim_prefix(entry_path)
            .to_string_lossy()
            .into_owned();

        entries.push(FsBrowseEntry {
            name,
            path: clean_path,
            kind,
            is_hidden,
            is_symlink,
        });
    }

    entries.sort_by(|a, b| {
        let kind_rank = |k: FsBrowseEntryKind| match k {
            FsBrowseEntryKind::Directory => 0u8,
            FsBrowseEntryKind::File => 1u8,
        };
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut truncated = scan_truncated;
    if entries.len() > limit {
        entries.truncate(limit);
        truncated = true;
    }

    let quick_roots = collect_quick_roots(workspace_roots);

    Ok(FsBrowseLocalResult {
        current_path: current_dir.to_string_lossy().into_owned(),
        parent_path,
        entries,
        truncated,
        quick_roots,
    })
}

// =========================================================================
// `fs.preview_image` — 5 層防御付き境界閉じ込めローカル画像プレビュー
// =========================================================================

async fn handle_fs_preview_image(
    state: &Arc<AppState>,
    params: FsPreviewImageParams,
) -> Result<Value, RpcError> {
    let workspace_id = params.workspace_id.trim();
    if workspace_id.is_empty() || workspace_id.chars().any(char::is_control) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "workspace_id must be a non-empty string without control characters",
        ));
    }

    let session_id = match params.session_id.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().any(char::is_control) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "session_id must not contain control characters",
                ));
            } else {
                Some(trimmed.to_owned())
            }
        }
    };

    // 第 1 層: I/O 発行前に生パス・file:// リモートホスト・UNC・予約デバイス名を厳格遮断
    let parsed_path = normalize_preview_input_path(&params.path)?;

    let workspace = state
        .storage
        .get_workspace(workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {workspace_id}"),
            )
        })?;

    let mut session_working_dir: Option<PathBuf> = None;
    let mut session_attachments_dir: Option<PathBuf> = None;

    if let Some(sid) = session_id.as_deref() {
        let (session, target, _) =
            state
                .storage
                .get_session_target(sid)
                .await?
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::NotFound, format!("session not found: {sid}"))
                })?;
        if session.workspace_id != workspace.workspace_id {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "session does not belong to the specified workspace",
            ));
        }
        if let ExecutionTarget::Local { working_dir } = target {
            session_working_dir = Some(PathBuf::from(working_dir));
        }
        session_attachments_dir = Some(state.data_dir.join("attachments").join(sid));
    }

    let workspace_root = PathBuf::from(workspace.root_path);
    let managed_worktrees_root = state.worktrees_root().join(&workspace.workspace_id);
    let data_dir = state.data_dir.clone();

    let join_fut = tokio::task::spawn_blocking(move || {
        preview_image_blocking(
            &parsed_path,
            &workspace_root,
            &managed_worktrees_root,
            session_working_dir.as_deref(),
            session_attachments_dir.as_deref(),
            &data_dir,
        )
    });

    let result = tokio::time::timeout(BROWSE_TIMEOUT, join_fut)
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorCode::InternalError,
                "fs.preview_image timed out while reading image",
            )
        })?
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("fs.preview_image worker failed: {err}"),
            )
        })??;

    serde_json::to_value(result).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize fs.preview_image result: {err}"),
        )
    })
}

fn has_non_drive_url_scheme(raw: &str) -> bool {
    let Some(colon_idx) = raw.find(':') else {
        return false;
    };
    // Windows ドライブレター（例: `C:\...` / `C:/...`）はスキームではない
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

fn validate_preview_raw_path(raw: &str) -> Result<(), RpcError> {
    validate_raw_browse_path(raw).map_err(|err| {
        if err.code == ErrorCode::PathDenied {
            RpcError::new(ErrorCode::PermissionDenied, err.message)
        } else {
            err
        }
    })?;

    // Windows NTFS ADS（非ドライブセグメントの `:` 含有）を第 1 層で明示拒否
    let trimmed = raw.trim();
    for (idx, segment) in trimmed.split(['/', '\\']).enumerate() {
        if segment.is_empty() {
            continue;
        }
        let bytes = segment.as_bytes();
        let is_leading_drive =
            idx == 0 && bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if !is_leading_drive && segment.contains(':') {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "NTFS alternate data streams and colons in path segments are not allowed",
            ));
        }
    }

    Ok(())
}

fn reject_disallowed_file_url_encodings(raw_url: &str) -> Result<(), RpcError> {
    let lower = raw_url.to_ascii_lowercase();
    if lower.contains("%00") {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "file:// URL must not contain percent-encoded NUL bytes",
        ));
    }
    if lower.contains("%2e%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            "percent-encoded traversal or path separators are not allowed in file:// URLs",
        ));
    }
    Ok(())
}

fn normalize_preview_input_path(raw: &str) -> Result<PathBuf, RpcError> {
    if raw.bytes().any(|b| b == 0) || raw.chars().any(char::is_control) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "path must not contain NUL or control characters",
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "path must not be empty",
        ));
    }

    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("file:") {
        reject_disallowed_file_url_encodings(trimmed)?;
        let parsed_url = url::Url::parse(trimmed).map_err(|err| {
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("invalid file:// URL: {err}"),
            )
        })?;
        if let Some(host) = parsed_url.host_str()
            && !host.is_empty()
            && !host.eq_ignore_ascii_case("localhost")
        {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "remote file:// hosts are not allowed",
            ));
        }
        let local_path = parsed_url.to_file_path().map_err(|()| {
            RpcError::new(
                ErrorCode::InvalidParams,
                "file:// URL could not be converted to a local file path",
            )
        })?;
        let local_str = local_path.to_string_lossy();
        validate_preview_raw_path(&local_str)?;
        return Ok(local_path);
    }

    if has_non_drive_url_scheme(trimmed) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "only local file paths and local file:// URLs are supported",
        ));
    }

    validate_preview_raw_path(trimmed)?;
    Ok(PathBuf::from(trimmed))
}

fn detect_raster_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn extension_matches_mime(path: &Path, mime: &str) -> bool {
    let Some(ext_os) = path.extension() else {
        return true;
    };
    let Some(ext) = ext_os.to_str() else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    match mime {
        "image/png" => lower == "png",
        "image/jpeg" => lower == "jpg" || lower == "jpeg",
        "image/gif" => lower == "gif",
        "image/webp" => lower == "webp",
        _ => false,
    }
}

fn map_preview_file_error(path: &Path, err: io::Error) -> RpcError {
    let display_path = strip_windows_verbatim_prefix(path.to_path_buf());
    match err.kind() {
        io::ErrorKind::PermissionDenied => RpcError::new(
            ErrorCode::PermissionDenied,
            format!("permission denied: {}", display_path.to_string_lossy()),
        ),
        io::ErrorKind::NotFound => RpcError::new(
            ErrorCode::NotFound,
            format!("file not found: {}", display_path.to_string_lossy()),
        ),
        _ => RpcError::new(
            ErrorCode::InternalError,
            format!(
                "filesystem error on {}: {err}",
                display_path.to_string_lossy()
            ),
        ),
    }
}

fn preview_image_blocking(
    input_path: &Path,
    workspace_root: &Path,
    managed_worktrees_root: &Path,
    session_working_dir: Option<&Path>,
    session_attachments_dir: Option<&Path>,
    data_dir: &Path,
) -> Result<FsPreviewImageResult, RpcError> {
    let canonical_ws_root = fs::canonicalize(workspace_root).map_err(|err| {
        RpcError::new(
            ErrorCode::NotFound,
            format!("workspace root could not be resolved: {err}"),
        )
    })?;
    let canonical_wt_root = fs::canonicalize(managed_worktrees_root).ok();
    let canonical_att_root = session_attachments_dir.and_then(|p| fs::canonicalize(p).ok());
    let canonical_data_dir = fs::canonicalize(data_dir).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("daemon data directory could not be resolved: {err}"),
        )
    })?;

    let candidate = if input_path.is_relative() {
        if let Some(swd) = session_working_dir {
            let via_session = swd.join(input_path);
            if fs::symlink_metadata(&via_session).is_ok() {
                via_session
            } else {
                canonical_ws_root.join(input_path)
            }
        } else {
            canonical_ws_root.join(input_path)
        }
    } else {
        input_path.to_path_buf()
    };

    // 第 2 層: canonicalize 後の実体パスで境界閉じ込め & <data_dir> 秘密ファイル遮断を検証
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|err| map_preview_file_error(&candidate, err))?;

    let in_managed_worktree = canonical_wt_root
        .as_deref()
        .is_some_and(|root| path_is_within(&canonical_target, root));
    let in_session_attachments = canonical_att_root
        .as_deref()
        .is_some_and(|root| path_is_within(&canonical_target, root));

    // <data_dir> 配下は管理 Worktree と当該セッション添付領域以外を無条件拒否
    if path_is_within(&canonical_target, &canonical_data_dir)
        && !in_managed_worktree
        && !in_session_attachments
    {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            "access to daemon data directory is denied",
        ));
    }

    let in_workspace = path_is_within(&canonical_target, &canonical_ws_root);
    if !in_workspace && !in_managed_worktree && !in_session_attachments {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            "image path is outside allowed workspace boundary",
        ));
    }

    let meta = fs::metadata(&canonical_target)
        .map_err(|err| map_preview_file_error(&canonical_target, err))?;
    if !meta.is_file() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "image preview target must be a regular file",
        ));
    }

    // 第 3 層: 最大 8 MiB 上限チェック + File::open 後のメタデータ再検証 + Read::take による TOCTOU 防御
    if meta.len() > MAX_PREVIEW_IMAGE_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("image file exceeds maximum allowed size of {MAX_PREVIEW_IMAGE_BYTES} bytes"),
        ));
    }

    let file = fs::File::open(&canonical_target)
        .map_err(|err| map_preview_file_error(&canonical_target, err))?;
    let file_meta = file
        .metadata()
        .map_err(|err| map_preview_file_error(&canonical_target, err))?;
    if !file_meta.is_file() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "image preview target must be a regular file",
        ));
    }
    if file_meta.len() > MAX_PREVIEW_IMAGE_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("image file exceeds maximum allowed size of {MAX_PREVIEW_IMAGE_BYTES} bytes"),
        ));
    }
    let mut bytes =
        Vec::with_capacity(usize::try_from(file_meta.len()).unwrap_or(0).min(64 * 1024));
    file.take(MAX_PREVIEW_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| map_preview_file_error(&canonical_target, err))?;

    if bytes.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "image file is empty",
        ));
    }
    if bytes.len() as u64 > MAX_PREVIEW_IMAGE_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("image file exceeds maximum allowed size of {MAX_PREVIEW_IMAGE_BYTES} bytes"),
        ));
    }

    // 第 4 層: ラスタ 4 形式（PNG / JPEG / GIF / WebP）のマジックバイト厳格検証 & 拡張子整合性
    let Some(mime_type) = detect_raster_image_mime(&bytes) else {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "unsupported image format; only PNG, JPEG, GIF, and WebP raster images are allowed",
        ));
    };

    if !extension_matches_mime(&canonical_target, mime_type) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "image file extension does not match its detected binary signature",
        ));
    }

    let byte_length = bytes.len() as u64;
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);

    Ok(FsPreviewImageResult {
        mime_type: mime_type.to_owned(),
        byte_length,
        data_base64,
    })
}

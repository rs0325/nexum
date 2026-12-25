#![forbid(unsafe_code)]
//! `fs.browse_local` / `fs.preview_image` / `fs.read_file` / `fs.list_dir` RPC ハンドラ。
//!
//! 5 層防御境界検証（生パス検査・`<data_dir>` フェイルクローズ・許可ルート閉じ込め・
//! symlink 脱出除外・`File::open` 後メタデータ再検証＋有界読取＋`spawn_blocking` タイムアウト）
//! を共通ヘルパー化して提供する。

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use nexum_contracts::{
    ErrorCode, ExecutionTarget, FsBrowseEntry, FsBrowseEntryKind, FsBrowseLocalParams,
    FsBrowseLocalResult, FsFileContentKind, FsListDirEntry, FsListDirParams, FsListDirResult,
    FsPreviewImageParams, FsPreviewImageResult, FsQuickRoot, FsQuickRootKind, FsReadFileParams,
    FsReadFileResult, rpc_methods,
};
use nexum_core::security::{
    is_verified_git_worktree, path_is_within, paths_equal, strip_windows_verbatim_prefix,
};
use nexum_harness::context::ScratchOffloader;
use serde_json::Value;

use crate::AppState;
use crate::auth::AuthContext;
use crate::rpc::RpcError;

const DEFAULT_BROWSE_LIMIT: u32 = 500;
const MIN_BROWSE_LIMIT: u32 = 1;
const MAX_BROWSE_LIMIT: u32 = 1_000;
const MAX_SCAN_ENTRIES: usize = 10_000;
const BROWSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PREVIEW_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_READ_FILE_TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_READ_FILE_BINARY_BYTES: u64 = 16 * 1024 * 1024;
const MIN_READ_FILE_BYTES: u64 = 1;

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
        rpc_methods::FS_PREVIEW_IMAGE => Some(match parse_required_params(params) {
            Ok(p) => handle_fs_preview_image(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::FS_READ_FILE => Some(match parse_required_params(params) {
            Ok(p) => handle_fs_read_file(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::FS_LIST_DIR => Some(match parse_required_params(params) {
            Ok(p) => handle_fs_list_dir(state, p).await,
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

fn parse_required_params<T: serde::de::DeserializeOwned>(
    params: Option<Value>,
) -> Result<T, RpcError> {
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
// 共通 5 層防御境界ヘルパー（`fs.preview_image` / `fs.read_file` / `fs.list_dir`）
// =========================================================================

struct WorkspaceBoundaryInput {
    workspace_root: PathBuf,
    managed_worktrees_root: PathBuf,
    registered_worktrees: Vec<PathBuf>,
    is_scratch_workspace: bool,
    session_working_dir: Option<PathBuf>,
    session_attachments_dir: Option<PathBuf>,
    session_scratch_dir: Option<PathBuf>,
    data_dir: PathBuf,
}

struct ResolvedBoundaryRoots {
    canonical_ws_root: PathBuf,
    canonical_wt_root: Option<PathBuf>,
    canonical_registered_worktrees: Vec<PathBuf>,
    canonical_scratch_ws_root: Option<PathBuf>,
    canonical_session_wd: Option<PathBuf>,
    canonical_att_root: Option<PathBuf>,
    canonical_scratch_root: Option<PathBuf>,
    canonical_data_dir: PathBuf,
}

async fn resolve_workspace_boundary_input(
    state: &Arc<AppState>,
    raw_workspace_id: &str,
    raw_session_id: Option<&str>,
) -> Result<WorkspaceBoundaryInput, RpcError> {
    let workspace_id = raw_workspace_id.trim();
    if workspace_id.is_empty() || workspace_id.chars().any(char::is_control) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "workspace_id must be a non-empty string without control characters",
        ));
    }

    let session_id = match raw_session_id {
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
    let mut session_scratch_dir: Option<PathBuf> = None;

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
        session_scratch_dir = Some(ScratchOffloader::session_scratch_dir(&state.data_dir, sid));
    }

    let registered_worktrees = if workspace.is_git_repo {
        state
            .worktrees
            .list_worktrees(Path::new(&workspace.root_path))
            .await
            .map(|list| list.into_iter().map(|wt| PathBuf::from(wt.path)).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let is_scratch_workspace = workspace.is_scratch_workspace();

    Ok(WorkspaceBoundaryInput {
        workspace_root: PathBuf::from(workspace.root_path),
        managed_worktrees_root: state.worktrees_root().join(&workspace.workspace_id),
        registered_worktrees,
        is_scratch_workspace,
        session_working_dir,
        session_attachments_dir,
        session_scratch_dir,
        data_dir: state.data_dir.clone(),
    })
}

fn resolve_verified_data_subdir(
    canonical_data_dir: &Path,
    subdir_name: &str,
    child_path: &Path,
) -> Option<PathBuf> {
    let child_name = child_path.file_name()?;
    let parent = canonical_data_dir.join(subdir_name);
    let parent_meta = fs::symlink_metadata(&parent).ok()?;
    if is_symlink_or_reparse_point(&parent_meta) || !parent_meta.is_dir() {
        return None;
    }
    let canon_parent = fs::canonicalize(&parent).ok()?;
    if !paths_equal(&canon_parent, &parent) {
        return None;
    }

    let expected_child = canon_parent.join(child_name);
    let child_meta = fs::symlink_metadata(&expected_child).ok()?;
    if is_symlink_or_reparse_point(&child_meta) || !child_meta.is_dir() {
        return None;
    }
    let canon_child = fs::canonicalize(&expected_child).ok()?;
    if !paths_equal(&canon_child, &expected_child) {
        return None;
    }
    let raw_canon = fs::canonicalize(child_path).ok()?;
    if !paths_equal(&raw_canon, &canon_child) {
        return None;
    }
    Some(canon_child)
}

impl WorkspaceBoundaryInput {
    fn resolve_canonical(&self) -> Result<ResolvedBoundaryRoots, RpcError> {
        let canonical_ws_root = fs::canonicalize(&self.workspace_root).map_err(|err| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace root could not be resolved: {err}"),
            )
        })?;
        // 第 2 層: <data_dir> の正規化失敗時はフェイルクローズ
        let canonical_data_dir = fs::canonicalize(&self.data_dir).map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("daemon data directory could not be resolved: {err}"),
            )
        })?;
        let canonical_wt_root = resolve_verified_data_subdir(
            &canonical_data_dir,
            "worktrees",
            &self.managed_worktrees_root,
        );
        let canonical_att_root = self
            .session_attachments_dir
            .as_deref()
            .and_then(|p| resolve_verified_data_subdir(&canonical_data_dir, "attachments", p));
        let canonical_scratch_root = self
            .session_scratch_dir
            .as_deref()
            .and_then(|p| resolve_verified_data_subdir(&canonical_data_dir, "scratch", p));

        // Scratch ワークスペースは <data_dir>/scratch-workspace の非 symlink 実体ディレクトリ一致時のみ許可
        let canonical_scratch_ws_root = if self.is_scratch_workspace {
            let expected_scratch_ws = canonical_data_dir.join("scratch-workspace");
            fs::symlink_metadata(&expected_scratch_ws)
                .ok()
                .filter(|meta| !is_symlink_or_reparse_point(meta) && meta.is_dir())
                .and_then(|_| fs::canonicalize(&expected_scratch_ws).ok())
                .filter(|canon| paths_equal(&canonical_ws_root, canon))
        } else {
            None
        };

        // 登録済み外部 Git Worktree を双方向 .git 所属検証付きで正規化。
        // 無関係な外部ディレクトリや <data_dir> 配下（自 WS 管理 Worktree を除く）を指す細工は除外
        let canonical_registered_worktrees: Vec<PathBuf> = self
            .registered_worktrees
            .iter()
            .filter_map(|wt_path| {
                if !is_verified_git_worktree(wt_path, &canonical_ws_root) {
                    return None;
                }
                let canon = fs::canonicalize(wt_path).ok()?;
                if !canon.is_dir() {
                    return None;
                }
                let in_data_dir = path_is_within(&canon, &canonical_data_dir);
                let in_own_managed_wt = canonical_wt_root
                    .as_deref()
                    .is_some_and(|own| path_is_within(&canon, own));
                if in_data_dir && !in_own_managed_wt {
                    return None;
                }
                Some(canon)
            })
            .collect();

        let canonical_session_wd = self
            .session_working_dir
            .as_deref()
            .and_then(|p| fs::canonicalize(p).ok())
            .filter(|swd| {
                let in_wt = canonical_wt_root
                    .as_deref()
                    .is_some_and(|root| path_is_within(swd, root));
                let in_registered_wt = canonical_registered_worktrees
                    .iter()
                    .any(|root| path_is_within(swd, root));
                let in_scratch_ws = canonical_scratch_ws_root
                    .as_deref()
                    .is_some_and(|root| path_is_within(swd, root));
                let in_ws = path_is_within(swd, &canonical_ws_root)
                    && (!path_is_within(swd, &canonical_data_dir) || in_scratch_ws);
                in_wt || in_registered_wt || in_ws
            });

        Ok(ResolvedBoundaryRoots {
            canonical_ws_root,
            canonical_wt_root,
            canonical_registered_worktrees,
            canonical_scratch_ws_root,
            canonical_session_wd,
            canonical_att_root,
            canonical_scratch_root,
            canonical_data_dir,
        })
    }
}

impl ResolvedBoundaryRoots {
    fn resolve_relative_scratch_candidate(&self, input_path: &Path) -> Option<PathBuf> {
        let scratch_root = self.canonical_scratch_root.as_deref()?;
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

    fn resolve_candidate(&self, input_path: &Path) -> PathBuf {
        if input_path.is_relative() {
            if let Some(swd) = self.canonical_session_wd.as_deref() {
                let via_session = swd.join(input_path);
                if fs::symlink_metadata(&via_session).is_ok() {
                    return via_session;
                }
            }
            if let Some(via_scratch) = self.resolve_relative_scratch_candidate(input_path)
                && fs::symlink_metadata(&via_scratch).is_ok()
            {
                return via_scratch;
            }
            self.canonical_ws_root.join(input_path)
        } else {
            input_path.to_path_buf()
        }
    }

    fn default_dir_candidate(&self) -> &Path {
        self.canonical_session_wd
            .as_deref()
            .unwrap_or(&self.canonical_ws_root)
    }

    /// 第 2 層（`<data_dir>` 遮断）＋第 3 層（許可ルート閉じ込め）を検証し、所属ルートを返す。
    fn check_allowed<'a>(&'a self, canonical_target: &Path) -> Result<&'a Path, RpcError> {
        let in_managed_worktree = self
            .canonical_wt_root
            .as_deref()
            .is_some_and(|root| path_is_within(canonical_target, root));
        let in_session_attachments = self
            .canonical_att_root
            .as_deref()
            .is_some_and(|root| path_is_within(canonical_target, root));
        let in_session_scratch = self
            .canonical_scratch_root
            .as_deref()
            .is_some_and(|root| path_is_within(canonical_target, root));
        let in_scratch_workspace = self
            .canonical_scratch_ws_root
            .as_deref()
            .is_some_and(|root| path_is_within(canonical_target, root));

        // <data_dir> 配下は管理 Worktree・当該セッション添付/スクラッチ・検証済み Scratch WS 以外を無条件拒否
        if path_is_within(canonical_target, &self.canonical_data_dir)
            && !in_managed_worktree
            && !in_session_attachments
            && !in_session_scratch
            && !in_scratch_workspace
        {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "access to daemon data directory is denied",
            ));
        }

        if path_is_within(canonical_target, &self.canonical_ws_root) {
            return Ok(&self.canonical_ws_root);
        }
        if let Some(matched_wt) = self
            .canonical_registered_worktrees
            .iter()
            .filter(|root| path_is_within(canonical_target, root))
            .max_by_key(|root| root.as_os_str().len())
        {
            return Ok(matched_wt.as_path());
        }
        if let Some(swd) = self.canonical_session_wd.as_deref()
            && path_is_within(canonical_target, swd)
        {
            return Ok(swd);
        }
        if let Some(wt_root) = self.canonical_wt_root.as_deref()
            && in_managed_worktree
        {
            return Ok(wt_root);
        }
        if let Some(att_root) = self.canonical_att_root.as_deref()
            && in_session_attachments
        {
            return Ok(att_root);
        }
        if let Some(scratch_root) = self.canonical_scratch_root.as_deref()
            && in_session_scratch
        {
            return Ok(scratch_root);
        }

        Err(RpcError::new(
            ErrorCode::PermissionDenied,
            "path is outside allowed workspace boundary",
        ))
    }
}

fn clean_path_string(path: &Path) -> String {
    strip_windows_verbatim_prefix(path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn compute_relative_path(canonical_target: &Path, canonical_root: &Path) -> String {
    if let Ok(rel) = canonical_target.strip_prefix(canonical_root) {
        return rel.to_string_lossy().replace('\\', "/");
    }

    let clean_target = clean_path_string(canonical_target).replace('\\', "/");
    let clean_root = clean_path_string(canonical_root)
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned();

    #[cfg(windows)]
    {
        let target_lower = clean_target.to_ascii_lowercase();
        let root_lower = clean_root.to_ascii_lowercase();
        if target_lower == root_lower {
            return String::new();
        }
        let prefix = format!("{root_lower}/");
        if target_lower.starts_with(&prefix) {
            return clean_target[prefix.len()..].to_owned();
        }
    }

    if clean_target == clean_root {
        return String::new();
    }
    let prefix = format!("{clean_root}/");
    if let Some(rest) = clean_target.strip_prefix(&prefix) {
        return rest.to_owned();
    }
    clean_target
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

fn validate_bounded_raw_path(raw: &str) -> Result<(), RpcError> {
    validate_raw_browse_path(raw).map_err(|err| {
        if err.code == ErrorCode::PathDenied {
            RpcError::new(ErrorCode::PermissionDenied, err.message)
        } else {
            err
        }
    })?;

    // 親ディレクトリトラバーサル (`..`) および Windows NTFS ADS（非ドライブセグメントの `:` 含有）を第 1 層で明示拒否
    let trimmed = raw.trim();
    if Path::new(trimmed)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            "parent directory traversal ('..') is not allowed",
        ));
    }
    for (idx, segment) in trimmed.split(['/', '\\']).enumerate() {
        if segment.is_empty() {
            continue;
        }
        if segment == ".." {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "parent directory traversal ('..') is not allowed",
            ));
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
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            "percent-encoded traversal or path separators are not allowed in file:// URLs",
        ));
    }
    Ok(())
}

fn normalize_bounded_input_path(raw: &str) -> Result<PathBuf, RpcError> {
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

    if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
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
        validate_bounded_raw_path(&local_str)?;
        return Ok(local_path);
    }

    if has_non_drive_url_scheme(trimmed) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "only local file paths and local file:// URLs are supported",
        ));
    }

    validate_bounded_raw_path(trimmed)?;
    Ok(PathBuf::from(trimmed))
}

fn normalize_preview_input_path(raw: &str) -> Result<PathBuf, RpcError> {
    if raw.bytes().any(|b| b == 0) || raw.chars().any(char::is_control) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "path must not contain NUL or control characters",
        ));
    }

    let trimmed = raw.trim();
    let normalized = trimmed
        .strip_prefix(r"\\?\")
        .filter(|path| {
            matches!(path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
        })
        .unwrap_or(trimmed);
    normalize_bounded_input_path(normalized)
}

fn detect_video_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.get(4..8) == Some(b"ftyp") {
        return match bytes.get(8..12)? {
            b"qt  " => Some("video/quicktime"),
            b"isom" | b"iso2" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"avc1" | b"M4V " => {
                Some("video/mp4")
            }
            _ => None,
        };
    }
    let header = &bytes[..bytes.len().min(4096)];
    if header.starts_with(b"\x1a\x45\xdf\xa3") && header.windows(4).any(|w| w == b"webm") {
        return Some("video/webm");
    }
    if header.starts_with(b"OggS") && header.windows(7).any(|w| w == b"\x80theora") {
        return Some("video/ogg");
    }
    None
}

pub(crate) fn detect_media_mime(bytes: &[u8]) -> Option<&'static str> {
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
    detect_video_mime(bytes)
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
        _ if mime.starts_with("video/") => guess_mime_type(path, true).as_deref() == Some(mime),
        _ => false,
    }
}

fn is_media_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "mp4"
                    | "m4v"
                    | "mov"
                    | "webm"
                    | "ogv"
                    | "ogg"
            )
        })
}

fn guess_mime_type(path: &Path, is_binary: bool) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let mime = match ext.as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("ogv" | "ogg") => "video/ogg",
        Some("md" | "markdown" | "mdx") => "text/markdown",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs" | "cjs") => "text/javascript",
        Some("ts" | "tsx" | "mts" | "cts") => "text/typescript",
        Some("jsx") => "text/jsx",
        Some("json" | "jsonc" | "json5") => "application/json",
        Some("xml") => "application/xml",
        Some("svg") => "image/svg+xml",
        Some("yaml" | "yml") => "application/yaml",
        Some("toml") => "application/toml",
        Some("csv") => "text/csv",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz" | "tgz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("wasm") => "application/wasm",
        _ if is_binary => "application/octet-stream",
        _ => "text/plain",
    };
    Some(mime.to_owned())
}

fn decode_utf8_prefix(bytes: &[u8], truncated: bool) -> Option<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()])
                .ok()
                .map(str::to_owned)
        }
        Err(_) => None,
    }
}

fn map_bounded_fs_error(path: &Path, err: io::Error, is_dir: bool) -> RpcError {
    let display_path = clean_path_string(path);
    match err.kind() {
        io::ErrorKind::PermissionDenied => RpcError::new(
            ErrorCode::PermissionDenied,
            format!("permission denied: {display_path}"),
        ),
        io::ErrorKind::NotFound => {
            let kind = if is_dir { "directory" } else { "file" };
            RpcError::new(
                ErrorCode::NotFound,
                format!("{kind} not found: {display_path}"),
            )
        }
        _ => RpcError::new(
            ErrorCode::InternalError,
            format!("filesystem error on {display_path}: {err}"),
        ),
    }
}

// =========================================================================
// `fs.preview_image` — 5 層防御付き境界閉じ込めローカル画像プレビュー
// =========================================================================

async fn handle_fs_preview_image(
    state: &Arc<AppState>,
    params: FsPreviewImageParams,
) -> Result<Value, RpcError> {
    // 第 1 層: I/O 発行前に生パス・file:// リモートホスト・UNC・予約デバイス名を厳格遮断
    let parsed_path = normalize_preview_input_path(&params.path)?;
    let boundary_input =
        resolve_workspace_boundary_input(state, &params.workspace_id, params.session_id.as_deref())
            .await?;

    let join_fut =
        tokio::task::spawn_blocking(move || preview_image_blocking(&parsed_path, &boundary_input));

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

fn preview_image_blocking(
    input_path: &Path,
    boundary_input: &WorkspaceBoundaryInput,
) -> Result<FsPreviewImageResult, RpcError> {
    let boundary = boundary_input.resolve_canonical()?;
    let candidate = boundary.resolve_candidate(input_path);

    // 第 2・3 層: canonicalize 後の実体パスで <data_dir> 遮断 & 許可ルート閉じ込め検証
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|err| map_bounded_fs_error(&candidate, err, false))?;
    let _matched_root = boundary.check_allowed(&canonical_target)?;

    let meta = fs::metadata(&canonical_target)
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;
    if !meta.is_file() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "image preview target must be a regular file",
        ));
    }

    // 第 5 層: 上限チェック + File::open 後のメタデータ再検証 + Read::take による TOCTOU 防御
    if meta.len() > MAX_PREVIEW_IMAGE_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("image file exceeds maximum allowed size of {MAX_PREVIEW_IMAGE_BYTES} bytes"),
        ));
    }

    let file = fs::File::open(&canonical_target)
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;
    let file_meta = file
        .metadata()
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;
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
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;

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

    let Some(mime_type) = detect_media_mime(&bytes) else {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "unsupported image format or video signature",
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

// =========================================================================
// `fs.read_file` — 5 層防御付き境界閉じ込めファイル読取
// =========================================================================

async fn handle_fs_read_file(
    state: &Arc<AppState>,
    params: FsReadFileParams,
) -> Result<Value, RpcError> {
    // 第 1 層: I/O 発行前に生パス・file://・UNC・ADS・予約デバイス名を厳格遮断
    let parsed_path = normalize_bounded_input_path(&params.path)?;
    let boundary_input =
        resolve_workspace_boundary_input(state, &params.workspace_id, params.session_id.as_deref())
            .await?;

    let max_bytes = params.max_bytes;
    let include_binary_base64 = params.include_binary_base64;

    let join_fut = tokio::task::spawn_blocking(move || {
        read_file_blocking(
            &parsed_path,
            &boundary_input,
            max_bytes,
            include_binary_base64,
        )
    });

    let result = tokio::time::timeout(BROWSE_TIMEOUT, join_fut)
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorCode::InternalError,
                "fs.read_file timed out while reading file",
            )
        })?
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("fs.read_file worker failed: {err}"),
            )
        })??;

    serde_json::to_value(result).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize fs.read_file result: {err}"),
        )
    })
}

fn read_file_blocking(
    input_path: &Path,
    boundary_input: &WorkspaceBoundaryInput,
    max_bytes: Option<u64>,
    include_binary_base64: bool,
) -> Result<FsReadFileResult, RpcError> {
    let boundary = boundary_input.resolve_canonical()?;
    let candidate = boundary.resolve_candidate(input_path);

    // 第 2・3 層: canonicalize 後の実体パスで <data_dir> 遮断 & 許可ルート閉じ込め検証
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|err| map_bounded_fs_error(&candidate, err, false))?;
    let matched_root = boundary.check_allowed(&canonical_target)?;

    let pre_meta = fs::metadata(&canonical_target)
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;
    if !pre_meta.is_file() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "target path must be a regular file",
        ));
    }

    // 第 5 層: File::open 後のメタデータ再検証（FIFO 等特殊ファイル遮断）＋ Read::take 有界読取
    let file = fs::File::open(&canonical_target)
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;
    let file_meta = file
        .metadata()
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;
    if !file_meta.is_file() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "target path must be a regular file",
        ));
    }

    let effective_limit = if include_binary_base64 {
        max_bytes
            .unwrap_or(MAX_READ_FILE_BINARY_BYTES)
            .clamp(MIN_READ_FILE_BYTES, MAX_READ_FILE_BINARY_BYTES)
    } else if let Some(requested) = max_bytes {
        requested.clamp(MIN_READ_FILE_BYTES, DEFAULT_READ_FILE_TEXT_MAX_BYTES)
    } else if is_media_extension(&canonical_target) && file_meta.len() <= MAX_PREVIEW_IMAGE_BYTES {
        MAX_PREVIEW_IMAGE_BYTES
    } else {
        DEFAULT_READ_FILE_TEXT_MAX_BYTES
    };

    let mut bytes =
        Vec::with_capacity(usize::try_from(file_meta.len()).unwrap_or(0).min(64 * 1024));
    file.take(effective_limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| map_bounded_fs_error(&canonical_target, err, false))?;

    let truncated = (bytes.len() as u64) > effective_limit;
    if truncated {
        bytes.truncate(effective_limit as usize);
    }

    let byte_length = file_meta.len().max(bytes.len() as u64);
    let resolved_path = clean_path_string(&canonical_target);
    let root_path = clean_path_string(matched_root);
    let relative_path = compute_relative_path(&canonical_target, matched_root);
    let file_name = canonical_target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    if let Some(image_mime) = detect_media_mime(&bytes) {
        let (content_kind, data_base64) = if !truncated {
            (
                FsFileContentKind::Base64Binary,
                Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
            )
        } else {
            (FsFileContentKind::MetadataOnly, None)
        };
        return Ok(FsReadFileResult {
            resolved_path,
            relative_path,
            root_path,
            file_name,
            mime_type: Some(image_mime.to_owned()),
            byte_length,
            is_binary: true,
            truncated,
            content_kind,
            content: None,
            data_base64,
        });
    }

    let has_nul = bytes.contains(&0);
    if !has_nul && let Some(text) = decode_utf8_prefix(&bytes, truncated) {
        return Ok(FsReadFileResult {
            resolved_path,
            relative_path,
            root_path,
            file_name,
            mime_type: guess_mime_type(&canonical_target, false),
            byte_length,
            is_binary: false,
            truncated,
            content_kind: FsFileContentKind::Utf8Text,
            content: Some(text),
            data_base64: None,
        });
    }

    let (content_kind, data_base64) = if include_binary_base64 && !truncated {
        (
            FsFileContentKind::Base64Binary,
            Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
        )
    } else {
        (FsFileContentKind::MetadataOnly, None)
    };

    Ok(FsReadFileResult {
        resolved_path,
        relative_path,
        root_path,
        file_name,
        mime_type: guess_mime_type(&canonical_target, true),
        byte_length,
        is_binary: true,
        truncated,
        content_kind,
        content: None,
        data_base64,
    })
}

// =========================================================================
// `fs.list_dir` — 5 層防御付き境界閉じ込めディレクトリ一覧
// =========================================================================

async fn handle_fs_list_dir(
    state: &Arc<AppState>,
    params: FsListDirParams,
) -> Result<Value, RpcError> {
    // 第 1 層: パス指定がある場合は I/O 発行前に厳格検証（制御文字のみの入力も拒否）
    let parsed_path = match params.path.as_deref() {
        None => None,
        Some(raw) => {
            if raw.chars().any(|ch| ch.is_control()) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "path must not contain control characters",
                ));
            }
            if raw.trim().is_empty() {
                None
            } else {
                Some(normalize_bounded_input_path(raw)?)
            }
        }
    };

    let boundary_input =
        resolve_workspace_boundary_input(state, &params.workspace_id, params.session_id.as_deref())
            .await?;

    let include_hidden = params.include_hidden;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_BROWSE_LIMIT)
        .clamp(MIN_BROWSE_LIMIT, MAX_BROWSE_LIMIT) as usize;

    let join_fut = tokio::task::spawn_blocking(move || {
        list_dir_blocking(
            parsed_path.as_deref(),
            &boundary_input,
            include_hidden,
            limit,
        )
    });

    let result = tokio::time::timeout(BROWSE_TIMEOUT, join_fut)
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorCode::InternalError,
                "fs.list_dir timed out while scanning directory",
            )
        })?
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("fs.list_dir worker failed: {err}"),
            )
        })??;

    serde_json::to_value(result).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize fs.list_dir result: {err}"),
        )
    })
}

fn list_dir_blocking(
    input_path: Option<&Path>,
    boundary_input: &WorkspaceBoundaryInput,
    include_hidden: bool,
    limit: usize,
) -> Result<FsListDirResult, RpcError> {
    let boundary = boundary_input.resolve_canonical()?;
    let candidate = match input_path {
        Some(p) => boundary.resolve_candidate(p),
        None => boundary.default_dir_candidate().to_path_buf(),
    };

    // 第 2・3 層: canonicalize 後の実体パスで <data_dir> 遮断 & 許可ルート閉じ込め検証
    let canonical_dir =
        fs::canonicalize(&candidate).map_err(|err| map_bounded_fs_error(&candidate, err, true))?;
    let matched_root = boundary.check_allowed(&canonical_dir)?;

    let dir_meta = fs::metadata(&canonical_dir)
        .map_err(|err| map_bounded_fs_error(&canonical_dir, err, true))?;
    if !dir_meta.is_dir() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "target path must be a directory",
        ));
    }

    let root_path = clean_path_string(matched_root);
    let current_path = clean_path_string(&canonical_dir);
    let relative_path = compute_relative_path(&canonical_dir, matched_root);

    // 所属境界ルートより上への親ディレクトリ参照を禁止
    let parent_path = if relative_path.is_empty() {
        None
    } else {
        canonical_dir
            .parent()
            .filter(|parent| path_is_within(parent, matched_root))
            .map(clean_path_string)
    };

    let read_dir = fs::read_dir(&canonical_dir)
        .map_err(|err| map_bounded_fs_error(&canonical_dir, err, true))?;

    let mut entries: Vec<FsListDirEntry> = Vec::new();
    let mut scan_truncated = false;

    // 第 4 層: 各エントリの symlink 脱出除外 & 特殊ファイル除外 & 上限保護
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
        let is_hidden = is_hidden_entry(&name, &sym_meta);
        if !include_hidden && is_hidden {
            continue;
        }

        let (kind, byte_length) = if is_symlink_or_reparse_point(&sym_meta) {
            // symlink / Windows リパースポイント（ジャンクション等）の先が壊れているか許可ルート外へ脱出する場合は除外
            let Ok(canon_entry) = fs::canonicalize(&entry_path) else {
                continue;
            };
            if boundary.check_allowed(&canon_entry).is_err() {
                continue;
            }
            let Ok(target_meta) = fs::metadata(&canon_entry) else {
                continue;
            };
            if target_meta.is_dir() {
                (FsBrowseEntryKind::Directory, 0)
            } else if target_meta.is_file() {
                (FsBrowseEntryKind::File, target_meta.len())
            } else {
                continue;
            }
        } else if sym_meta.is_dir() {
            (FsBrowseEntryKind::Directory, 0)
        } else if sym_meta.is_file() {
            (FsBrowseEntryKind::File, sym_meta.len())
        } else {
            continue;
        };

        let entry_clean_path = clean_path_string(&entry_path);
        let entry_rel_path = compute_relative_path(&entry_path, matched_root);

        entries.push(FsListDirEntry {
            name,
            path: entry_clean_path,
            relative_path: entry_rel_path,
            kind,
            byte_length,
            is_hidden,
        });
    }

    // ディレクトリ優先・名前昇順（大文字小文字非依存→決定論的タイブレーク）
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

    Ok(FsListDirResult {
        root_path,
        current_path,
        relative_path,
        parent_path,
        entries,
        truncated,
    })
}

#[cfg(test)]
mod media_tests {
    use super::*;

    #[test]
    fn 通常ドライブだけを正規化する() {
        assert_eq!(
            normalize_preview_input_path(r"\\?\C:\docs\a.png").unwrap(),
            Path::new(r"C:\docs\a.png")
        );
        for path in [
            r"\\?\UNC\server\share",
            r"\\.\C:\docs",
            r"\\server\share",
            r"\\?\C:\a:stream",
            "a\0.png",
        ] {
            assert!(normalize_preview_input_path(path).is_err());
        }
        assert_eq!(
            normalize_bounded_input_path(r"\\?\C:\Windows\win.ini")
                .unwrap_err()
                .code,
            ErrorCode::PermissionDenied
        );
    }

    #[test]
    fn 動画の識別と拡張子の整合性() {
        for (bytes, name, mime) in [
            (&b"\0\0\0\x18ftypisom"[..], "a.mp4", "video/mp4"),
            (b"\0\0\0\x18ftypqt  ", "a.mov", "video/quicktime"),
            (b"\x1a\x45\xdf\xa3\x42\x82\x84webm", "a.webm", "video/webm"),
            (b"OggS\x80theora", "a.ogv", "video/ogg"),
        ] {
            assert_eq!(detect_media_mime(bytes), Some(mime));
            assert!(extension_matches_mime(Path::new(name), mime));
            assert!(!extension_matches_mime(Path::new("a.png"), mime));
        }
    }

    #[tokio::test]
    async fn 出力を添付へ実体化し秘密ファイルと上限超過を拒否する() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        fs::create_dir(&data_dir).unwrap();
        let mut event = nexum_contracts::NormalizedAgentEvent::TextDelta {
            turn_id: "turn_1".into(),
            delta: "![](data:image/png;base64,iVBORw0KGgo=)".into(),
        };
        crate::rpc_v15::stage_agent_media(Some(&data_dir), "ses_1", &mut event).await;
        let nexum_contracts::NormalizedAgentEvent::TextDelta { delta, .. } = event else {
            unreachable!()
        };
        let path = Path::new(
            delta
                .trim()
                .strip_prefix("![](<")
                .unwrap()
                .strip_suffix(">)")
                .unwrap(),
        );
        let input = WorkspaceBoundaryInput {
            workspace_root: root.path().to_owned(),
            managed_worktrees_root: root.path().join("worktrees"),
            registered_worktrees: Vec::new(),
            is_scratch_workspace: false,
            session_working_dir: None,
            session_attachments_dir: Some(data_dir.join("attachments/ses_1")),
            session_scratch_dir: None,
            data_dir: data_dir.clone(),
        };
        assert_eq!(
            preview_image_blocking(path, &input).unwrap().mime_type,
            "image/png"
        );
        let secret = data_dir.join("secret.png");
        fs::copy(path, &secret).unwrap();
        assert!(preview_image_blocking(&secret, &input).is_err());
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(10 * 1024 * 1024).unwrap();
        assert_eq!(
            preview_image_blocking(path, &input).unwrap().byte_length,
            10 * 1024 * 1024
        );
        file.set_len(10 * 1024 * 1024 + 1).unwrap();
        assert!(preview_image_blocking(path, &input).is_err());
    }
}

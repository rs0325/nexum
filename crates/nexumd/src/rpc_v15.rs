//! `v1.5` (M11-2) JSON-RPC 2.0 サブルーター:
//! 論理プロジェクト CRUD・WS/セッション/PTY 拡張・添付ステージング・`@`ファイル/`$`スキル検索・
//! `github.summary`・`usage.summary`。

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nexum_contracts::{
    DaemonEvent, ErrorCode, ExecutionTarget, GithubSummaryParams, ProjectCreateParams,
    ProjectDeleteParams, ProjectDeleteResult, ProjectListResult, ProjectRecord,
    ProjectReorderParams, ProjectReorderResult, ProjectUpdateParams, PromptAttachmentInput,
    PromptAttachmentKind, PtyDeleteParams, PtyDeleteResult, SessionDeleteParams,
    SessionDeleteResult, SessionReorderParams, SessionReorderResult, SessionSetCompletedParams,
    SessionSetCompletedResult, SessionStageAttachmentParams, SessionUpdateParams, StagedAttachment,
    UsageSummaryParams, WorkspaceFileCandidate, WorkspaceListSkillsParams,
    WorkspaceListSkillsResult, WorkspaceReorderParams, WorkspaceReorderResult,
    WorkspaceSearchFilesParams, WorkspaceSearchFilesResult, WorkspaceSkillItem,
    WorkspaceUpdateParams, rpc_methods,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_harness::config::HarnessRepository;
use nexum_storage::validate_driver_id;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::orchestrator::path_is_within;
use crate::rpc::{RpcError, is_existing_dir, mark_root_missing};
use crate::{AppState, auth};

const MAX_ATTACHMENT_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_ATTACHMENT_BASE64_BYTES: usize = MAX_ATTACHMENT_FILE_BYTES.div_ceil(3) * 4;
const MAX_SESSION_ATTACHMENTS_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
const MAX_TURN_ATTACHMENTS_COUNT: usize = 10;
const MAX_TURN_ATTACHMENTS_TOTAL_BYTES: u64 = 25 * 1024 * 1024;
const MAX_INLINE_TEXT_ATTACHMENT_BYTES: usize = 32 * 1024;
const MAX_ATTACHMENT_FILENAME_CHARS: usize = 80;
const DEFAULT_SEARCH_FILES_LIMIT: u32 = 50;
const MAX_SEARCH_FILES_LIMIT: u32 = 100;
const MAX_SEARCH_FILES_VISITED: usize = 50_000;
const MAX_SEARCH_DEPTH: usize = 32;
const MAX_SKILL_FILE_BYTES: u64 = 64 * 1024;
const MAX_SKILL_ENTRIES_PER_ROOT: usize = 256;
const IGNORED_SEARCH_DIRS: &[&str] = &[".git", "node_modules", "target"];
const SKILL_ROOT_CANDIDATES: &[(&str, &str)] = &[
    (".nexum/skills", "nexum"),
    (".agents/skills", "agents"),
    (".claude/skills", "claude"),
];

/// `v1.5` (M11-2) メソッドであればディスパッチして `Some(result)` を返す。
pub(crate) async fn try_dispatch_v15_method(
    state: &Arc<AppState>,
    method: &str,
    params: Option<Value>,
) -> Option<Result<Value, RpcError>> {
    match method {
        rpc_methods::PROJECT_LIST => Some(handle_project_list(state).await),
        rpc_methods::PROJECT_CREATE => Some(match parse_params(params) {
            Ok(p) => handle_project_create(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::PROJECT_UPDATE => Some(match parse_params(params) {
            Ok(p) => handle_project_update(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::PROJECT_DELETE => Some(match parse_params(params) {
            Ok(p) => handle_project_delete(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::PROJECT_REORDER => Some(match parse_params(params) {
            Ok(p) => handle_project_reorder(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::WORKSPACE_UPDATE => Some(match parse_params(params) {
            Ok(p) => handle_workspace_update(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::WORKSPACE_REORDER => Some(match parse_params(params) {
            Ok(p) => handle_workspace_reorder(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::WORKSPACE_SEARCH_FILES => Some(match parse_params(params) {
            Ok(p) => handle_workspace_search_files(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::WORKSPACE_LIST_SKILLS => Some(match parse_params(params) {
            Ok(p) => handle_workspace_list_skills(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::SESSION_UPDATE => Some(match parse_params(params) {
            Ok(p) => handle_session_update(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::SESSION_DELETE => Some(match parse_params(params) {
            Ok(p) => handle_session_delete(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::SESSION_SET_COMPLETED => Some(match parse_params(params) {
            Ok(p) => handle_session_set_completed(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::SESSION_REORDER => Some(match parse_params(params) {
            Ok(p) => handle_session_reorder(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::SESSION_STAGE_ATTACHMENT => Some(match parse_params(params) {
            Ok(p) => handle_session_stage_attachment(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::PTY_DELETE => Some(match parse_params(params) {
            Ok(p) => handle_pty_delete(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::GITHUB_SUMMARY => Some(match parse_params(params) {
            Ok(p) => handle_github_summary(state, p).await,
            Err(e) => Err(e),
        }),
        rpc_methods::USAGE_SUMMARY => Some(match parse_optional_params(params) {
            Ok(p) => handle_usage_summary(state, p).await,
            Err(e) => Err(e),
        }),
        _ => None,
    }
}

// -----------------------------------------------------------------------------
// プロジェクト CRUD
// -----------------------------------------------------------------------------

async fn handle_project_list(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let projects = state.storage.list_projects().await?;
    to_json_value(ProjectListResult { projects })
}

async fn handle_project_create(
    state: &Arc<AppState>,
    params: ProjectCreateParams,
) -> Result<Value, RpcError> {
    let now = unix_time_ms();
    let record = ProjectRecord {
        project_id: new_id("prj"),
        name: params.name,
        color: params.color,
        description: params.description,
        sort_order: 0,
        is_collapsed: false,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let created = state.storage.create_project(&record).await?;
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProjectUpdated {
                project: created.clone(),
            },
        )
        .await;
    to_json_value(created)
}

async fn handle_project_update(
    state: &Arc<AppState>,
    params: ProjectUpdateParams,
) -> Result<Value, RpcError> {
    let updated = state
        .storage
        .update_project(&params, unix_time_ms())
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("project not found: {}", params.project_id),
            )
        })?;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProjectUpdated {
                project: updated.clone(),
            },
        )
        .await;
    to_json_value(updated)
}

async fn handle_project_delete(
    state: &Arc<AppState>,
    params: ProjectDeleteParams,
) -> Result<Value, RpcError> {
    let unassigned_session_ids = state
        .storage
        .delete_project(&params.project_id, unix_time_ms())
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("project not found: {}", params.project_id),
            )
        })?;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProjectDeleted {
                project_id: params.project_id,
                unassigned_session_ids: unassigned_session_ids.clone(),
            },
        )
        .await;

    to_json_value(ProjectDeleteResult {
        deleted: true,
        unassigned_session_ids,
    })
}

async fn handle_project_reorder(
    state: &Arc<AppState>,
    params: ProjectReorderParams,
) -> Result<Value, RpcError> {
    let projects = state
        .storage
        .reorder_projects(&params.project_ids, unix_time_ms())
        .await?;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProjectsReordered {
                projects: projects.clone(),
            },
        )
        .await;

    to_json_value(ProjectReorderResult { projects })
}

// -----------------------------------------------------------------------------
// ワークスペース拡張（更新・並べ替え・ファイル検索・スキル一覧）
// -----------------------------------------------------------------------------

async fn handle_workspace_update(
    state: &Arc<AppState>,
    params: WorkspaceUpdateParams,
) -> Result<Value, RpcError> {
    let mut updated = state
        .storage
        .update_workspace(
            &params.workspace_id,
            params.name.as_deref(),
            params.is_collapsed,
            unix_time_ms(),
        )
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {}", params.workspace_id),
            )
        })?;
    mark_root_missing(&mut updated).await;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::WorkspaceUpdated {
                workspace: updated.clone(),
            },
        )
        .await;
    to_json_value(updated)
}

async fn handle_workspace_reorder(
    state: &Arc<AppState>,
    params: WorkspaceReorderParams,
) -> Result<Value, RpcError> {
    let mut workspaces = state
        .storage
        .reorder_workspaces(&params.workspace_ids, unix_time_ms())
        .await?;
    for workspace in &mut workspaces {
        mark_root_missing(workspace).await;
    }

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::WorkspacesReordered {
                workspaces: workspaces.clone(),
            },
        )
        .await;
    to_json_value(WorkspaceReorderResult { workspaces })
}

async fn handle_workspace_search_files(
    state: &Arc<AppState>,
    params: WorkspaceSearchFilesParams,
) -> Result<Value, RpcError> {
    let workspace = state
        .storage
        .get_workspace(&params.workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {}", params.workspace_id),
            )
        })?;

    let limit = params
        .limit
        .unwrap_or(DEFAULT_SEARCH_FILES_LIMIT)
        .clamp(1, MAX_SEARCH_FILES_LIMIT) as usize;
    let query_lower = params.query.trim().to_ascii_lowercase();
    let root_path = PathBuf::from(&workspace.root_path);

    let result = tokio::task::spawn_blocking(move || {
        search_workspace_files(&root_path, &query_lower, limit)
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("file search task failed: {err}"),
        )
    })??;

    to_json_value(result)
}

fn search_workspace_files(
    root: &Path,
    query_lower: &str,
    limit: usize,
) -> Result<WorkspaceSearchFilesResult, RpcError> {
    let canonical_root = fs::canonicalize(root).map_err(|err| {
        RpcError::new(
            ErrorCode::PathDenied,
            format!("cannot access workspace root: {err}"),
        )
    })?;

    let mut files: Vec<WorkspaceFileCandidate> = Vec::with_capacity(limit.min(64));
    let mut truncated = false;
    let mut visited: usize = 0;
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((canonical_root.clone(), 0));

    while let Some((current_dir, depth)) = queue.pop_front() {
        let remaining_budget = MAX_SEARCH_FILES_VISITED.saturating_sub(visited);
        if remaining_budget == 0 {
            truncated = true;
            return Ok(WorkspaceSearchFilesResult { files, truncated });
        }

        let Ok(read_dir) = fs::read_dir(&current_dir) else {
            continue;
        };
        // 巨大フラットディレクトリでのメモリ膨張を防ぐため、残予算ベースで読み取り上限を掛ける。
        let mut entries: Vec<PathBuf> = read_dir
            .flatten()
            .take(remaining_budget.saturating_add(1))
            .map(|e| e.path())
            .collect();
        entries.sort();

        for path in entries {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let is_dir = meta.is_dir();
            if is_dir
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && IGNORED_SEARCH_DIRS.contains(&name)
            {
                continue;
            }

            visited += 1;
            if visited > MAX_SEARCH_FILES_VISITED {
                truncated = true;
                return Ok(WorkspaceSearchFilesResult { files, truncated });
            }

            if is_dir && depth < MAX_SEARCH_DEPTH {
                queue.push_back((path.clone(), depth + 1));
            }

            let Ok(rel) = path.strip_prefix(&canonical_root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.is_empty() {
                continue;
            }
            if !query_lower.is_empty() && !rel_str.to_ascii_lowercase().contains(query_lower) {
                continue;
            }
            if files.len() >= limit {
                truncated = true;
                return Ok(WorkspaceSearchFilesResult { files, truncated });
            }
            files.push(WorkspaceFileCandidate {
                relative_path: rel_str,
                is_dir,
            });
        }
    }

    Ok(WorkspaceSearchFilesResult { files, truncated })
}

async fn handle_workspace_list_skills(
    state: &Arc<AppState>,
    params: WorkspaceListSkillsParams,
) -> Result<Value, RpcError> {
    let workspace = state
        .storage
        .get_workspace(&params.workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {}", params.workspace_id),
            )
        })?;

    let root_path = PathBuf::from(&workspace.root_path);
    let query_lower = params
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let skills = tokio::task::spawn_blocking(move || {
        collect_workspace_skills(&root_path, query_lower.as_deref())
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("skill listing task failed: {err}"),
        )
    })??;

    to_json_value(WorkspaceListSkillsResult { skills })
}

fn collect_workspace_skills(
    ws_root: &Path,
    query_lower: Option<&str>,
) -> Result<Vec<WorkspaceSkillItem>, RpcError> {
    let canonical_root = fs::canonicalize(ws_root).map_err(|err| {
        RpcError::new(
            ErrorCode::PathDenied,
            format!("cannot access workspace root: {err}"),
        )
    })?;

    let mut skills: Vec<WorkspaceSkillItem> = Vec::new();

    for (rel_base, source_label) in SKILL_ROOT_CANDIDATES {
        let base_dir = canonical_root.join(rel_base);
        let Ok(base_meta) = fs::symlink_metadata(&base_dir) else {
            continue;
        };
        if base_meta.file_type().is_symlink() || !base_meta.is_dir() {
            continue;
        }
        let Ok(canon_base) = fs::canonicalize(&base_dir) else {
            continue;
        };
        if !canon_base.starts_with(&canonical_root) {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&canon_base) else {
            continue;
        };
        for entry in read_dir.flatten().take(MAX_SKILL_ENTRIES_PER_ROOT) {
            let entry_path = entry.path();
            let Ok(entry_meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if entry_meta.file_type().is_symlink() || !entry_meta.is_dir() {
                continue;
            }
            let skill_md = entry_path.join("SKILL.md");
            let Ok(md_meta) = fs::symlink_metadata(&skill_md) else {
                continue;
            };
            if md_meta.file_type().is_symlink() || !md_meta.is_file() {
                continue;
            }
            let Ok(canon_md) = fs::canonicalize(&skill_md) else {
                continue;
            };
            if !canon_md.starts_with(&canonical_root) {
                continue;
            }
            let Ok(file) = fs::File::open(&canon_md) else {
                continue;
            };
            let mut raw = Vec::new();
            let _ = file.take(MAX_SKILL_FILE_BYTES).read_to_end(&mut raw);
            let content = String::from_utf8_lossy(&raw);
            let fallback_name = entry.file_name().to_string_lossy().into_owned();
            let (name, description) = parse_skill_md_metadata(&content, &fallback_name);
            let rel_path = canon_md
                .strip_prefix(&canonical_root)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"));

            skills.push(WorkspaceSkillItem {
                name,
                description,
                source: (*source_label).to_owned(),
                path: rel_path,
            });
        }
    }

    // 登録済みハーネス一覧も候補へ追加
    let repo = HarnessRepository::new(Some(canonical_root));
    if let Ok(harnesses) = repo.list() {
        for h in harnesses {
            skills.push(WorkspaceSkillItem {
                name: h.name,
                description: h.description,
                source: "harness".to_owned(),
                path: None,
            });
        }
    }

    if let Some(q) = query_lower {
        skills.retain(|item| {
            item.name.to_ascii_lowercase().contains(q)
                || item.description.to_ascii_lowercase().contains(q)
        });
    }

    skills.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.name.cmp(&b.name)));
    Ok(skills)
}

fn parse_skill_md_metadata(content: &str, fallback_name: &str) -> (String, String) {
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;

    let all_lines: Vec<&str> = content.lines().collect();
    let mut body_start_idx: usize = 0;

    if all_lines.first().is_some_and(|line| line.trim() == "---")
        && let Some(close_rel_idx) = all_lines[1..].iter().position(|line| line.trim() == "---")
    {
        let close_idx = 1 + close_rel_idx;
        for line in &all_lines[1..close_idx] {
            let trimmed = line.trim();
            if let Some((key, val)) = trimmed.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let val = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !val.is_empty() {
                    if key == "name" && name.is_none() {
                        name = Some(val.to_owned());
                    } else if key == "description" && description.is_none() {
                        description = Some(val.to_owned());
                    }
                }
            }
        }
        body_start_idx = close_idx + 1;
    }

    if name.is_none() || description.is_none() {
        for line in &all_lines[body_start_idx..] {
            let trimmed = line.trim();
            if name.is_none()
                && let Some(heading) = trimmed.strip_prefix("# ")
                && !heading.trim().is_empty()
            {
                name = Some(heading.trim().to_owned());
                continue;
            }
            if description.is_none()
                && !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && trimmed != "---"
            {
                description = Some(trimmed.chars().take(200).collect());
                break;
            }
        }
    }

    (
        name.unwrap_or_else(|| fallback_name.to_owned()),
        description.unwrap_or_default(),
    )
}

// -----------------------------------------------------------------------------
// セッション拡張（更新・削除・完了切替・並べ替え・添付ステージング）
// -----------------------------------------------------------------------------

async fn handle_session_update(
    state: &Arc<AppState>,
    params: SessionUpdateParams,
) -> Result<Value, RpcError> {
    if let Some(raw) = params.driver_id.as_deref() {
        ensure_driver_switchable(state, &params.session_id, raw).await?;
    }
    if params.update_model
        && params
            .model_override
            .as_deref()
            .is_some_and(|m| m.chars().any(char::is_control))
    {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "model_override must not contain control characters",
        ));
    }

    if params.clear_worktree_path == Some(true) {
        ensure_worktree_clearable(state, &params.session_id).await?;
    }
    let updated = state
        .orchestrator
        .update_session_with_runtime_sync(&params)
        .await?;

    let _ = state
        .events
        .publish_daemon_event(
            Some(&updated.session_id),
            DaemonEvent::SessionUpdated {
                session: Box::new(updated.clone()),
            },
        )
        .await;

    to_json_value(updated)
}

/// ドライバー切替の前提（形式が正しい・切替元が `system` / 取込アーカイブ以外・登録済みかつ有効）を
/// DB 更新前に検証する。現在と同じドライバーの指定は無効化済みでも何もしない更新として許可する。
async fn ensure_driver_switchable(
    state: &Arc<AppState>,
    session_id: &str,
    raw_driver_id: &str,
) -> Result<(), RpcError> {
    let driver_id = validate_driver_id(raw_driver_id)?;
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("session not found: {session_id}"),
            )
        })?;
    if session.driver_id == driver_id {
        return Ok(());
    }
    if session.driver_id == "system" || session.driver_id.starts_with("import:") {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("{} sessions cannot switch drivers", session.driver_id),
        ));
    }
    if state.drivers.get(driver_id).is_none() {
        return Err(RpcError::new(
            ErrorCode::DriverUnavailable,
            format!("driver not registered: {driver_id}"),
        ));
    }
    if !state.drivers.is_enabled(driver_id) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("driver '{driver_id}' is disabled in provider connection settings"),
        ));
    }
    Ok(())
}

/// ワークツリー解除の前提（ローカル実行・非 Scratch・ルート実在）を DB 更新前に検証する。
async fn ensure_worktree_clearable(
    state: &Arc<AppState>,
    session_id: &str,
) -> Result<(), RpcError> {
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("session not found: {session_id}"),
            )
        })?;
    if !matches!(session.target, ExecutionTarget::Local { .. }) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "only local sessions can clear worktree binding",
        ));
    }
    let workspace = state
        .storage
        .get_workspace(&session.workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {}", session.workspace_id),
            )
        })?;
    if workspace.is_scratch_workspace() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "scratch workspace sessions cannot clear worktree binding",
        ));
    }
    if !is_existing_dir(&workspace.root_path).await {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("workspace root is missing: {}", workspace.workspace_id),
        ));
    }
    Ok(())
}

async fn handle_session_delete(
    state: &Arc<AppState>,
    params: SessionDeleteParams,
) -> Result<Value, RpcError> {
    let session = state
        .orchestrator
        .stop_and_delete_session(&params.session_id, params.force_stop)
        .await?;

    // セッション専用添付ディレクトリ `<data_dir>/attachments/<session_id>` および
    // スクラッチディレクトリ `<data_dir>/scratch/<session_id>` を安全削除する。
    remove_session_attachments_dir(&state.data_dir, &params.session_id);
    remove_session_scratch_dir(&state.data_dir, &params.session_id);

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::SessionDeleted {
                session_id: session.session_id,
                workspace_id: session.workspace_id.clone(),
            },
        )
        .await;

    let _ = state
        .orchestrator
        .recompute_and_emit_blocked_counts(&session.workspace_id)
        .await;

    to_json_value(SessionDeleteResult { deleted: true })
}

async fn handle_session_set_completed(
    state: &Arc<AppState>,
    params: SessionSetCompletedParams,
) -> Result<Value, RpcError> {
    let updated = state
        .storage
        .set_session_completed(&params.session_id, params.completed, unix_time_ms())
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("session not found: {}", params.session_id),
            )
        })?;

    let _ = state
        .events
        .publish_daemon_event(
            Some(&updated.session_id),
            DaemonEvent::SessionUpdated {
                session: Box::new(updated.clone()),
            },
        )
        .await;

    to_json_value(SessionSetCompletedResult { session: updated })
}

async fn handle_session_reorder(
    state: &Arc<AppState>,
    params: SessionReorderParams,
) -> Result<Value, RpcError> {
    let updated = state
        .storage
        .reorder_sessions(&params, unix_time_ms())
        .await?;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::SessionsReordered {
                scope: params.scope,
                workspace_id: params.workspace_id,
                project_id: params.project_id,
                orders: updated.clone(),
            },
        )
        .await;

    to_json_value(SessionReorderResult { updated })
}

async fn handle_session_stage_attachment(
    state: &Arc<AppState>,
    params: SessionStageAttachmentParams,
) -> Result<Value, RpcError> {
    validate_identifier_segment(&params.session_id, "session_id")?;
    let session = state.storage.get_session(&params.session_id).await?;
    if session.is_none() {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("session not found: {}", params.session_id),
        ));
    }

    let safe_name = sanitize_attachment_filename(&params.file_name)?;
    let b64 = params.data_base64.trim();
    if b64.len() > MAX_ATTACHMENT_BASE64_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!(
                "attachment base64 payload exceeds maximum length of {MAX_ATTACHMENT_BASE64_BYTES} bytes (got {})",
                b64.len()
            ),
        ));
    }

    let data_dir = state.data_dir.clone();
    let session_id = params.session_id;
    let b64_owned = b64.to_owned();
    let mime_type = params.mime_type;

    let staged = tokio::task::spawn_blocking(move || {
        stage_attachment_blocking(
            &data_dir,
            &session_id,
            &safe_name,
            &b64_owned,
            mime_type.as_deref(),
        )
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("stage attachment task failed: {err}"),
        )
    })??;

    to_json_value(staged)
}

/// 別プロセス・同一プロセスの両経路で、履歴と応答バッファへの格納前に実体化する。
pub(crate) async fn stage_agent_media(
    data_dir: Option<&Path>,
    session_id: &str,
    event: &mut nexum_contracts::NormalizedAgentEvent,
) {
    let nexum_contracts::NormalizedAgentEvent::TextDelta { delta, .. } = event else {
        return;
    };
    if !delta.starts_with("![](data:") || !delta.ends_with(')') || !delta.contains(";base64,") {
        return;
    }
    let raw = std::mem::take(delta);
    *delta = "\n\n[メディアを保存できませんでした]\n\n".to_owned();
    let Some(data_dir) = data_dir.map(Path::to_owned) else {
        return;
    };
    let session_id = session_id.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        validate_identifier_segment(&session_id, "session_id").ok()?;
        let (mime, data) = raw
            .strip_prefix("![](data:")?
            .strip_suffix(')')?
            .split_once(";base64,")?;
        if data.len() > MAX_ATTACHMENT_BASE64_BYTES {
            return None;
        }
        let name = match mime {
            "image/png" => "output.png",
            "image/jpeg" => "output.jpg",
            "image/webp" => "output.webp",
            "image/gif" => "output.gif",
            "video/mp4" => "output.mp4",
            "video/webm" => "output.webm",
            "video/quicktime" => "output.mov",
            "video/ogg" => "output.ogv",
            _ => return None,
        };
        let decoded = BASE64_STANDARD.decode(data).ok()?;
        if crate::fs_browser::detect_media_mime(&decoded) != Some(mime) {
            return None;
        }
        write_attachment(&data_dir, &session_id, name, &decoded, None).ok()
    })
    .await;
    if let Ok(Some(file)) = result {
        let path = file.staged_path.replace('\\', "/");
        *delta = format!("\n\n![](<{path}>)\n\n");
    }
}

fn stage_attachment_blocking(
    data_dir: &Path,
    session_id: &str,
    safe_name: &str,
    b64: &str,
    hinted_mime: Option<&str>,
) -> Result<StagedAttachment, RpcError> {
    let decoded = BASE64_STANDARD.decode(b64).map_err(|err| {
        RpcError::new(
            ErrorCode::InvalidParams,
            format!("invalid base64 attachment payload: {err}"),
        )
    })?;

    write_attachment(data_dir, session_id, safe_name, &decoded, hinted_mime)
}

fn write_attachment(
    data_dir: &Path,
    session_id: &str,
    safe_name: &str,
    decoded: &[u8],
    hinted_mime: Option<&str>,
) -> Result<StagedAttachment, RpcError> {
    if decoded.len() > MAX_ATTACHMENT_FILE_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!(
                "attachment exceeds maximum size of {} bytes (got {})",
                MAX_ATTACHMENT_FILE_BYTES,
                decoded.len()
            ),
        ));
    }

    let canonical_data_dir = fs::canonicalize(data_dir).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to canonicalize daemon data directory: {err}"),
        )
    })?;

    let attachments_root = data_dir.join("attachments");
    let canonical_root = ensure_verified_non_symlink_dir(
        &attachments_root,
        &canonical_data_dir.join("attachments"),
        "attachments root",
    )?;

    let session_dir = attachments_root.join(session_id);
    let canonical_session_dir = ensure_verified_non_symlink_dir(
        &session_dir,
        &canonical_root.join(session_id),
        "session attachments directory",
    )?;

    let existing_bytes = dir_total_bytes(&canonical_session_dir);
    let new_size = decoded.len() as u64;
    if existing_bytes.saturating_add(new_size) > MAX_SESSION_ATTACHMENTS_TOTAL_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!(
                "session attachments exceed total quota of {} bytes",
                MAX_SESSION_ATTACHMENTS_TOTAL_BYTES
            ),
        ));
    }

    let (kind, detected_mime) = detect_attachment_kind(decoded, hinted_mime, false);
    let attachment_id = new_id("att");
    let file_path = canonical_session_dir.join(format!("{attachment_id}_{safe_name}"));

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(0o600);

    let mut file = open_opts.open(&file_path).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to create staged attachment: {err}"),
        )
    })?;
    file.write_all(decoded).map_err(|err| {
        let _ = fs::remove_file(&file_path);
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to write staged attachment: {err}"),
        )
    })?;

    Ok(StagedAttachment {
        attachment_id,
        kind,
        display_name: safe_name.to_owned(),
        staged_path: nexum_core::security::strip_windows_verbatim_prefix(file_path)
            .to_string_lossy()
            .into_owned(),
        mime_type: detected_mime,
        byte_length: new_size,
    })
}

// -----------------------------------------------------------------------------
// PTY 削除・GitHub サマリ・使用量サマリ
// -----------------------------------------------------------------------------

async fn handle_pty_delete(
    state: &Arc<AppState>,
    params: PtyDeleteParams,
) -> Result<Value, RpcError> {
    let info = state
        .pty_manager
        .get_pty_info(&params.pty_id)
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("pty not found: {}", params.pty_id),
            )
        })?;

    if info.alive {
        if !params.force_kill {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!(
                    "pty '{}' is still running; pass force_kill=true to kill and delete",
                    params.pty_id
                ),
            ));
        }
        state.pty_manager.kill(&params.pty_id).await?;
    }

    state.pty_manager.remove_exited_pty(&params.pty_id);

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::PtyDeleted {
                pty_id: params.pty_id,
                workspace_id: info.workspace_id,
            },
        )
        .await;

    to_json_value(PtyDeleteResult { deleted: true })
}

async fn handle_github_summary(
    state: &Arc<AppState>,
    params: GithubSummaryParams,
) -> Result<Value, RpcError> {
    let workspace = state
        .storage
        .get_workspace(&params.workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {}", params.workspace_id),
            )
        })?;

    let result = state.github_service.summarize(&workspace, &params).await;
    to_json_value(result)
}

async fn handle_usage_summary(
    state: &Arc<AppState>,
    params: UsageSummaryParams,
) -> Result<Value, RpcError> {
    let result = crate::usage::build_usage_summary(state, params).await?;
    to_json_value(result)
}

// -----------------------------------------------------------------------------
// `session.send_turn` 添付解決・安全検証・プロンプト整形ヘルパー
// -----------------------------------------------------------------------------

/// `session.send_turn` に渡された `PromptAttachmentInput` 配列を安全検証し、
/// `UserMessage` 保存用の `Vec<StagedAttachment>` とドライバーへ前置する `<attached_context>` を構築する。
pub(crate) async fn resolve_turn_attachments(
    state: &Arc<AppState>,
    session_id: &str,
    inputs: &[PromptAttachmentInput],
) -> Result<(Vec<StagedAttachment>, Option<String>), RpcError> {
    if inputs.is_empty() {
        return Ok((Vec::new(), None));
    }
    if inputs.len() > MAX_TURN_ATTACHMENTS_COUNT {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!(
                "too many attachments in a single turn (max {MAX_TURN_ATTACHMENTS_COUNT}, got {})",
                inputs.len()
            ),
        ));
    }

    validate_identifier_segment(session_id, "session_id")?;

    let workspaces = state.storage.list_workspaces().await?;
    let mut allowed_host_roots: Vec<PathBuf> = workspaces
        .iter()
        .filter_map(|ws| fs::canonicalize(&ws.root_path).ok())
        .collect();
    if inputs
        .iter()
        .any(|input| matches!(input, PromptAttachmentInput::HostPath { .. }))
        && let Some(session) = state.storage.get_session(session_id).await?
        && let ExecutionTarget::Local { working_dir } = session.target
    {
        allowed_host_roots.extend(
            std::iter::once(working_dir)
                .chain(session.worktree_path)
                .filter_map(|dir| fs::canonicalize(dir).ok())
                .filter(|dir| dir.is_dir()),
        );
    }
    let mut git_workspaces = workspaces.iter().filter(|ws| ws.is_git_repo);

    // `data_dir` の canonicalize は失敗時フェイルクローズ。
    let canonical_data_dir = fs::canonicalize(&state.data_dir).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to canonicalize daemon data directory: {err}"),
        )
    })?;
    let managed_root = canonical_data_dir.join("worktrees");
    allowed_host_roots.push(managed_root.clone());
    let canonical_session_attachments_dir =
        resolve_verified_session_attachments_dir(&state.data_dir, &canonical_data_dir, session_id)?;
    if let Some(ref dir) = canonical_session_attachments_dir {
        allowed_host_roots.push(dir.clone());
    }

    let mut resolved: Vec<StagedAttachment> = Vec::with_capacity(inputs.len());
    let mut total_bytes: u64 = 0;

    for input in inputs {
        match input {
            PromptAttachmentInput::Staged { attachment_id } => {
                validate_staged_attachment_id(attachment_id)?;
                let Some(ref canon_dir) = canonical_session_attachments_dir else {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        format!("staged attachment not found: {attachment_id}"),
                    ));
                };
                let prefix = format!("{attachment_id}_");
                let mut matched_path: Option<PathBuf> = None;
                if let Ok(entries) = fs::read_dir(canon_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with(&prefix) {
                            matched_path = Some(entry.path());
                            break;
                        }
                    }
                }
                let Some(file_path) = matched_path else {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        format!("staged attachment not found in session: {attachment_id}"),
                    ));
                };
                let link_meta = fs::symlink_metadata(&file_path).map_err(|err| {
                    RpcError::new(
                        ErrorCode::PathDenied,
                        format!("cannot inspect staged attachment metadata: {err}"),
                    )
                })?;
                if link_meta.file_type().is_symlink() || !link_meta.is_file() {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "staged attachment must be a regular non-symlink file",
                    ));
                }
                let canon_file = fs::canonicalize(&file_path).map_err(|err| {
                    RpcError::new(
                        ErrorCode::PathDenied,
                        format!("cannot resolve staged attachment: {err}"),
                    )
                })?;
                if canon_file.parent() != Some(canon_dir.as_path()) || !canon_file.is_file() {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "staged attachment escapes session boundary",
                    ));
                }
                let meta = fs::metadata(&canon_file).map_err(|err| {
                    RpcError::new(
                        ErrorCode::InternalError,
                        format!("failed to read attachment metadata: {err}"),
                    )
                })?;
                if !meta.is_file() {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "staged attachment is not a regular file",
                    ));
                }
                let byte_length = meta.len();
                total_bytes = total_bytes.saturating_add(byte_length);
                if total_bytes > MAX_TURN_ATTACHMENTS_TOTAL_BYTES {
                    return Err(RpcError::new(
                        ErrorCode::InvalidParams,
                        format!(
                            "total attachment size exceeds {} bytes",
                            MAX_TURN_ATTACHMENTS_TOTAL_BYTES
                        ),
                    ));
                }

                let file_name = canon_file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(attachment_id);
                let display_name = file_name
                    .strip_prefix(&prefix)
                    .unwrap_or(file_name)
                    .to_owned();
                let probe = read_prefix_bytes(&canon_file, 4096);
                let (kind, mime_type) = detect_attachment_kind(&probe, None, true);

                resolved.push(StagedAttachment {
                    attachment_id: attachment_id.clone(),
                    kind,
                    display_name,
                    staged_path: nexum_core::security::strip_windows_verbatim_prefix(canon_file)
                        .to_string_lossy()
                        .into_owned(),
                    mime_type,
                    byte_length,
                });
            }
            PromptAttachmentInput::HostPath { path, kind } => {
                validate_raw_host_attachment_path(path)?;
                let canon_path = fs::canonicalize(path).map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        RpcError::new(
                            ErrorCode::NotFound,
                            format!("host attachment path not found: {path}"),
                        )
                    } else {
                        RpcError::new(
                            ErrorCode::PathDenied,
                            format!("cannot access host attachment path: {err}"),
                        )
                    }
                })?;

                validate_raw_host_attachment_path(
                    &nexum_core::security::strip_windows_verbatim_prefix(canon_path.clone())
                        .to_string_lossy(),
                )?;
                // `<data_dir>` 配下の秘密ファイル群（daemon.token, state.db, daemon.json 等）および
                // 他セッションの `attachments/<other>`・`scratch/<other>` を無条件遮断する。
                // `<data_dir>` 内で許可されるのは自セッションの `attachments/<session_id>` と
                // 登録済みワークスペース/worktrees 配下のみ。
                if path_is_within(&canon_path, &canonical_data_dir) {
                    let in_own_attachments = canonical_session_attachments_dir
                        .as_deref()
                        .is_some_and(|own| path_is_within(&canon_path, own));
                    let in_worktrees = path_is_within(&canon_path, &managed_root);
                    if !in_own_attachments && !in_worktrees {
                        return Err(RpcError::new(
                            ErrorCode::PathDenied,
                            "host attachment path inside daemon data directory is denied",
                        ));
                    }
                }

                // 既知のルート外でのみ Git を照会し、同じターンでは一覧を再利用する。
                while !allowed_host_roots
                    .iter()
                    .any(|root| path_is_within(&canon_path, root))
                {
                    let Some(ws) = git_workspaces.next() else {
                        return Err(RpcError::new(
                            ErrorCode::PathDenied,
                            "host attachment path is outside registered workspace boundaries",
                        ));
                    };
                    if let Ok(list) = state
                        .worktrees
                        .list_worktrees(Path::new(&ws.root_path))
                        .await
                    {
                        allowed_host_roots.extend(
                            list.into_iter()
                                .filter_map(|wt| fs::canonicalize(wt.path).ok())
                                .filter(|dir| dir.is_dir()),
                        );
                    }
                }

                let meta = fs::metadata(&canon_path).map_err(|err| {
                    RpcError::new(
                        ErrorCode::PathDenied,
                        format!("cannot read host attachment metadata: {err}"),
                    )
                })?;
                if !meta.is_file() && !meta.is_dir() {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "host attachment path must be a regular file or directory",
                    ));
                }
                let effective_kind = if meta.is_dir() {
                    PromptAttachmentKind::Directory
                } else {
                    *kind
                };
                let byte_length = if meta.is_file() { meta.len() } else { 0 };
                total_bytes = total_bytes.saturating_add(byte_length);
                if total_bytes > MAX_TURN_ATTACHMENTS_TOTAL_BYTES {
                    return Err(RpcError::new(
                        ErrorCode::InvalidParams,
                        format!(
                            "total attachment size exceeds {} bytes",
                            MAX_TURN_ATTACHMENTS_TOTAL_BYTES
                        ),
                    ));
                }

                let display_name = canon_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("attachment")
                    .to_owned();

                let mime_type = if meta.is_file() {
                    detect_attachment_kind(&read_prefix_bytes(&canon_path, 4096), None, true).1
                } else {
                    None
                };
                resolved.push(StagedAttachment {
                    attachment_id: new_id("host"),
                    kind: effective_kind,
                    display_name,
                    staged_path: nexum_core::security::strip_windows_verbatim_prefix(canon_path)
                        .to_string_lossy()
                        .into_owned(),
                    mime_type,
                    byte_length,
                });
            }
        }
    }

    let context_block = build_attached_context_block(&resolved);
    Ok((resolved, Some(context_block)))
}

fn build_attached_context_block(attachments: &[StagedAttachment]) -> String {
    let mut out = String::from("<attached_context>\n");
    for att in attachments {
        let kind_str = match att.kind {
            PromptAttachmentKind::Image => "image",
            PromptAttachmentKind::TextFile => "text_file",
            PromptAttachmentKind::BinaryFile => "binary_file",
            PromptAttachmentKind::Directory => "directory",
        };
        out.push_str(&format!(
            "- [{}] name=\"{}\" bytes={} path=\"{}\"",
            kind_str, att.display_name, att.byte_length, att.staged_path
        ));
        if let Some(mime) = att.mime_type.as_deref() {
            out.push_str(&format!(" mime=\"{mime}\""));
        }
        out.push('\n');

        if att.kind == PromptAttachmentKind::TextFile
            && att.byte_length <= MAX_INLINE_TEXT_ATTACHMENT_BYTES as u64
            && let Ok(file) = fs::File::open(&att.staged_path)
        {
            let mut bytes = Vec::new();
            let limit = (MAX_INLINE_TEXT_ATTACHMENT_BYTES + 1) as u64;
            if file.take(limit).read_to_end(&mut bytes).is_ok()
                && bytes.len() <= MAX_INLINE_TEXT_ATTACHMENT_BYTES
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                out.push_str("  ```\n");
                out.push_str(text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("  ```\n");
            }
        }
    }
    out.push_str("</attached_context>\n\n");
    out
}

// -----------------------------------------------------------------------------
// サニタイズ・境界チェックヘルパー
// -----------------------------------------------------------------------------

fn validate_identifier_segment(id: &str, field: &str) -> Result<(), RpcError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            format!("invalid {field}: contains disallowed characters"),
        ));
    }
    Ok(())
}

fn validate_staged_attachment_id(id: &str) -> Result<(), RpcError> {
    let valid = id.len() == 36
        && id.starts_with("att_")
        && id.as_bytes()[4..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
    if !valid {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "invalid attachment_id format: expected 'att_' followed by 32 lowercase hex characters",
        ));
    }
    Ok(())
}

fn ensure_verified_non_symlink_dir(
    dir: &Path,
    expected_canonical: &Path,
    label: &str,
) -> Result<PathBuf, RpcError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(RpcError::new(
                    ErrorCode::PathDenied,
                    format!("{label} must be a non-symlink directory"),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            auth::ensure_private_dir(dir).map_err(|create_err| {
                RpcError::new(
                    ErrorCode::InternalError,
                    format!("failed to prepare {label}: {create_err}"),
                )
            })?;
        }
        Err(err) => {
            return Err(RpcError::new(
                ErrorCode::PathDenied,
                format!("cannot inspect {label}: {err}"),
            ));
        }
    }

    let post_meta = fs::symlink_metadata(dir).map_err(|err| {
        RpcError::new(
            ErrorCode::PathDenied,
            format!("cannot verify {label} metadata: {err}"),
        )
    })?;
    if post_meta.file_type().is_symlink() || !post_meta.is_dir() {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            format!("{label} must be a non-symlink directory"),
        ));
    }

    let canonical = fs::canonicalize(dir).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to canonicalize {label}: {err}"),
        )
    })?;
    if canonical != expected_canonical {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            format!("{label} escaped expected boundary"),
        ));
    }
    Ok(canonical)
}

fn resolve_verified_session_attachments_dir(
    data_dir: &Path,
    canonical_data_dir: &Path,
    session_id: &str,
) -> Result<Option<PathBuf>, RpcError> {
    let attachments_root = data_dir.join("attachments");
    match fs::symlink_metadata(&attachments_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(RpcError::new(
                    ErrorCode::PathDenied,
                    "attachments root must be a non-symlink directory",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RpcError::new(
                ErrorCode::PathDenied,
                format!("cannot inspect attachments root: {err}"),
            ));
        }
    }
    let canonical_root = fs::canonicalize(&attachments_root).map_err(|err| {
        RpcError::new(
            ErrorCode::PathDenied,
            format!("cannot canonicalize attachments root: {err}"),
        )
    })?;
    if canonical_root != canonical_data_dir.join("attachments") {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "attachments root escaped daemon data directory",
        ));
    }

    let session_dir = attachments_root.join(session_id);
    match fs::symlink_metadata(&session_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(RpcError::new(
                    ErrorCode::PathDenied,
                    "session attachments directory must be a non-symlink directory",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RpcError::new(
                ErrorCode::PathDenied,
                format!("cannot inspect session attachments directory: {err}"),
            ));
        }
    }
    let canonical_session_dir = fs::canonicalize(&session_dir).map_err(|err| {
        RpcError::new(
            ErrorCode::PathDenied,
            format!("cannot canonicalize session attachments directory: {err}"),
        )
    })?;
    if canonical_session_dir != canonical_root.join(session_id) {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "session attachments directory escaped boundary",
        ));
    }
    Ok(Some(canonical_session_dir))
}

fn sanitize_attachment_filename(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "file_name must not be empty",
        ));
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "file_name contains disallowed path traversal or control characters",
        ));
    }
    if trimmed.starts_with('.') {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "file_name must not start with '.'",
        ));
    }

    let base = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| RpcError::new(ErrorCode::PathDenied, "invalid file_name"))?;

    let stem_upper = base
        .split('.')
        .next()
        .unwrap_or(base)
        .trim()
        .to_ascii_uppercase();
    if is_windows_reserved_device_name(&stem_upper) {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "file_name uses a reserved device name",
        ));
    }

    let truncated: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') || is_japanese_char(ch) {
                ch
            } else {
                '_'
            }
        })
        .take(MAX_ATTACHMENT_FILENAME_CHARS)
        .collect();
    let sanitized = truncated
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_owned();

    let sanitized_stem_upper = sanitized
        .split('.')
        .next()
        .unwrap_or(&sanitized)
        .trim()
        .to_ascii_uppercase();
    if sanitized.is_empty()
        || sanitized.starts_with('.')
        || is_windows_reserved_device_name(&sanitized_stem_upper)
    {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "sanitized file_name is invalid",
        ));
    }
    Ok(sanitized)
}

fn is_windows_reserved_device_name(upper: &str) -> bool {
    matches!(
        upper,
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

fn is_japanese_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309F | 0x30A0..=0x30FF | 0x4E00..=0x9FFF | 0xFF66..=0xFF9F
    )
}

fn validate_raw_host_attachment_path(raw: &str) -> Result<(), RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "host attachment path is empty or contains control characters",
        ));
    }
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "UNC or device namespace paths are denied",
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("file://") {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "file:// URI is not permitted for host_path attachments",
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(RpcError::new(
            ErrorCode::PathDenied,
            "host attachment path must be an absolute path",
        ));
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(RpcError::new(
                    ErrorCode::PathDenied,
                    "parent directory traversal ('..') is denied",
                ));
            }
            Component::Normal(segment) => {
                let seg_str = segment.to_string_lossy();
                if seg_str.contains(':') {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "alternate data streams are denied",
                    ));
                }
                let stem_upper = seg_str
                    .split('.')
                    .next()
                    .unwrap_or(&seg_str)
                    .trim()
                    .to_ascii_uppercase();
                if is_windows_reserved_device_name(&stem_upper) {
                    return Err(RpcError::new(
                        ErrorCode::PathDenied,
                        "host attachment path uses a reserved device name",
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn is_valid_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

fn detect_attachment_kind(
    bytes: &[u8],
    hinted_mime: Option<&str>,
    is_prefix: bool,
) -> (PromptAttachmentKind, Option<String>) {
    if let Some(mime) = crate::fs_browser::detect_media_mime(bytes) {
        let kind = if mime.starts_with("image/") {
            PromptAttachmentKind::Image
        } else {
            PromptAttachmentKind::BinaryFile
        };
        return (kind, Some(mime.to_owned()));
    }
    let safe_mime = hinted_mime
        .map(str::trim)
        .filter(|m| !m.is_empty() && m.len() <= 120 && !m.chars().any(char::is_control))
        .map(str::to_owned);

    let utf8_ok = if is_prefix {
        is_valid_utf8_prefix(bytes)
    } else {
        std::str::from_utf8(bytes).is_ok()
    };

    if !bytes.contains(&0) && utf8_ok {
        (
            PromptAttachmentKind::TextFile,
            safe_mime.or_else(|| Some("text/plain".to_owned())),
        )
    } else {
        (
            PromptAttachmentKind::BinaryFile,
            safe_mime.or_else(|| Some("application/octet-stream".to_owned())),
        )
    }
}

fn read_prefix_bytes(path: &Path, max_len: usize) -> Vec<u8> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = Vec::with_capacity(max_len.min(4096));
    let _ = file.take(max_len as u64).read_to_end(&mut buf);
    buf
}

fn dir_total_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .fold(0u64, u64::saturating_add)
}

fn remove_session_attachments_dir(data_dir: &Path, session_id: &str) {
    remove_verified_session_subdir(data_dir, "attachments", session_id);
}

fn remove_session_scratch_dir(data_dir: &Path, session_id: &str) {
    remove_verified_session_subdir(data_dir, "scratch", session_id);
}

fn remove_verified_session_subdir(data_dir: &Path, subdir_name: &str, session_id: &str) {
    if validate_identifier_segment(session_id, "session_id").is_err() {
        return;
    }
    let Ok(canonical_data_dir) = fs::canonicalize(data_dir) else {
        return;
    };
    let root = data_dir.join(subdir_name);
    let Ok(root_meta) = fs::symlink_metadata(&root) else {
        return;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return;
    }
    let Ok(canon_root) = fs::canonicalize(&root) else {
        return;
    };
    if canon_root != canonical_data_dir.join(subdir_name) {
        return;
    }

    let target = root.join(session_id);
    let Ok(target_meta) = fs::symlink_metadata(&target) else {
        return;
    };
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return;
    }
    let Ok(canon_target) = fs::canonicalize(&target) else {
        return;
    };
    if canon_target == canon_root.join(session_id) {
        let _ = fs::remove_dir_all(&canon_target);
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    let value = params
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing required params object"))?;
    serde_json::from_value(value)
        .map_err(|err| RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}")))
}

fn parse_optional_params<T: DeserializeOwned + Default>(
    params: Option<Value>,
) -> Result<T, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value).map_err(|err| {
            RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}"))
        }),
    }
}

fn to_json_value<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize RPC result: {err}"),
        )
    })
}

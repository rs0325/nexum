//! 軸 3a: 7 ネイティブツール実行器と `ExecutionTarget` 境界閉じ込め。
//!
//! 組み込み 7 ツール（`fs_read`, `fs_edit`, `fs_list`, `code_search`, `shell_exec`,
//! `ask_user`, `subagent_spawn`）を提供する。
//! すべてのファイル・シェル操作は `nexum_core::security` の境界検証を通過させ、
//! `fs_read` に限り対象セッション自身の `scratch_dir` 配下を読取専用許可する。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use glob::Pattern;
use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, BuiltinToolKind,
    ErrorCode, ExecutionTarget,
};
use nexum_core::driver::DriverError;
use nexum_core::lease::{RemoteExecOutput, RemoteTargetExecPort};
use nexum_core::security::{
    sanitize_plan_cli_env, strip_windows_verbatim_prefix, validate_confined_workdir,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use walkdir::{DirEntry, WalkDir};

use crate::ports::{
    AttentionBridge, AttentionRequest, HarnessError, SubagentSpawnRequest, SubagentSpawner,
    ToolCallRequest, ToolDefinition, ToolExecutionOutput, ToolExecutor,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_READ_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REMOTE_WRITE_BYTES: usize = 4 * 1024 * 1024;
const REMOTE_WRITE_B64_CHUNK_LEN: usize = 32 * 1024;
const MAX_LIST_ENTRIES: usize = 500;
const DEFAULT_LIST_MAX_DEPTH: usize = 4;
const MAX_LIST_DEPTH: usize = 16;
const DEFAULT_SEARCH_MAX_RESULTS: usize = 100;
const MAX_SEARCH_RESULTS: usize = 1000;
const DEFAULT_SHELL_TIMEOUT_MS: u64 = 30_000;
const MAX_SHELL_TIMEOUT_MS: u64 = 300_000;
const MAX_SHELL_OUTPUT_BYTES: usize = 256 * 1024;
const STREAM_DRAIN_GRACE: Duration = Duration::from_millis(200);

type StreamBuffer = Arc<Mutex<(Vec<u8>, bool)>>;

enum SearchTarget {
    File(PathBuf),
    Directory(PathBuf),
}

const IGNORED_DIRS: &[&str] = &[".git", "node_modules", "target"];

/// 実行中サブプロセス PID を `HashSet<u32>` へ登録し、スコープ終了時に確実に除去する RAII ガード。
pub(crate) struct TrackedPidGuard {
    entry: Option<(Arc<Mutex<HashSet<u32>>>, u32)>,
}

impl TrackedPidGuard {
    pub(crate) fn register(store: &Option<Arc<Mutex<HashSet<u32>>>>, pid: Option<u32>) -> Self {
        let Some(store) = store else {
            return Self { entry: None };
        };
        let Some(pid) = pid.filter(|&p| p != 0) else {
            return Self { entry: None };
        };
        store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(pid);
        Self {
            entry: Some((Arc::clone(store), pid)),
        }
    }
}

impl Drop for TrackedPidGuard {
    fn drop(&mut self) {
        if let Some((store, pid)) = self.entry.take() {
            store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&pid);
        }
    }
}

/// ツール実行コンテキスト。
#[derive(Clone)]
pub struct ToolExecutionContext {
    pub workspace_root: PathBuf,
    pub working_dir: PathBuf,
    pub target: ExecutionTarget,
    /// 当該セッション専用のスクラッチディレクトリ（`fs_read` のみ読取専用許可、`fs_edit` 不可）。
    pub scratch_dir: Option<PathBuf>,
    /// 当該セッション専用のプロンプト添付ディレクトリ（`fs_read` のみ読取専用許可、`fs_edit` 不可）。
    pub attachments_dir: Option<PathBuf>,
    pub attention_bridge: Option<Arc<dyn AttentionBridge>>,
    pub subagent_spawner: Option<Arc<dyn SubagentSpawner>>,
    /// `shell_exec` の逐次出力配信チャネル `(call_id, chunk)`。
    pub output_delta_tx: Option<mpsc::UnboundedSender<(String, String)>>,
    /// `ask_user` 等で Attention 起票時に紐づけるアクティブターン ID。
    pub turn_id: Option<String>,
    /// `ExecutionTarget::SshLease` 向けフェンシング付きリモート実行ポート。
    pub remote_exec_port: Option<Arc<dyn RemoteTargetExecPort>>,
    /// `ExecutionTarget::SshLease` の実リーススコープ（未指定時はリモート実行ポート側で `lease_id` から解決）。
    pub lease_scope: Option<String>,
    /// リソースモニター用に `shell_exec` 子プロセス PID を追跡する共有集合。
    pub tracked_pids: Option<Arc<Mutex<HashSet<u32>>>>,
}

impl ToolExecutionContext {
    /// ローカル実行用の最小コンテキストを構築する。
    pub fn local(workspace_root: PathBuf, working_dir: PathBuf) -> Self {
        let target = ExecutionTarget::Local {
            working_dir: working_dir.to_string_lossy().into_owned(),
        };
        Self {
            workspace_root,
            working_dir,
            target,
            scratch_dir: None,
            attachments_dir: None,
            attention_bridge: None,
            subagent_spawner: None,
            output_delta_tx: None,
            turn_id: None,
            remote_exec_port: None,
            lease_scope: None,
            tracked_pids: None,
        }
    }

    fn allowed_workspace_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.workspace_root.clone()];
        if self.working_dir != self.workspace_root {
            roots.push(self.working_dir.clone());
        }
        roots
    }
}

/// `BuiltinToolKind` を標準ツール名文字列へ変換する。
pub fn builtin_tool_name(kind: BuiltinToolKind) -> &'static str {
    match kind {
        BuiltinToolKind::FsRead => "fs_read",
        BuiltinToolKind::FsEdit => "fs_edit",
        BuiltinToolKind::FsList => "fs_list",
        BuiltinToolKind::CodeSearch => "code_search",
        BuiltinToolKind::ShellExec => "shell_exec",
        BuiltinToolKind::AskUser => "ask_user",
        BuiltinToolKind::SubagentSpawn => "subagent_spawn",
        BuiltinToolKind::InboxTask => "inbox_task",
    }
}

/// 有効化された組み込みツールの JSON Schema 付き `ToolDefinition` 一覧を生成する。
pub fn builtin_tool_definitions(enabled: &[BuiltinToolKind]) -> Vec<ToolDefinition> {
    enabled
        .iter()
        .map(|kind| match kind {
            BuiltinToolKind::FsRead => ToolDefinition {
                name: "fs_read".to_owned(),
                description: "Read a UTF-8 text file within the workspace (or the current session scratch directory).".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path relative to working_dir or absolute path inside allowed boundary." },
                        "start_line": { "type": "integer", "minimum": 1, "description": "Optional 1-based inclusive start line." },
                        "end_line": { "type": "integer", "minimum": 1, "description": "Optional 1-based inclusive end line." }
                    },
                    "required": ["path"]
                }),
            },
            BuiltinToolKind::FsEdit => ToolDefinition {
                name: "fs_edit".to_owned(),
                description: "Create or edit a text file within the workspace boundary.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path relative to working_dir or absolute path inside workspace." },
                        "old_text": { "type": "string", "description": "Optional existing text snippet to replace. If omitted, replaces full file content." },
                        "new_text": { "type": "string", "description": "Replacement text or full file content." },
                        "create_if_missing": { "type": "boolean", "description": "Allow creating the file and parent directories if missing." }
                    },
                    "required": ["path", "new_text"]
                }),
            },
            BuiltinToolKind::FsList => ToolDefinition {
                name: "fs_list".to_owned(),
                description: "List files and directories inside the workspace.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Optional directory path relative to working_dir." },
                        "max_depth": { "type": "integer", "minimum": 1, "maximum": 16, "description": "Maximum traversal depth." },
                        "glob": { "type": "string", "description": "Optional glob pattern to filter relative paths." }
                    }
                }),
            },
            BuiltinToolKind::CodeSearch => ToolDefinition {
                name: "code_search".to_owned(),
                description: "Search text or regex patterns across text files in the workspace.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Substring or regex pattern to search." },
                        "path": { "type": "string", "description": "Optional subdirectory or file path within the workspace." },
                        "is_regex": { "type": "boolean", "description": "Interpret pattern as a regular expression when true." },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum number of matching lines to return." }
                    },
                    "required": ["pattern"]
                }),
            },
            BuiltinToolKind::ShellExec => ToolDefinition {
                name: "shell_exec".to_owned(),
                description: "Execute a shell command inside the workspace with sanitized environment variables.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute." },
                        "cwd": { "type": "string", "description": "Optional working directory inside the workspace." },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "description": "Execution timeout in milliseconds." }
                    },
                    "required": ["command"]
                }),
            },
            BuiltinToolKind::AskUser => ToolDefinition {
                name: "ask_user".to_owned(),
                description: "Ask the user a clarification question via the Attention Queue and wait for an answer.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "question": { "type": "string", "description": "Question prompt for the user." },
                        "options": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional list of suggested choices."
                        }
                    },
                    "required": ["question"]
                }),
            },
            BuiltinToolKind::SubagentSpawn => ToolDefinition {
                name: "subagent_spawn".to_owned(),
                description: "Spawn a child agent session for a specialized role and wait for its summary.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "role": { "type": "string", "description": "Role name for the child session." },
                        "prompt": { "type": "string", "description": "Task prompt for the child session." },
                        "title": { "type": "string", "description": "Optional display title for the child session." }
                    },
                    "required": ["role", "prompt"]
                }),
            },
            BuiltinToolKind::InboxTask => ToolDefinition {
                name: "inbox_task".to_owned(),
                description: "Post a confirmation or follow-up task to the Triage Inbox. Non-blocking by default; set wait_for_response=true to wait for the user's answer.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "Short task title shown in the Triage Inbox." },
                        "description": { "type": "string", "description": "Optional detailed context or checklist for the user." },
                        "options": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional list of quick-action option labels."
                        },
                        "wait_for_response": {
                            "type": "boolean",
                            "description": "When true, pause and wait for the user's response. Defaults to false (non-blocking)."
                        }
                    },
                    "required": ["title"]
                }),
            },
        })
        .collect()
}

/// 7 ネイティブツールを実行する `ToolExecutor` 実装。
pub struct BuiltinToolExecutor {
    context: ToolExecutionContext,
    enabled_tools: Vec<BuiltinToolKind>,
}

impl BuiltinToolExecutor {
    /// 指定されたコンテキストと有効ツール一覧で実行器を構築する。
    pub fn new(context: ToolExecutionContext, enabled_tools: Vec<BuiltinToolKind>) -> Self {
        Self {
            context,
            enabled_tools,
        }
    }

    /// 全組み込みツールを有効化した実行器を構築する。
    pub fn with_all_tools(context: ToolExecutionContext) -> Self {
        Self::new(
            context,
            vec![
                BuiltinToolKind::FsRead,
                BuiltinToolKind::FsEdit,
                BuiltinToolKind::FsList,
                BuiltinToolKind::CodeSearch,
                BuiltinToolKind::ShellExec,
                BuiltinToolKind::AskUser,
                BuiltinToolKind::SubagentSpawn,
                BuiltinToolKind::InboxTask,
            ],
        )
    }

    fn ensure_target_supported(&self) -> Result<(), HarnessError> {
        match &self.context.target {
            ExecutionTarget::Local { .. } => Ok(()),
            ExecutionTarget::SshLease { target_id, .. } => {
                if self.context.remote_exec_port.is_some() {
                    Ok(())
                } else {
                    Err(HarnessError::UnsupportedTarget(format!(
                        "SSH lease execution target '{target_id}' requires a configured remote_exec_port"
                    )))
                }
            }
        }
    }

    async fn exec_remote_fenced(
        &self,
        command: &str,
        cwd_override: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<RemoteExecOutput, HarnessError> {
        let ExecutionTarget::SshLease {
            target_id,
            os_user,
            working_dir,
            lease,
        } = &self.context.target
        else {
            return Err(HarnessError::Internal(
                "exec_remote_fenced called for non-SshLease target".to_owned(),
            ));
        };
        let port = self.context.remote_exec_port.as_ref().ok_or_else(|| {
            HarnessError::UnsupportedTarget(format!(
                "SSH lease execution target '{target_id}' requires a configured remote_exec_port"
            ))
        })?;
        let effective_cwd = match cwd_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => Some(resolve_remote_path(working_dir, c)?),
            None => Some(normalize_remote_working_dir(working_dir)?),
        };
        let effective_scope = self
            .context
            .lease_scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("*");
        port.exec_fenced(
            target_id,
            os_user,
            effective_scope,
            lease,
            command,
            effective_cwd.as_deref(),
            timeout_ms,
        )
        .await
        .map_err(|err| match err {
            DriverError::Coded {
                code: ErrorCode::LeaseFencingRejected,
                message,
            } => HarnessError::LeaseFencingRejected(message),
            other => HarnessError::ToolExecutionFailed(other.to_string()),
        })
    }

    async fn write_remote_file_atomic(
        &self,
        quoted_path: &str,
        content: &[u8],
        create_if_missing: bool,
    ) -> Result<(), HarnessError> {
        let prep_check = if create_if_missing {
            format!("mkdir -p -- \"$(dirname -- {quoted_path})\"")
        } else {
            format!("test -f {quoted_path}")
        };

        if content.is_empty() {
            let cmd = format!(
                "{prep_check} && dir=$(dirname -- {quoted_path}) && \
                 tmp=$(mktemp \"$dir/.nexum_edit.XXXXXX\") && \
                 trap 'rm -f -- \"$tmp\"' EXIT && \
                 : > \"$tmp\" && mv -f -- \"$tmp\" {quoted_path} && trap - EXIT"
            );
            let out = self.exec_remote_fenced(&cmd, None, None).await?;
            if out.exit_code != 0 {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "remote fs_edit failed (exit {}): {}",
                    out.exit_code,
                    out.stderr.trim()
                )));
            }
            return Ok(());
        }

        let b64 = encode_base64(content);
        if b64.len() <= REMOTE_WRITE_B64_CHUNK_LEN {
            let cmd = format!(
                "{prep_check} && dir=$(dirname -- {quoted_path}) && \
                 tmp=$(mktemp \"$dir/.nexum_edit.XXXXXX\") && \
                 trap 'rm -f -- \"$tmp\"' EXIT && \
                 printf '%s' '{b64}' | base64 -d > \"$tmp\" && \
                 mv -f -- \"$tmp\" {quoted_path} && trap - EXIT"
            );
            let out = self.exec_remote_fenced(&cmd, None, None).await?;
            if out.exit_code != 0 {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "remote fs_edit failed (exit {}): {}",
                    out.exit_code,
                    out.stderr.trim()
                )));
            }
            return Ok(());
        }

        // 大容量ファイルは ARG_MAX (E2BIG) 回避のため Base64 チャンク分割で一時ファイルへ追記後、アトミック置換する。
        let init_cmd = format!(
            "{prep_check} && dir=$(dirname -- {quoted_path}) && mktemp \"$dir/.nexum_edit_b64.XXXXXX\""
        );
        let init_out = self.exec_remote_fenced(&init_cmd, None, None).await?;
        if init_out.exit_code != 0 {
            return Err(HarnessError::ToolExecutionFailed(format!(
                "remote fs_edit failed to create temp file (exit {}): {}",
                init_out.exit_code,
                init_out.stderr.trim()
            )));
        }
        let tmp_b64 = init_out.stdout.trim().to_owned();
        if tmp_b64.is_empty() || tmp_b64.chars().any(char::is_control) {
            return Err(HarnessError::ToolExecutionFailed(
                "remote fs_edit returned invalid temp file path".to_owned(),
            ));
        }
        let quoted_tmp_b64 = shell_single_quote(&tmp_b64);

        for chunk in b64.as_bytes().chunks(REMOTE_WRITE_B64_CHUNK_LEN) {
            let chunk_str = std::str::from_utf8(chunk)
                .map_err(|err| HarnessError::Internal(err.to_string()))?;
            let append_cmd = format!("printf '%s' '{chunk_str}' >> {quoted_tmp_b64}");
            let append_out = self.exec_remote_fenced(&append_cmd, None, None).await;
            let failed = match append_out {
                Ok(o) if o.exit_code == 0 => None,
                Ok(o) => Some(HarnessError::ToolExecutionFailed(format!(
                    "remote fs_edit chunk write failed (exit {}): {}",
                    o.exit_code,
                    o.stderr.trim()
                ))),
                Err(err) => Some(err),
            };
            if let Some(err) = failed {
                let _ = self
                    .exec_remote_fenced(&format!("rm -f -- {quoted_tmp_b64}"), None, None)
                    .await;
                return Err(err);
            }
        }

        let finalize_cmd = format!(
            "dir=$(dirname -- {quoted_path}) && \
             tmp=$(mktemp \"$dir/.nexum_edit.XXXXXX\") && \
             trap 'rm -f -- \"$tmp\" {quoted_tmp_b64}' EXIT && \
             base64 -d < {quoted_tmp_b64} > \"$tmp\" && \
             mv -f -- \"$tmp\" {quoted_path} && \
             rm -f -- {quoted_tmp_b64} && trap - EXIT"
        );
        let fin_out = self.exec_remote_fenced(&finalize_cmd, None, None).await?;
        if fin_out.exit_code != 0 {
            let _ = self
                .exec_remote_fenced(&format!("rm -f -- {quoted_tmp_b64}"), None, None)
                .await;
            return Err(HarnessError::ToolExecutionFailed(format!(
                "remote fs_edit finalize failed (exit {}): {}",
                fin_out.exit_code,
                fin_out.stderr.trim()
            )));
        }
        Ok(())
    }

    fn is_enabled(&self, kind: BuiltinToolKind) -> bool {
        self.enabled_tools.contains(&kind)
    }

    fn resolve_candidate_path(&self, raw: &str) -> Result<PathBuf, HarnessError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(HarnessError::PathDenied(
                "path must not be empty".to_owned(),
            ));
        }
        let path = PathBuf::from(trimmed);
        reject_reserved_device_names(&path, trimmed)?;
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.context.working_dir.join(path))
        }
    }

    fn canonical_allowed_roots(&self, include_scratch: bool) -> Vec<PathBuf> {
        let mut canonical_roots = Vec::new();
        for root in self.context.allowed_workspace_roots() {
            if let Ok(canon) = fs::canonicalize(&root)
                && canon.is_dir()
            {
                canonical_roots.push(canon);
            }
        }
        if include_scratch {
            if let Some(scratch) = self.context.scratch_dir.as_ref()
                && let Ok(canon) = fs::canonicalize(scratch)
                && canon.is_dir()
            {
                canonical_roots.push(canon);
            }
            if let Some(attachments) = self.context.attachments_dir.as_ref()
                && fs::symlink_metadata(attachments)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                && attachments.parent().is_some_and(|parent| {
                    fs::symlink_metadata(parent)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                })
                && let (Some(parent), Some(dir_name)) =
                    (attachments.parent(), attachments.file_name())
                && let (Ok(canon_parent), Ok(canon)) =
                    (fs::canonicalize(parent), fs::canonicalize(attachments))
                && canon == canon_parent.join(dir_name)
                && canon.is_dir()
            {
                canonical_roots.push(canon);
            }
        }
        canonical_roots
    }

    fn try_resolve_scratch_relative_file(
        &self,
        raw_path: &str,
    ) -> Result<Option<PathBuf>, HarnessError> {
        let Some(scratch_dir) = self.context.scratch_dir.as_ref() else {
            return Ok(None);
        };
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || Path::new(trimmed).is_absolute() {
            return Ok(None);
        }

        let normalized = trimmed.replace('\\', "/");
        let normalized_rel = normalized.strip_prefix("./").unwrap_or(&normalized);
        let Some(after_scratch) = normalized_rel.strip_prefix("scratch/") else {
            return Ok(None);
        };

        // `scratch/` 配下の相対パスに `..` が含まれる場合は即座に拒否する
        if Path::new(after_scratch).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(HarnessError::PathDenied(format!(
                "scratch path escapes allowed boundary: {raw_path}"
            )));
        }

        let Some(session_dir_name) = scratch_dir.file_name().and_then(|n| n.to_str()) else {
            return Ok(None);
        };

        if let Some(rel_in_session) = after_scratch
            .strip_prefix(session_dir_name)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            if rel_in_session.is_empty() {
                return Err(HarnessError::PathDenied(format!(
                    "scratch path must reference a file: {raw_path}"
                )));
            }
            let rel_path = Path::new(rel_in_session);
            reject_reserved_device_names(rel_path, raw_path)?;

            let canonical_scratch = fs::canonicalize(scratch_dir).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    HarnessError::ToolExecutionFailed(format!("file not found: {raw_path}"))
                } else {
                    HarnessError::PathDenied(format!("cannot access scratch directory: {err}"))
                }
            })?;
            let candidate = scratch_dir.join(rel_path);
            let canonical = fs::canonicalize(&candidate).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    HarnessError::ToolExecutionFailed(format!("file not found: {raw_path}"))
                } else {
                    HarnessError::PathDenied(format!("cannot access path '{raw_path}': {err}"))
                }
            })?;
            if !canonical.starts_with(&canonical_scratch) {
                return Err(HarnessError::PathDenied(format!(
                    "scratch path escapes session scratch boundary: {raw_path}"
                )));
            }
            if !canonical.is_file() {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "path is not a regular file: {raw_path}"
                )));
            }
            return Ok(Some(strip_windows_verbatim_prefix(canonical)));
        }

        // 他セッションのスクラッチ参照（`scratch/<other_session>/...`）はワークスペースに実在しない限り PathDenied で拒否する
        let workspace_candidate = self.context.working_dir.join(trimmed);
        if !workspace_candidate.exists() {
            return Err(HarnessError::PathDenied(format!(
                "path is outside current session scratch boundary: {raw_path}"
            )));
        }

        Ok(None)
    }

    fn validate_existing_file(
        &self,
        raw_path: &str,
        allow_scratch: bool,
    ) -> Result<PathBuf, HarnessError> {
        if allow_scratch
            && let Some(resolved_scratch) = self.try_resolve_scratch_relative_file(raw_path)?
        {
            return Ok(resolved_scratch);
        }

        let candidate = self.resolve_candidate_path(raw_path)?;
        let canonical = fs::canonicalize(&candidate).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                HarnessError::ToolExecutionFailed(format!("file not found: {raw_path}"))
            } else {
                HarnessError::PathDenied(format!("cannot access path '{raw_path}': {err}"))
            }
        })?;

        let allowed_roots = self.canonical_allowed_roots(allow_scratch);
        if !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
            return Err(HarnessError::PathDenied(format!(
                "path is outside allowed boundary: {raw_path}"
            )));
        }

        if !canonical.is_file() {
            return Err(HarnessError::ToolExecutionFailed(format!(
                "path is not a regular file: {raw_path}"
            )));
        }

        Ok(strip_windows_verbatim_prefix(canonical))
    }

    fn validate_write_target(&self, raw_path: &str) -> Result<(PathBuf, bool), HarnessError> {
        let candidate = self.resolve_candidate_path(raw_path)?;
        let allowed_roots = self.canonical_allowed_roots(false);

        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if meta.file_type().is_symlink() {
                let canonical = fs::canonicalize(&candidate).map_err(|err| {
                    HarnessError::PathDenied(format!(
                        "symlink target cannot be resolved safely for '{raw_path}': {err}"
                    ))
                })?;
                if !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
                    return Err(HarnessError::PathDenied(format!(
                        "symlink escapes workspace boundary: {raw_path}"
                    )));
                }
                if canonical.is_dir() {
                    return Err(HarnessError::ToolExecutionFailed(format!(
                        "cannot edit directory path: {raw_path}"
                    )));
                }
                return Ok((strip_windows_verbatim_prefix(canonical), true));
            }

            let canonical = fs::canonicalize(&candidate).map_err(|err| {
                HarnessError::PathDenied(format!("cannot canonicalize '{raw_path}': {err}"))
            })?;
            if !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
                return Err(HarnessError::PathDenied(format!(
                    "write target is outside workspace boundary: {raw_path}"
                )));
            }
            if canonical.is_dir() {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "cannot edit directory path: {raw_path}"
                )));
            }
            return Ok((strip_windows_verbatim_prefix(canonical), true));
        }

        // 新規ファイル作成時: 実在する最も近い親（壊れたシンボリックリンクを含む）を
        // `symlink_metadata` で検出して境界検証し、未作成サフィックスに `..` が含まれないことを強制する。
        let mut existing_ancestor = candidate.clone();
        let mut tail_components: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if fs::symlink_metadata(&existing_ancestor).is_ok() {
                break;
            }
            let Some(file_name) = existing_ancestor.file_name() else {
                return Err(HarnessError::PathDenied(format!(
                    "write target has no valid ancestor inside workspace: {raw_path}"
                )));
            };
            tail_components.push(file_name.to_os_string());
            let Some(parent) = existing_ancestor.parent() else {
                return Err(HarnessError::PathDenied(format!(
                    "write target escapes workspace boundary: {raw_path}"
                )));
            };
            existing_ancestor = parent.to_path_buf();
        }

        for part in &tail_components {
            if part == ".." || part == "." {
                return Err(HarnessError::PathDenied(format!(
                    "invalid path component in write target: {raw_path}"
                )));
            }
        }

        let canonical_ancestor = fs::canonicalize(&existing_ancestor).map_err(|err| {
            HarnessError::PathDenied(format!("cannot resolve ancestor for '{raw_path}': {err}"))
        })?;
        if !allowed_roots
            .iter()
            .any(|root| canonical_ancestor.starts_with(root))
        {
            return Err(HarnessError::PathDenied(format!(
                "write target is outside workspace boundary: {raw_path}"
            )));
        }

        let mut resolved = canonical_ancestor;
        for part in tail_components.into_iter().rev() {
            resolved.push(part);
        }

        Ok((strip_windows_verbatim_prefix(resolved), false))
    }

    fn validate_confined_dir(&self, raw_path: Option<&str>) -> Result<PathBuf, HarnessError> {
        let candidate = match raw_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => self.resolve_candidate_path(p)?,
            None => self.context.working_dir.clone(),
        };
        let roots = self.context.allowed_workspace_roots();
        validate_confined_workdir(&candidate, &roots)
            .map_err(|err| HarnessError::PathDenied(err.to_string()))
    }

    fn resolve_search_target(&self, raw_path: Option<&str>) -> Result<SearchTarget, HarnessError> {
        let Some(trimmed) = raw_path.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(SearchTarget::Directory(self.validate_confined_dir(None)?));
        };

        let candidate = self.resolve_candidate_path(trimmed)?;
        let canonical = fs::canonicalize(&candidate).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                HarnessError::ToolExecutionFailed(format!("search path not found: {trimmed}"))
            } else {
                HarnessError::PathDenied(format!("cannot access search path '{trimmed}': {err}"))
            }
        })?;

        let allowed_roots = self.canonical_allowed_roots(false);
        if !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
            return Err(HarnessError::PathDenied(format!(
                "search path is outside workspace boundary: {trimmed}"
            )));
        }

        if canonical.is_file() {
            Ok(SearchTarget::File(strip_windows_verbatim_prefix(canonical)))
        } else if canonical.is_dir() {
            Ok(SearchTarget::Directory(
                self.validate_confined_dir(Some(trimmed))?,
            ))
        } else {
            Err(HarnessError::ToolExecutionFailed(format!(
                "search path is neither a regular file nor a directory: {trimmed}"
            )))
        }
    }

    async fn exec_fs_read(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            path: String,
            start_line: Option<usize>,
            end_line: Option<usize>,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid fs_read args: {err}"))
        })?;

        if let ExecutionTarget::SshLease { working_dir, .. } = &self.context.target {
            let remote_path = resolve_remote_path(working_dir, &parsed.path)?;
            let quoted_path = shell_single_quote(&remote_path);
            let cmd = format!(
                "if [ ! -f {quoted_path} ]; then printf '%s\\n' 'file not found or not a regular file' >&2; exit 2; fi; \
                 size=$(wc -c < {quoted_path}); \
                 if [ \"$size\" -gt {MAX_READ_FILE_BYTES} ]; then printf '%s\\n' 'file exceeds maximum readable size' >&2; exit 3; fi; \
                 cat -- {quoted_path}"
            );
            let out = self.exec_remote_fenced(&cmd, None, None).await?;
            if out.exit_code != 0 {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "remote fs_read failed (exit {}): {}",
                    out.exit_code,
                    out.stderr.trim()
                )));
            }
            if out.truncated {
                return Err(HarnessError::ToolExecutionFailed(
                    "remote file output was truncated and exceeds readable limit".to_owned(),
                ));
            }
            if out.stdout.as_bytes().contains(&0) {
                return Err(HarnessError::ToolExecutionFailed(
                    "cannot read binary file as text".to_owned(),
                ));
            }
            let lines: Vec<&str> = out.stdout.lines().collect();
            let total = lines.len();
            let output = if parsed.start_line.is_some() || parsed.end_line.is_some() {
                let start = parsed.start_line.unwrap_or(1).max(1);
                let end = parsed.end_line.unwrap_or(total).min(total);
                if start > end || total == 0 {
                    String::new()
                } else {
                    lines[(start - 1)..end]
                        .iter()
                        .enumerate()
                        .map(|(idx, line)| format!("{}: {line}", start + idx))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            } else {
                out.stdout
            };
            return Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "fs_read".to_owned(),
                content: output,
                is_error: false,
                summary: Some(format!("read {} ({total} lines)", parsed.path)),
            });
        }

        let resolved = self.validate_existing_file(&parsed.path, true)?;
        let bytes = read_file_bounded_async(&resolved, MAX_READ_FILE_BYTES).await?;
        if bytes.contains(&0) {
            return Err(HarnessError::ToolExecutionFailed(
                "cannot read binary file as text".to_owned(),
            ));
        }

        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();

        let output = if parsed.start_line.is_some() || parsed.end_line.is_some() {
            let start = parsed.start_line.unwrap_or(1).max(1);
            let end = parsed.end_line.unwrap_or(total).min(total);
            if start > end || total == 0 {
                String::new()
            } else {
                lines[(start - 1)..end]
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| format!("{}: {line}", start + idx))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        } else {
            content.into_owned()
        };

        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "fs_read".to_owned(),
            content: output,
            is_error: false,
            summary: Some(format!("read {} ({total} lines)", parsed.path)),
        })
    }

    async fn exec_fs_edit(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            path: String,
            old_text: Option<String>,
            new_text: String,
            #[serde(default)]
            create_if_missing: bool,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid fs_edit args: {err}"))
        })?;

        if let ExecutionTarget::SshLease { working_dir, .. } = &self.context.target {
            let remote_path = resolve_remote_path(working_dir, &parsed.path)?;
            let quoted_path = shell_single_quote(&remote_path);
            let final_content = if let Some(old_text) = parsed.old_text.as_deref() {
                let read_cmd = format!(
                    "if [ ! -f {quoted_path} ]; then printf '%s\\n' 'file not found or not a regular file' >&2; exit 2; fi; \
                     size=$(wc -c < {quoted_path}); \
                     if [ \"$size\" -gt {MAX_READ_FILE_BYTES} ]; then printf '%s\\n' 'file exceeds maximum readable size' >&2; exit 3; fi; \
                     cat -- {quoted_path}"
                );
                let read_out = self.exec_remote_fenced(&read_cmd, None, None).await?;
                if read_out.exit_code != 0 {
                    return Err(HarnessError::ToolExecutionFailed(format!(
                        "remote file not found or unreadable: {}",
                        parsed.path
                    )));
                }
                if read_out.truncated {
                    return Err(HarnessError::ToolExecutionFailed(
                        "remote file output was truncated; refusing partial edit".to_owned(),
                    ));
                }
                if read_out.stdout.as_bytes().contains(&0) {
                    return Err(HarnessError::ToolExecutionFailed(
                        "cannot edit binary file as text".to_owned(),
                    ));
                }
                if !read_out.stdout.contains(old_text) {
                    return Err(HarnessError::ToolExecutionFailed(format!(
                        "old_text not found in {}",
                        parsed.path
                    )));
                }
                read_out.stdout.replacen(old_text, &parsed.new_text, 1)
            } else {
                parsed.new_text
            };

            if final_content.len() > MAX_REMOTE_WRITE_BYTES {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "remote fs_edit content exceeds maximum writable size ({MAX_REMOTE_WRITE_BYTES} bytes)"
                )));
            }
            if final_content.as_bytes().contains(&0) {
                return Err(HarnessError::ToolExecutionFailed(
                    "cannot write binary NUL bytes via fs_edit".to_owned(),
                ));
            }

            self.write_remote_file_atomic(
                &quoted_path,
                final_content.as_bytes(),
                parsed.create_if_missing,
            )
            .await?;

            return Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "fs_edit".to_owned(),
                content: format!("updated {}", parsed.path),
                is_error: false,
                summary: Some(format!("updated {}", parsed.path)),
            });
        }

        let (resolved, exists) = self.validate_write_target(&parsed.path)?;
        if !exists {
            if !parsed.create_if_missing {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "file does not exist and create_if_missing is false: {}",
                    parsed.path
                )));
            }
            if let Some(parent) = resolved.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|err| HarnessError::Io(err.to_string()))?;
            }
            tokio::fs::write(&resolved, parsed.new_text.as_bytes())
                .await
                .map_err(|err| HarnessError::Io(err.to_string()))?;
            return Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "fs_edit".to_owned(),
                content: format!("created {}", parsed.path),
                is_error: false,
                summary: Some(format!("created {}", parsed.path)),
            });
        }

        let updated = if let Some(old_text) = parsed.old_text.as_deref() {
            let current = tokio::fs::read_to_string(&resolved)
                .await
                .map_err(|err| HarnessError::Io(err.to_string()))?;
            if !current.contains(old_text) {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "old_text not found in {}",
                    parsed.path
                )));
            }
            current.replacen(old_text, &parsed.new_text, 1)
        } else {
            parsed.new_text
        };

        tokio::fs::write(&resolved, updated.as_bytes())
            .await
            .map_err(|err| HarnessError::Io(err.to_string()))?;

        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "fs_edit".to_owned(),
            content: format!("updated {}", parsed.path),
            is_error: false,
            summary: Some(format!("updated {}", parsed.path)),
        })
    }

    async fn exec_fs_list(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize, Default)]
        struct Args {
            path: Option<String>,
            max_depth: Option<usize>,
            glob: Option<String>,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid fs_list args: {err}"))
        })?;

        if let ExecutionTarget::SshLease { working_dir, .. } = &self.context.target {
            let pattern = match parsed
                .glob
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(pat) => Some(Pattern::new(pat).map_err(|err| {
                    HarnessError::ToolExecutionFailed(format!(
                        "invalid glob pattern '{pat}': {err}"
                    ))
                })?),
                None => None,
            };
            let remote_dir = match parsed
                .path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(p) => resolve_remote_path(working_dir, p)?,
                None => normalize_remote_working_dir(working_dir)?,
            };
            let max_depth = parsed
                .max_depth
                .unwrap_or(DEFAULT_LIST_MAX_DEPTH)
                .clamp(1, MAX_LIST_DEPTH);
            let quoted_dir = shell_single_quote(&remote_dir);
            let cmd = format!(
                "if [ ! -d {quoted_dir} ]; then printf '%s\\n' 'directory not found' >&2; exit 2; fi; \
                 find {quoted_dir} -maxdepth {max_depth} \\( -name .git -o -name node_modules -o -name target \\) -prune -o -mindepth 1 -print"
            );
            let out = self.exec_remote_fenced(&cmd, None, None).await?;
            if out.exit_code != 0 {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "remote fs_list failed (exit {}): {}",
                    out.exit_code,
                    out.stderr.trim()
                )));
            }
            let prefix_with_slash = if remote_dir == "/" {
                "/".to_owned()
            } else {
                format!("{remote_dir}/")
            };
            let mut entries = Vec::new();
            let mut truncated = out.truncated;
            for line in out.stdout.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed == remote_dir {
                    continue;
                }
                let rel = trimmed
                    .strip_prefix(&prefix_with_slash)
                    .unwrap_or(trimmed)
                    .trim_start_matches('/');
                if rel.is_empty() || rel.split('/').any(|seg| IGNORED_DIRS.contains(&seg)) {
                    continue;
                }
                if let Some(pat) = &pattern
                    && !pat.matches(rel)
                {
                    continue;
                }
                entries.push(rel.to_owned());
                if entries.len() >= MAX_LIST_ENTRIES {
                    truncated = true;
                    break;
                }
            }
            entries.sort();
            let mut content = entries.join("\n");
            if truncated {
                content.push_str(&format!("\n... (truncated at {MAX_LIST_ENTRIES} entries)"));
            }
            return Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "fs_list".to_owned(),
                content,
                is_error: false,
                summary: Some(format!("listed {} entries", entries.len())),
            });
        }

        let root_dir = self.validate_confined_dir(parsed.path.as_deref())?;
        let max_depth = parsed
            .max_depth
            .unwrap_or(DEFAULT_LIST_MAX_DEPTH)
            .clamp(1, MAX_LIST_DEPTH);
        let pattern = match parsed
            .glob
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(pat) => Some(Pattern::new(pat).map_err(|err| {
                HarnessError::ToolExecutionFailed(format!("invalid glob pattern '{pat}': {err}"))
            })?),
            None => None,
        };

        let mut entries = Vec::new();
        let mut truncated = false;

        for entry in WalkDir::new(&root_dir)
            .max_depth(max_depth)
            .into_iter()
            .filter_entry(is_not_ignored_dir)
            .flatten()
        {
            if entry.path() == root_dir {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(&root_dir) else {
                continue;
            };
            let rel_str = normalize_rel_path(rel);
            if let Some(pat) = &pattern
                && !pat.matches(&rel_str)
            {
                continue;
            }
            let formatted = if entry.file_type().is_dir() {
                format!("{rel_str}/")
            } else {
                rel_str
            };
            entries.push(formatted);
            if entries.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                break;
            }
        }

        entries.sort();
        let mut content = entries.join("\n");
        if truncated {
            content.push_str(&format!("\n... (truncated at {MAX_LIST_ENTRIES} entries)"));
        }

        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "fs_list".to_owned(),
            content,
            is_error: false,
            summary: Some(format!("listed {} entries", entries.len())),
        })
    }

    async fn exec_code_search(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            pattern: String,
            path: Option<String>,
            #[serde(default)]
            is_regex: bool,
            max_results: Option<usize>,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid code_search args: {err}"))
        })?;

        if parsed.pattern.is_empty() {
            return Err(HarnessError::ToolExecutionFailed(
                "search pattern must not be empty".to_owned(),
            ));
        }

        let regex_src = if parsed.is_regex {
            parsed.pattern.clone()
        } else {
            regex::escape(&parsed.pattern)
        };
        let re = Regex::new(&regex_src).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid search regex: {err}"))
        })?;

        let max_results = parsed
            .max_results
            .unwrap_or(DEFAULT_SEARCH_MAX_RESULTS)
            .clamp(1, MAX_SEARCH_RESULTS);

        if let ExecutionTarget::SshLease { working_dir, .. } = &self.context.target {
            let remote_target = match parsed
                .path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(p) => resolve_remote_path(working_dir, p)?,
                None => normalize_remote_working_dir(working_dir)?,
            };
            let quoted_target = shell_single_quote(&remote_target);
            let flag = if parsed.is_regex { "-rnIE" } else { "-rnIF" };
            let cmd = format!(
                "if [ ! -e {quoted_target} ]; then printf '%s\\n' 'search path not found' >&2; exit 2; fi; \
                 grep {flag} --exclude-dir=.git --exclude-dir=node_modules --exclude-dir=target -- {} {quoted_target}",
                shell_single_quote(&parsed.pattern),
            );
            let out = self.exec_remote_fenced(&cmd, None, None).await?;
            // grep returns exit_code 1 when no matches are found
            if out.exit_code != 0 && out.exit_code != 1 {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "remote code_search failed (exit {}): {}",
                    out.exit_code,
                    out.stderr.trim()
                )));
            }
            let matched: Vec<&str> = out.stdout.lines().take(max_results).collect();
            let count = matched.len();
            return Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "code_search".to_owned(),
                content: matched.join("\n"),
                is_error: false,
                summary: Some(format!("found {count} matches")),
            });
        }

        let target = self.resolve_search_target(parsed.path.as_deref())?;
        let mut matches = Vec::new();

        match target {
            SearchTarget::File(file_path) => {
                let display_rel = fs::canonicalize(&self.context.working_dir)
                    .ok()
                    .map(strip_windows_verbatim_prefix)
                    .and_then(|base| file_path.strip_prefix(&base).ok().map(normalize_rel_path))
                    .unwrap_or_else(|| {
                        file_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| normalize_rel_path(&file_path))
                    });
                search_single_file(&file_path, &display_rel, &re, max_results, &mut matches);
            }
            SearchTarget::Directory(search_root) => {
                for entry in WalkDir::new(&search_root)
                    .into_iter()
                    .filter_entry(is_not_ignored_dir)
                    .flatten()
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let rel = entry
                        .path()
                        .strip_prefix(&search_root)
                        .map(normalize_rel_path)
                        .unwrap_or_else(|_| entry.path().to_string_lossy().into_owned());
                    search_single_file(entry.path(), &rel, &re, max_results, &mut matches);
                    if matches.len() >= max_results {
                        break;
                    }
                }
            }
        }

        let content = matches.join("\n");
        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "code_search".to_owned(),
            content,
            is_error: false,
            summary: Some(format!("found {} matches", matches.len())),
        })
    }

    async fn exec_shell_exec(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            command: String,
            cwd: Option<String>,
            timeout_ms: Option<u64>,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid shell_exec args: {err}"))
        })?;

        if parsed.command.trim().is_empty() {
            return Err(HarnessError::ToolExecutionFailed(
                "shell command must not be empty".to_owned(),
            ));
        }

        if matches!(self.context.target, ExecutionTarget::SshLease { .. }) {
            let timeout_ms = parsed
                .timeout_ms
                .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS)
                .clamp(100, MAX_SHELL_TIMEOUT_MS);
            let out = self
                .exec_remote_fenced(&parsed.command, parsed.cwd.as_deref(), Some(timeout_ms))
                .await?;
            if let Some(tx) = &self.context.output_delta_tx {
                if !out.stdout.is_empty() {
                    let _ = tx.send((call_id.to_owned(), out.stdout.clone()));
                }
                if !out.stderr.is_empty() {
                    let _ = tx.send((call_id.to_owned(), out.stderr.clone()));
                }
            }
            let mut combined = out.stdout;
            if !out.stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&out.stderr);
            }
            if out.truncated {
                combined.push_str("\n... (output truncated)");
            }
            return Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "shell_exec".to_owned(),
                content: combined,
                is_error: out.exit_code != 0,
                summary: Some(format!("exit_code={}", out.exit_code)),
            });
        }

        let resolved_cwd = self.validate_confined_dir(parsed.cwd.as_deref())?;
        let timeout_ms = parsed
            .timeout_ms
            .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS)
            .clamp(100, MAX_SHELL_TIMEOUT_MS);

        let mut cmd = build_shell_command(&parsed.command);
        cmd.current_dir(&resolved_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // 従量課金 API キー・クラウド課金変数・NEXUM_* 環境変数をすべて除去する。
        sanitize_plan_cli_env(&mut cmd);

        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("failed to spawn shell command: {err}"))
        })?;
        let _tracked_pid_guard = TrackedPidGuard::register(&self.context.tracked_pids, child.id());

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let stdout_buf: StreamBuffer = Arc::new(Mutex::new((Vec::new(), false)));
        let stderr_buf: StreamBuffer = Arc::new(Mutex::new((Vec::new(), false)));

        let delta_tx = self.context.output_delta_tx.clone();
        let call_id_stdout = call_id.to_owned();
        let stdout_buf_task = Arc::clone(&stdout_buf);
        let mut stdout_task = tokio::spawn(async move {
            read_bounded_stream(
                stdout,
                call_id_stdout,
                delta_tx,
                MAX_SHELL_OUTPUT_BYTES,
                stdout_buf_task,
            )
            .await
        });

        let delta_tx_err = self.context.output_delta_tx.clone();
        let call_id_stderr = call_id.to_owned();
        let stderr_buf_task = Arc::clone(&stderr_buf);
        let mut stderr_task = tokio::spawn(async move {
            read_bounded_stream(
                stderr,
                call_id_stderr,
                delta_tx_err,
                MAX_SHELL_OUTPUT_BYTES,
                stderr_buf_task,
            )
            .await
        });

        let wait_result =
            tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await;

        let (timed_out, exit_code) = match wait_result {
            Ok(Ok(status)) => (false, status.code()),
            Ok(Err(err)) => {
                terminate_process_tree(&mut child).await;
                stdout_task.abort();
                stderr_task.abort();
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "failed waiting for shell command: {err}"
                )));
            }
            Err(_) => {
                terminate_process_tree(&mut child).await;
                let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                (true, None)
            }
        };

        if tokio::time::timeout(STREAM_DRAIN_GRACE, &mut stdout_task)
            .await
            .is_err()
        {
            stdout_task.abort();
        }
        if tokio::time::timeout(STREAM_DRAIN_GRACE, &mut stderr_task)
            .await
            .is_err()
        {
            stderr_task.abort();
        }

        let (stdout_text, stdout_trunc) = take_stream_buffer(&stdout_buf);
        let (stderr_text, stderr_trunc) = take_stream_buffer(&stderr_buf);

        let mut combined = String::new();
        if !stdout_text.is_empty() {
            combined.push_str(&stdout_text);
        }
        if !stderr_text.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&stderr_text);
        }
        if stdout_trunc || stderr_trunc {
            combined.push_str("\n... (output truncated)");
        }
        if timed_out {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&format!("command timed out after {timeout_ms}ms"));
        }

        let is_error = timed_out || exit_code != Some(0);
        let summary = if timed_out {
            format!("timed out after {timeout_ms}ms")
        } else {
            format!("exit_code={}", exit_code.unwrap_or(-1))
        };

        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "shell_exec".to_owned(),
            content: combined,
            is_error,
            summary: Some(summary),
        })
    }

    async fn exec_ask_user(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            question: String,
            #[serde(default)]
            options: Vec<String>,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid ask_user args: {err}"))
        })?;

        let question = parsed.question.trim();
        if question.is_empty() {
            return Err(HarnessError::ToolExecutionFailed(
                "ask_user question must not be empty".to_owned(),
            ));
        }

        let bridge = self.context.attention_bridge.as_ref().ok_or_else(|| {
            HarnessError::ToolExecutionFailed("attention_bridge is not configured".to_owned())
        })?;

        let mut option_labels = HashMap::with_capacity(parsed.options.len());
        let options = parsed
            .options
            .iter()
            .enumerate()
            .map(|(idx, label)| {
                let option_id = format!("opt_{}", idx + 1);
                option_labels.insert(option_id.clone(), label.clone());
                AttentionOption {
                    option_id,
                    label: label.clone(),
                    description: None,
                    tone: AttentionOptionTone::Neutral,
                }
            })
            .collect();

        let req = AttentionRequest {
            turn_id: self
                .context
                .turn_id
                .clone()
                .unwrap_or_else(|| "active_turn".to_owned()),
            kind: AttentionKind::ClarificationQuestion,
            title: question.to_owned(),
            reason: "Agent requested clarification via ask_user tool".to_owned(),
            description: Some(question.to_owned()),
            payload_json: None,
            options,
        };

        let decision = bridge.request_attention(req).await?;
        let answer = match decision {
            AttentionDecision::TextResponse { text } => text,
            AttentionDecision::SelectOption { option_id } => {
                option_labels.remove(&option_id).unwrap_or(option_id)
            }
            AttentionDecision::Approve => "approved".to_owned(),
            AttentionDecision::ApproveAlways => "approved_always".to_owned(),
            AttentionDecision::Deny { reason } => match reason {
                Some(r) if !r.trim().is_empty() => format!("denied: {r}"),
                _ => "denied".to_owned(),
            },
            AttentionDecision::SecretResponse { .. } => "[redacted]".to_owned(),
        };

        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "ask_user".to_owned(),
            content: answer,
            is_error: false,
            summary: Some("received user answer".to_owned()),
        })
    }

    async fn exec_subagent_spawn(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            role: String,
            prompt: String,
            title: Option<String>,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid subagent_spawn args: {err}"))
        })?;

        let role = parsed.role.trim();
        if role.is_empty() {
            return Err(HarnessError::ToolExecutionFailed(
                "subagent_spawn role must not be empty".to_owned(),
            ));
        }
        let prompt = parsed.prompt.trim();
        if prompt.is_empty() {
            return Err(HarnessError::ToolExecutionFailed(
                "subagent_spawn prompt must not be empty".to_owned(),
            ));
        }

        let spawner = self.context.subagent_spawner.as_ref().ok_or_else(|| {
            HarnessError::ToolExecutionFailed("subagent_spawner is not configured".to_owned())
        })?;

        let result = spawner
            .spawn_subagent(SubagentSpawnRequest {
                role: role.to_owned(),
                prompt: prompt.to_owned(),
                title: parsed.title,
            })
            .await?;

        let content = serde_json::to_string(&json!({
            "child_session_id": result.child_session_id,
            "summary": result.summary,
        }))
        .map_err(|err| HarnessError::Internal(err.to_string()))?;

        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: "subagent_spawn".to_owned(),
            content,
            is_error: false,
            summary: Some(format!("subagent({role}) completed")),
        })
    }

    async fn exec_inbox_task(
        &self,
        call_id: &str,
        args: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        #[derive(Deserialize)]
        struct Args {
            title: String,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            options: Vec<String>,
            #[serde(default)]
            wait_for_response: bool,
        }
        let parsed: Args = serde_json::from_value(args).map_err(|err| {
            HarnessError::ToolExecutionFailed(format!("invalid inbox_task args: {err}"))
        })?;

        let title = parsed.title.trim();
        if title.is_empty() {
            return Err(HarnessError::ToolExecutionFailed(
                "inbox_task title must not be empty".to_owned(),
            ));
        }
        if title.chars().count() > 240 {
            return Err(HarnessError::ToolExecutionFailed(
                "inbox_task title must be at most 240 characters".to_owned(),
            ));
        }

        let description = parsed
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(desc) = description.as_deref()
            && desc.chars().count() > 4000
        {
            return Err(HarnessError::ToolExecutionFailed(
                "inbox_task description must be at most 4000 characters".to_owned(),
            ));
        }

        let bridge = self.context.attention_bridge.as_ref().ok_or_else(|| {
            HarnessError::ToolExecutionFailed("attention_bridge is not configured".to_owned())
        })?;

        let mut option_labels = HashMap::new();
        let mut seen_labels = HashSet::new();
        let mut options: Vec<AttentionOption> = Vec::new();
        for raw_label in &parsed.options {
            let label = raw_label.trim();
            if label.is_empty() {
                continue;
            }
            if label.chars().count() > 120 {
                return Err(HarnessError::ToolExecutionFailed(
                    "inbox_task option label must be at most 120 characters".to_owned(),
                ));
            }
            if !seen_labels.insert(label) {
                continue;
            }
            if options.len() >= 8 {
                break;
            }
            let option_id = format!("opt_{}", options.len() + 1);
            option_labels.insert(option_id.clone(), label.to_owned());
            options.push(AttentionOption {
                option_id,
                label: label.to_owned(),
                description: None,
                tone: AttentionOptionTone::Neutral,
            });
        }

        if options.is_empty() && !parsed.wait_for_response {
            options.push(AttentionOption {
                option_id: "acknowledge".to_owned(),
                label: "Acknowledge".to_owned(),
                description: None,
                tone: AttentionOptionTone::ApproveOnce,
            });
        }

        let req = AttentionRequest {
            turn_id: self
                .context
                .turn_id
                .clone()
                .unwrap_or_else(|| "active_turn".to_owned()),
            kind: AttentionKind::AgentTask,
            title: title.to_owned(),
            reason: "Agent created a task via inbox_task tool".to_owned(),
            description,
            payload_json: if parsed.wait_for_response {
                None
            } else {
                Some(r#"{"non_blocking":true}"#.to_owned())
            },
            options,
        };

        if parsed.wait_for_response {
            let decision = bridge.request_attention(req).await?;
            let answer = match decision {
                AttentionDecision::TextResponse { text } => text,
                AttentionDecision::SelectOption { option_id } => {
                    option_labels.remove(&option_id).unwrap_or(option_id)
                }
                AttentionDecision::Approve => "approved".to_owned(),
                AttentionDecision::ApproveAlways => "approved_always".to_owned(),
                AttentionDecision::Deny { reason } => match reason {
                    Some(r) if !r.trim().is_empty() => format!("denied: {r}"),
                    _ => "denied".to_owned(),
                },
                AttentionDecision::SecretResponse { .. } => "[redacted]".to_owned(),
            };

            Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "inbox_task".to_owned(),
                content: answer,
                is_error: false,
                summary: Some("received user response for inbox task".to_owned()),
            })
        } else {
            let _attention_id = bridge.post_attention(req).await?;
            Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: "inbox_task".to_owned(),
                content: format!("Inbox task created: {title}"),
                is_error: false,
                summary: Some(format!("inbox task created: {title}")),
            })
        }
    }
}

#[async_trait]
impl ToolExecutor for BuiltinToolExecutor {
    async fn list_tools(&self) -> Vec<ToolDefinition> {
        builtin_tool_definitions(&self.enabled_tools)
    }

    async fn execute_tool(
        &self,
        call: ToolCallRequest,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        self.ensure_target_supported()?;

        let kind = match call.tool_name.as_str() {
            "fs_read" => BuiltinToolKind::FsRead,
            "fs_edit" => BuiltinToolKind::FsEdit,
            "fs_list" => BuiltinToolKind::FsList,
            "code_search" => BuiltinToolKind::CodeSearch,
            "shell_exec" => BuiltinToolKind::ShellExec,
            "ask_user" => BuiltinToolKind::AskUser,
            "subagent_spawn" => BuiltinToolKind::SubagentSpawn,
            "inbox_task" => BuiltinToolKind::InboxTask,
            other => {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "unknown builtin tool: {other}"
                )));
            }
        };

        if !self.is_enabled(kind) {
            return Err(HarnessError::ToolExecutionFailed(format!(
                "builtin tool '{}' is disabled by harness configuration",
                call.tool_name
            )));
        }

        let args: Value = if call.arguments_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&call.arguments_json).map_err(|err| {
                HarnessError::ToolExecutionFailed(format!(
                    "invalid JSON arguments for '{}': {err}",
                    call.tool_name
                ))
            })?
        };

        match kind {
            BuiltinToolKind::FsRead => self.exec_fs_read(&call.call_id, args).await,
            BuiltinToolKind::FsEdit => self.exec_fs_edit(&call.call_id, args).await,
            BuiltinToolKind::FsList => self.exec_fs_list(&call.call_id, args).await,
            BuiltinToolKind::CodeSearch => self.exec_code_search(&call.call_id, args).await,
            BuiltinToolKind::ShellExec => self.exec_shell_exec(&call.call_id, args).await,
            BuiltinToolKind::AskUser => self.exec_ask_user(&call.call_id, args).await,
            BuiltinToolKind::SubagentSpawn => self.exec_subagent_spawn(&call.call_id, args).await,
            BuiltinToolKind::InboxTask => self.exec_inbox_task(&call.call_id, args).await,
        }
    }
}

fn shell_single_quote(input: &str) -> String {
    let mut quoted = String::with_capacity(input.len() + 2);
    quoted.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            quoted.push_str("'\"'\"'");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn normalize_posix_absolute_path(raw: &str) -> Result<String, HarnessError> {
    if raw.chars().any(char::is_control) {
        return Err(HarnessError::PathDenied(
            "remote path must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return Err(HarnessError::PathDenied(format!(
            "remote path must be an absolute POSIX path: {trimmed}"
        )));
    }
    let mut stack: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if stack.pop().is_none() {
                return Err(HarnessError::PathDenied(format!(
                    "remote path escapes filesystem root: {trimmed}"
                )));
            }
            continue;
        }
        stack.push(seg);
    }
    if stack.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", stack.join("/")))
    }
}

fn normalize_remote_working_dir(working_dir: &str) -> Result<String, HarnessError> {
    if working_dir.chars().any(char::is_control) {
        return Err(HarnessError::PathDenied(
            "remote working_dir must not contain control characters".to_owned(),
        ));
    }
    let trimmed = working_dir.trim();
    if trimmed.is_empty() {
        return Err(HarnessError::PathDenied(
            "remote working_dir must not be empty".to_owned(),
        ));
    }
    normalize_posix_absolute_path(trimmed)
}

fn is_posix_path_within(path: &str, base: &str) -> bool {
    if path == base {
        return true;
    }
    if base == "/" {
        return path.starts_with('/');
    }
    path.strip_prefix(base)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn resolve_remote_path(working_dir: &str, raw: &str) -> Result<String, HarnessError> {
    let base = normalize_remote_working_dir(working_dir)?;
    if raw.chars().any(char::is_control) {
        return Err(HarnessError::PathDenied(
            "remote path must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HarnessError::PathDenied(
            "remote path must not be empty".to_owned(),
        ));
    }
    let combined = if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else if base == "/" {
        format!("/{trimmed}")
    } else {
        format!("{base}/{trimmed}")
    };
    let normalized = normalize_posix_absolute_path(&combined)?;
    if !is_posix_path_within(&normalized, &base) {
        return Err(HarnessError::PathDenied(format!(
            "remote path escapes working_dir '{base}': {trimmed}"
        )));
    }
    Ok(normalized)
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let cleaned = stem.trim_end_matches([' ', '.']);
    matches!(
        cleaned.to_ascii_uppercase().as_str(),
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

fn reject_reserved_device_names(path: &Path, raw_path: &str) -> Result<(), HarnessError> {
    for comp in path.components() {
        if let Component::Normal(os_str) = comp
            && let Some(name) = os_str.to_str()
            && is_windows_reserved_device_name(name)
        {
            return Err(HarnessError::PathDenied(format!(
                "path contains reserved device name '{name}': {raw_path}"
            )));
        }
    }
    Ok(())
}

async fn read_file_bounded_async(path: &Path, max_bytes: u64) -> Result<Vec<u8>, HarnessError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|err| HarnessError::Io(err.to_string()))?;
    let mut limited = file.take(max_bytes + 1);
    let mut bytes = Vec::new();
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| HarnessError::Io(err.to_string()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(HarnessError::ToolExecutionFailed(format!(
            "file exceeds maximum readable size ({max_bytes} bytes)"
        )));
    }
    Ok(bytes)
}

fn read_file_bounded_sync(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut limited = file.take(max_bytes + 1);
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

fn search_single_file(
    file_path: &Path,
    display_rel: &str,
    re: &Regex,
    max_results: usize,
    matches: &mut Vec<String>,
) {
    let Some(bytes) = read_file_bounded_sync(file_path, MAX_READ_FILE_BYTES) else {
        return;
    };
    // バイナリファイル（NUL バイト含有）を除外する。
    if bytes.contains(&0) {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    for (idx, line) in text.lines().enumerate() {
        if re.is_match(line) {
            matches.push(format!("{display_rel}:{}:{line}", idx + 1));
            if matches.len() >= max_results {
                break;
            }
        }
    }
}

fn is_not_ignored_dir(entry: &DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return true;
    }
    let Some(name) = entry.file_name().to_str() else {
        return true;
    };
    !IGNORED_DIRS.contains(&name)
}

fn normalize_rel_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn build_shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

async fn terminate_process_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let mut kill_cmd = Command::new("taskkill");
            kill_cmd
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let _ = tokio::time::timeout(Duration::from_secs(2), kill_cmd.status()).await;
        }
        #[cfg(unix)]
        {
            let mut kill_cmd = Command::new("kill");
            kill_cmd
                .args(["-9", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = tokio::time::timeout(Duration::from_secs(2), kill_cmd.status()).await;
        }
    }
    let _ = child.kill().await;
}

fn take_stream_buffer(buffer: &StreamBuffer) -> (String, bool) {
    let guard = buffer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (bytes, truncated) = &*guard;
    (String::from_utf8_lossy(bytes).into_owned(), *truncated)
}

async fn read_bounded_stream<R: tokio::io::AsyncRead + Unpin>(
    stream: Option<R>,
    call_id: String,
    delta_tx: Option<mpsc::UnboundedSender<(String, String)>>,
    max_bytes: usize,
    buffer: StreamBuffer,
) {
    let Some(mut reader) = stream else {
        return;
    };

    let mut buf = [0u8; 4096];

    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let slice = &buf[..n];
                if let Some(tx) = &delta_tx {
                    let chunk = String::from_utf8_lossy(slice).into_owned();
                    let _ = tx.send((call_id.clone(), chunk));
                }
                let mut guard = buffer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (collected, truncated) = &mut *guard;
                if collected.len() < max_bytes {
                    let remaining = max_bytes - collected.len();
                    let take = remaining.min(n);
                    collected.extend_from_slice(&slice[..take]);
                    if take < n {
                        *truncated = true;
                    }
                } else {
                    *truncated = true;
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_tool_definitionsが全7ツールのスキーマを生成する() {
        let all = [
            BuiltinToolKind::FsRead,
            BuiltinToolKind::FsEdit,
            BuiltinToolKind::FsList,
            BuiltinToolKind::CodeSearch,
            BuiltinToolKind::ShellExec,
            BuiltinToolKind::AskUser,
            BuiltinToolKind::SubagentSpawn,
        ];
        let defs = builtin_tool_definitions(&all);
        assert_eq!(defs.len(), 7);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "fs_read",
                "fs_edit",
                "fs_list",
                "code_search",
                "shell_exec",
                "ask_user",
                "subagent_spawn",
            ]
        );
        for def in &defs {
            assert_eq!(def.input_schema["type"], "object");
        }
    }

    #[tokio::test]
    async fn fs_readは自セッションの相対スクラッチパスのみ許可し他セッションやトラバーサルを拒否する()
     {
        let root = std::env::temp_dir().join(format!(
            "nexum-tools-scratch-rel-{}",
            nexum_core::id::new_id("tmp")
        ));
        let ws = root.join("workspace");
        let scratch_base = root.join("data").join("scratch");
        let own_scratch = scratch_base.join("ses_alpha");
        let other_scratch = scratch_base.join("ses_beta");
        fs::create_dir_all(&ws).expect("create ws");
        fs::create_dir_all(&own_scratch).expect("create own scratch");
        fs::create_dir_all(&other_scratch).expect("create other scratch");

        fs::write(
            own_scratch.join("call_1.txt"),
            "alpha-1\nalpha-2\nalpha-3\n",
        )
        .expect("write own scratch file");
        fs::write(other_scratch.join("call_2.txt"), "beta-secret\n")
            .expect("write other scratch file");

        let mut ctx = ToolExecutionContext::local(ws.clone(), ws.clone());
        ctx.scratch_dir = Some(own_scratch.clone());
        let executor = BuiltinToolExecutor::with_all_tools(ctx);

        // 自セッションの相対スクラッチパスは行指定付きで読取可能
        let ok = executor
            .execute_tool(ToolCallRequest {
                call_id: "c1".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({
                    "path": "scratch/ses_alpha/call_1.txt",
                    "start_line": 2,
                    "end_line": 2,
                })
                .to_string(),
            })
            .await
            .expect("own relative scratch read must succeed");
        assert_eq!(ok.content, "2: alpha-2");

        // 他セッションのスクラッチ相対パスは PathDenied
        let other_err = executor
            .execute_tool(ToolCallRequest {
                call_id: "c2".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({
                    "path": "scratch/ses_beta/call_2.txt"
                })
                .to_string(),
            })
            .await
            .expect_err("other session scratch must be denied");
        assert!(matches!(other_err, HarnessError::PathDenied(_)));

        // `..` 脱出は PathDenied
        let escape_err = executor
            .execute_tool(ToolCallRequest {
                call_id: "c3".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({
                    "path": "scratch/ses_alpha/../ses_beta/call_2.txt"
                })
                .to_string(),
            })
            .await
            .expect_err("parent dir escape must be denied");
        assert!(matches!(escape_err, HarnessError::PathDenied(_)));

        // fs_edit は絶対スクラッチパスに対して引き続き PathDenied
        let edit_err = executor
            .execute_tool(ToolCallRequest {
                call_id: "c4".to_owned(),
                tool_name: "fs_edit".to_owned(),
                arguments_json: json!({
                    "path": own_scratch.join("call_1.txt").to_string_lossy(),
                    "new_text": "overwrite"
                })
                .to_string(),
            })
            .await
            .expect_err("fs_edit on scratch must be denied");
        assert!(matches!(edit_err, HarnessError::PathDenied(_)));

        let _ = fs::remove_dir_all(&root);
    }

    struct MockRemoteExecPort {
        calls: Mutex<Vec<(String, String, Option<String>)>>,
        responder: Box<dyn Fn(&str) -> RemoteExecOutput + Send + Sync>,
    }

    impl MockRemoteExecPort {
        fn new<F>(f: F) -> Arc<Self>
        where
            F: Fn(&str) -> RemoteExecOutput + Send + Sync + 'static,
        {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                responder: Box::new(f),
            })
        }

        fn recorded_calls(&self) -> Vec<(String, String, Option<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RemoteTargetExecPort for MockRemoteExecPort {
        fn exec_fenced<'a>(
            &'a self,
            _target_id: &'a str,
            _os_user: &'a str,
            scope: &'a str,
            _token: &'a nexum_contracts::LeaseToken,
            command: &'a str,
            working_dir: Option<&'a str>,
            _timeout_ms: Option<u64>,
        ) -> nexum_core::driver::BoxFuture<'a, Result<RemoteExecOutput, DriverError>> {
            self.calls.lock().unwrap().push((
                scope.to_owned(),
                command.to_owned(),
                working_dir.map(str::to_owned),
            ));
            let out = (self.responder)(command);
            Box::pin(async move { Ok(out) })
        }
    }

    fn ssh_test_executor(
        port: Arc<dyn RemoteTargetExecPort>,
        lease_scope: Option<String>,
    ) -> BuiltinToolExecutor {
        let mut ctx = ToolExecutionContext::local(PathBuf::from("."), PathBuf::from("."));
        ctx.target = ExecutionTarget::SshLease {
            target_id: "tgt_1".to_owned(),
            os_user: "deploy".to_owned(),
            working_dir: "/srv/app".to_owned(),
            lease: nexum_contracts::LeaseToken {
                lease_id: "lse_1".to_owned(),
                lease_epoch: 1,
            },
        };
        ctx.remote_exec_port = Some(port);
        ctx.lease_scope = lease_scope;
        BuiltinToolExecutor::with_all_tools(ctx)
    }

    #[tokio::test]
    async fn ssh_leaseのパス境界脱出と制御文字が全ツール経路でpath_deniedになる() {
        let port = MockRemoteExecPort::new(|_| RemoteExecOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            truncated: false,
        });
        let executor = ssh_test_executor(Arc::clone(&port) as Arc<dyn RemoteTargetExecPort>, None);

        let forbidden_paths = [
            "/etc/passwd",
            "../../etc/shadow",
            "/srv/app2/secret.txt",
            "/srv/app/ok/../../app2/x",
            "a\nb",
            "a\rb",
            "a\0b",
        ];

        for bad in forbidden_paths {
            let err = executor
                .execute_tool(ToolCallRequest {
                    call_id: "r1".to_owned(),
                    tool_name: "fs_read".to_owned(),
                    arguments_json: json!({ "path": bad }).to_string(),
                })
                .await
                .expect_err("fs_read must deny escaped path");
            assert!(
                matches!(err, HarnessError::PathDenied(_)),
                "fs_read({bad:?}) -> {err:?}"
            );

            let err = executor
                .execute_tool(ToolCallRequest {
                    call_id: "e1".to_owned(),
                    tool_name: "fs_edit".to_owned(),
                    arguments_json: json!({ "path": bad, "new_text": "x" }).to_string(),
                })
                .await
                .expect_err("fs_edit must deny escaped path");
            assert!(
                matches!(err, HarnessError::PathDenied(_)),
                "fs_edit({bad:?}) -> {err:?}"
            );

            let err = executor
                .execute_tool(ToolCallRequest {
                    call_id: "l1".to_owned(),
                    tool_name: "fs_list".to_owned(),
                    arguments_json: json!({ "path": bad }).to_string(),
                })
                .await
                .expect_err("fs_list must deny escaped path");
            assert!(
                matches!(err, HarnessError::PathDenied(_)),
                "fs_list({bad:?}) -> {err:?}"
            );

            let err = executor
                .execute_tool(ToolCallRequest {
                    call_id: "s1".to_owned(),
                    tool_name: "code_search".to_owned(),
                    arguments_json: json!({ "pattern": "foo", "path": bad }).to_string(),
                })
                .await
                .expect_err("code_search must deny escaped path");
            assert!(
                matches!(err, HarnessError::PathDenied(_)),
                "code_search({bad:?}) -> {err:?}"
            );

            let err = executor
                .execute_tool(ToolCallRequest {
                    call_id: "sh1".to_owned(),
                    tool_name: "shell_exec".to_owned(),
                    arguments_json: json!({ "command": "pwd", "cwd": bad }).to_string(),
                })
                .await
                .expect_err("shell_exec(cwd) must deny escaped path");
            assert!(
                matches!(err, HarnessError::PathDenied(_)),
                "shell_exec({bad:?}) -> {err:?}"
            );
        }

        // 1 回もリモート実行へ到達していないこと
        assert!(port.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn ssh_leaseのfs_readとfs_editはtruncatedとnulバイナリを拒否しサブスコープとbase64書込を使う()
     {
        // 1. truncated == true の拒否
        let trunc_port = MockRemoteExecPort::new(|_| RemoteExecOutput {
            exit_code: 0,
            stdout: "partial data".to_owned(),
            stderr: String::new(),
            duration_ms: 1,
            truncated: true,
        });
        let exec_trunc = ssh_test_executor(
            Arc::clone(&trunc_port) as Arc<dyn RemoteTargetExecPort>,
            None,
        );
        let read_err = exec_trunc
            .execute_tool(ToolCallRequest {
                call_id: "t1".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({ "path": "big.txt" }).to_string(),
            })
            .await
            .expect_err("truncated fs_read must fail");
        assert!(read_err.to_string().contains("truncated"));

        let edit_err = exec_trunc
            .execute_tool(ToolCallRequest {
                call_id: "t2".to_owned(),
                tool_name: "fs_edit".to_owned(),
                arguments_json: json!({
                    "path": "big.txt",
                    "old_text": "partial",
                    "new_text": "updated"
                })
                .to_string(),
            })
            .await
            .expect_err("truncated fs_edit must fail");
        assert!(edit_err.to_string().contains("truncated"));

        // 2. NUL 含有バイナリの拒否
        let bin_port = MockRemoteExecPort::new(|_| RemoteExecOutput {
            exit_code: 0,
            stdout: "abc\0def".to_owned(),
            stderr: String::new(),
            duration_ms: 1,
            truncated: false,
        });
        let exec_bin =
            ssh_test_executor(Arc::clone(&bin_port) as Arc<dyn RemoteTargetExecPort>, None);
        let bin_read_err = exec_bin
            .execute_tool(ToolCallRequest {
                call_id: "b1".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({ "path": "bin.dat" }).to_string(),
            })
            .await
            .expect_err("binary fs_read must fail");
        assert!(bin_read_err.to_string().contains("binary"));

        let bin_edit_err = exec_bin
            .execute_tool(ToolCallRequest {
                call_id: "b2".to_owned(),
                tool_name: "fs_edit".to_owned(),
                arguments_json: json!({
                    "path": "bin.dat",
                    "old_text": "abc",
                    "new_text": "xyz"
                })
                .to_string(),
            })
            .await
            .expect_err("binary fs_edit must fail");
        assert!(bin_edit_err.to_string().contains("binary"));

        // 3. サブスコープ伝搬 + Base64 アトミック書込 + fs_list の glob/除外
        let ok_port = MockRemoteExecPort::new(|cmd| {
            if cmd.contains("find ") {
                RemoteExecOutput {
                    exit_code: 0,
                    stdout: "/srv/app/src/main.rs\n/srv/app/.git/config\n/srv/app/node_modules/a.js\n/srv/app/README.md\n".to_owned(),
                    stderr: String::new(),
                    duration_ms: 1,
                    truncated: false,
                }
            } else {
                RemoteExecOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 1,
                    truncated: false,
                }
            }
        });
        let exec_sub = ssh_test_executor(
            Arc::clone(&ok_port) as Arc<dyn RemoteTargetExecPort>,
            Some("workdir:/srv/app".to_owned()),
        );
        let edit_ok = exec_sub
            .execute_tool(ToolCallRequest {
                call_id: "w1".to_owned(),
                tool_name: "fs_edit".to_owned(),
                arguments_json: json!({
                    "path": "src/main.rs",
                    "new_text": "fn main() {}",
                    "create_if_missing": true
                })
                .to_string(),
            })
            .await
            .expect("atomic base64 fs_edit should succeed");
        assert!(!edit_ok.is_error);

        let list_ok = exec_sub
            .execute_tool(ToolCallRequest {
                call_id: "l1".to_owned(),
                tool_name: "fs_list".to_owned(),
                arguments_json: json!({ "glob": "**/*.rs" }).to_string(),
            })
            .await
            .expect("fs_list with glob should succeed");
        assert_eq!(list_ok.content, "src/main.rs");

        let calls = ok_port.recorded_calls();
        assert_eq!(calls[0].0, "workdir:/srv/app");
        assert!(calls[0].1.contains("base64 -d"));
        assert!(calls[0].1.contains("mktemp"));
        assert_eq!(calls[1].0, "workdir:/srv/app");
    }

    #[tokio::test]
    async fn shell_exec実行中にtracked_pidsへ子プロセスpidが登録され完了後に除去される() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tracked = Arc::new(Mutex::new(HashSet::new()));
        let mut ctx =
            ToolExecutionContext::local(dir.path().to_path_buf(), dir.path().to_path_buf());
        ctx.tracked_pids = Some(Arc::clone(&tracked));

        let executor = BuiltinToolExecutor::new(ctx, vec![BuiltinToolKind::ShellExec]);
        let sleep_cmd = if cfg!(windows) {
            "ping -n 3 127.0.0.1 >nul"
        } else {
            "sleep 2"
        };

        let task = tokio::spawn(async move {
            executor
                .execute_tool(ToolCallRequest {
                    call_id: "sh_pid_1".to_owned(),
                    tool_name: "shell_exec".to_owned(),
                    arguments_json: json!({
                        "command": sleep_cmd,
                        "timeout_ms": 5000
                    })
                    .to_string(),
                })
                .await
        });

        let mut observed_non_empty = false;
        for _ in 0..80 {
            let snapshot: Vec<u32> = tracked
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .copied()
                .collect();
            if snapshot.iter().any(|&pid| pid > 0) {
                observed_non_empty = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            observed_non_empty,
            "expected shell_exec child PID to be recorded while running"
        );

        let result = task.await.expect("join shell_exec").expect("exec ok");
        assert!(!result.is_error);
        assert!(
            tracked.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "expected tracked_pids to be cleaned up after shell_exec completion"
        );
    }

    #[tokio::test]
    async fn fs_read_attachments_dirの通常読取とsymlink拒否を検証する() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        let data_dir = dir.path().join("data");
        let attachments_root = data_dir.join("attachments");
        let session_att = attachments_root.join("ses_valid_01");
        let secret_dir = dir.path().join("outside_secret");
        fs::create_dir_all(&ws).expect("ws");
        fs::create_dir_all(&session_att).expect("session_att");
        fs::create_dir_all(&secret_dir).expect("secret_dir");

        let ok_file = session_att.join("att_01_note.txt");
        fs::write(&ok_file, "attached ok\n").expect("write ok_file");
        let secret_file = secret_dir.join("secret.txt");
        fs::write(&secret_file, "top secret\n").expect("write secret_file");

        // 1. 実ディレクトリの attachments_dir は fs_read で読取可能
        let mut ctx_ok = ToolExecutionContext::local(ws.clone(), ws.clone());
        ctx_ok.attachments_dir = Some(session_att.clone());
        let exec_ok = BuiltinToolExecutor::new(ctx_ok, vec![BuiltinToolKind::FsRead]);
        let res = exec_ok
            .execute_tool(ToolCallRequest {
                call_id: "r_att_ok".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({ "path": ok_file.to_string_lossy() }).to_string(),
            })
            .await
            .expect("fs_read in real attachments_dir should succeed");
        assert!(!res.is_error);
        assert!(res.content.contains("attached ok"));

        // 2. attachments_dir 自体が symlink の場合は拒否される（作成権限がある環境で検証）
        let symlink_session_att = attachments_root.join("ses_symlink_02");
        #[cfg(unix)]
        let link_created = std::os::unix::fs::symlink(&secret_dir, &symlink_session_att).is_ok();
        #[cfg(windows)]
        let link_created =
            std::os::windows::fs::symlink_dir(&secret_dir, &symlink_session_att).is_ok();

        if link_created {
            let mut ctx_link = ToolExecutionContext::local(ws.clone(), ws.clone());
            ctx_link.attachments_dir = Some(symlink_session_att.clone());
            let exec_link = BuiltinToolExecutor::new(ctx_link, vec![BuiltinToolKind::FsRead]);
            let err = exec_link
                .execute_tool(ToolCallRequest {
                    call_id: "r_att_link".to_owned(),
                    tool_name: "fs_read".to_owned(),
                    arguments_json: json!({
                        "path": symlink_session_att.join("secret.txt").to_string_lossy()
                    })
                    .to_string(),
                })
                .await
                .expect_err("fs_read through symlink attachments_dir must fail");
            assert!(matches!(err, HarnessError::PathDenied(_)));
        }

        // 3. 親ディレクトリ attachments が symlink の場合も拒否される
        let symlink_parent_root = data_dir.join("attachments_symlink_root");
        #[cfg(unix)]
        let parent_link_created =
            std::os::unix::fs::symlink(dir.path(), &symlink_parent_root).is_ok();
        #[cfg(windows)]
        let parent_link_created =
            std::os::windows::fs::symlink_dir(dir.path(), &symlink_parent_root).is_ok();

        if parent_link_created {
            let mut ctx_parent_link = ToolExecutionContext::local(ws.clone(), ws.clone());
            ctx_parent_link.attachments_dir = Some(symlink_parent_root.join("outside_secret"));
            let exec_parent_link =
                BuiltinToolExecutor::new(ctx_parent_link, vec![BuiltinToolKind::FsRead]);
            let err = exec_parent_link
                .execute_tool(ToolCallRequest {
                    call_id: "r_att_parent_link".to_owned(),
                    tool_name: "fs_read".to_owned(),
                    arguments_json: json!({
                        "path": symlink_parent_root
                            .join("outside_secret")
                            .join("secret.txt")
                            .to_string_lossy()
                    })
                    .to_string(),
                })
                .await
                .expect_err("fs_read through symlink parent attachments dir must fail");
            assert!(matches!(err, HarnessError::PathDenied(_)));
        }
    }

    struct StubInboxAttentionBridge {
        posted: Arc<Mutex<Vec<AttentionRequest>>>,
        requested: Arc<Mutex<Vec<AttentionRequest>>>,
        decision: AttentionDecision,
    }

    #[async_trait]
    impl AttentionBridge for StubInboxAttentionBridge {
        async fn request_attention(
            &self,
            request: AttentionRequest,
        ) -> Result<AttentionDecision, HarnessError> {
            self.requested.lock().expect("lock").push(request);
            Ok(self.decision.clone())
        }

        async fn post_attention(&self, request: AttentionRequest) -> Result<String, HarnessError> {
            self.posted.lock().expect("lock").push(request);
            Ok("att_posted_1".to_owned())
        }
    }

    #[tokio::test]
    async fn inbox_taskは既定で非ブロッキング起票しwait_for_response時は応答を待つ() {
        let dir = tempfile::tempdir().expect("tempdir");
        let posted = Arc::new(Mutex::new(Vec::new()));
        let requested = Arc::new(Mutex::new(Vec::new()));
        let bridge = Arc::new(StubInboxAttentionBridge {
            posted: Arc::clone(&posted),
            requested: Arc::clone(&requested),
            decision: AttentionDecision::SelectOption {
                option_id: "opt_2".to_owned(),
            },
        });

        let mut ctx =
            ToolExecutionContext::local(dir.path().to_path_buf(), dir.path().to_path_buf());
        ctx.attention_bridge = Some(bridge);
        ctx.turn_id = Some("turn_inbox_1".to_owned());

        let exec = BuiltinToolExecutor::new(ctx, vec![BuiltinToolKind::InboxTask]);

        // 1. デフォルト（wait_for_response=false）: 非ブロッキング起票
        let non_blocking = exec
            .execute_tool(ToolCallRequest {
                call_id: "c_nb".to_owned(),
                tool_name: "inbox_task".to_owned(),
                arguments_json: json!({
                    "title": "PR 確認をお願いします",
                    "description": "テスト結果を確認してください"
                })
                .to_string(),
            })
            .await
            .expect("non-blocking inbox_task should succeed");
        assert!(!non_blocking.is_error);
        assert_eq!(
            non_blocking.content,
            "Inbox task created: PR 確認をお願いします"
        );
        {
            let guard = posted.lock().expect("lock");
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].kind, AttentionKind::AgentTask);
            assert_eq!(guard[0].title, "PR 確認をお願いします");
            assert_eq!(
                guard[0].payload_json.as_deref(),
                Some(r#"{"non_blocking":true}"#)
            );
            assert_eq!(guard[0].options.len(), 1);
            assert_eq!(guard[0].options[0].option_id, "acknowledge");
            assert_eq!(guard[0].options[0].label, "Acknowledge");
        }
        assert!(requested.lock().expect("lock").is_empty());

        // 2. wait_for_response=true: ブロッキングでユーザー応答を返す
        let blocking = exec
            .execute_tool(ToolCallRequest {
                call_id: "c_blk".to_owned(),
                tool_name: "inbox_task".to_owned(),
                arguments_json: json!({
                    "title": "デプロイ先を選択してください",
                    "options": ["staging", "production", "staging"],
                    "wait_for_response": true
                })
                .to_string(),
            })
            .await
            .expect("blocking inbox_task should return user answer");
        assert!(!blocking.is_error);
        assert_eq!(blocking.content, "production");
        {
            let guard = requested.lock().expect("lock");
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].kind, AttentionKind::AgentTask);
            assert_eq!(guard[0].payload_json, None);
            // 重複選択肢 "staging" は重複排除される
            assert_eq!(guard[0].options.len(), 2);
        }

        // 3. 120 文字超の選択肢ラベルは拒否される
        let oversized_err = exec
            .execute_tool(ToolCallRequest {
                call_id: "c_over".to_owned(),
                tool_name: "inbox_task".to_owned(),
                arguments_json: json!({
                    "title": "長すぎる選択肢",
                    "options": ["x".repeat(121)]
                })
                .to_string(),
            })
            .await
            .expect_err("oversized option label must fail");
        assert!(
            oversized_err
                .to_string()
                .contains("option label must be at most 120 characters")
        );
    }
}

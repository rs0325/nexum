//! `v1.5` 共有契約: 論理プロジェクト・サイドバー並べ替え/折り畳み・セッション/PTY 拡張・添付ステージング・ファイル/スキル候補検索。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{PermissionMode, SessionSummary, WorkspaceRecord};

/// プロジェクト・サイドバー・セッション/PTY 拡張・添付関連の JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const PROJECT_LIST: &str = "project.list";
    pub const PROJECT_CREATE: &str = "project.create";
    pub const PROJECT_UPDATE: &str = "project.update";
    pub const PROJECT_DELETE: &str = "project.delete";
    pub const PROJECT_REORDER: &str = "project.reorder";
    pub const WORKSPACE_UPDATE: &str = "workspace.update";
    pub const WORKSPACE_REBIND: &str = "workspace.rebind";
    pub const WORKSPACE_REORDER: &str = "workspace.reorder";
    pub const WORKSPACE_SEARCH_FILES: &str = "workspace.search_files";
    pub const WORKSPACE_LIST_SKILLS: &str = "workspace.list_skills";
    pub const SESSION_UPDATE: &str = "session.update";
    pub const SESSION_DELETE: &str = "session.delete";
    pub const SESSION_SET_COMPLETED: &str = "session.set_completed";
    pub const SESSION_REORDER: &str = "session.reorder";
    pub const SESSION_STAGE_ATTACHMENT: &str = "session.stage_attachment";
    pub const PTY_DELETE: &str = "pty.delete";
}

/// ワークスペース横断の論理プロジェクトレコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectRecord {
    pub project_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default)]
    #[ts(type = "number")]
    pub sort_order: i64,
    #[serde(default)]
    pub is_collapsed: bool,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `project.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectListResult {
    pub projects: Vec<ProjectRecord>,
}

/// `project.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectCreateParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
}

/// `project.update` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectUpdateParams {
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default)]
    pub update_color: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub color: Option<String>,
    #[serde(default)]
    pub update_description: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_collapsed: Option<bool>,
}

/// `project.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectDeleteParams {
    pub project_id: String,
}

/// `project.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectDeleteResult {
    pub deleted: bool,
    #[serde(default)]
    pub unassigned_session_ids: Vec<String>,
}

/// `project.reorder` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectReorderParams {
    pub project_ids: Vec<String>,
}

/// `project.reorder` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProjectReorderResult {
    pub projects: Vec<ProjectRecord>,
}

/// `workspace.update` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceUpdateParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_collapsed: Option<bool>,
}

/// `workspace.reorder` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceReorderParams {
    pub workspace_ids: Vec<String>,
}

/// `workspace.reorder` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceReorderResult {
    pub workspaces: Vec<WorkspaceRecord>,
}

/// `workspace.search_files` RPC パラメータ型（`@` ファイル参照オートコンプリート用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceSearchFilesParams {
    pub workspace_id: String,
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `workspace.search_files` の単一候補ファイル・ディレクトリ項目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceFileCandidate {
    pub relative_path: String,
    pub is_dir: bool,
}

/// `workspace.search_files` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceSearchFilesResult {
    pub files: Vec<WorkspaceFileCandidate>,
    pub truncated: bool,
}

/// `workspace.list_skills` RPC パラメータ型（`$` スキル参照オートコンプリート用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceListSkillsParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub query: Option<String>,
}

/// `workspace.list_skills` の単一スキル項目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceSkillItem {
    pub name: String,
    pub description: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path: Option<String>,
}

/// `workspace.list_skills` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceListSkillsResult {
    pub skills: Vec<WorkspaceSkillItem>,
}

/// `session.update` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionUpdateParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default)]
    pub update_project: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub update_model: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_override: Option<String>,
    #[serde(default)]
    pub update_reasoning_effort: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub update_permission_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub permission_mode: Option<PermissionMode>,
    // `true` のとき、消失したワークツリー紐づけを解除して作業ディレクトリをワークスペースルートへ戻す。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_worktree_path: Option<bool>,
    // 指定時、待機中セッションの実行ドライバーを切り替える（既存会話があれば Direct Self-Handover を自動設定）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub driver_id: Option<String>,
}

/// `session.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionDeleteParams {
    pub session_id: String,
    #[serde(default)]
    pub force_stop: bool,
}

/// `session.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionDeleteResult {
    pub deleted: bool,
}

/// `session.set_completed` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSetCompletedParams {
    pub session_id: String,
    pub completed: bool,
}

/// `session.set_completed` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSetCompletedResult {
    pub session: SessionSummary,
}

/// `session.reorder` の並べ替え対象スコープ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SessionReorderScope {
    Workspace,
    Project,
}

/// `session.reorder` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionReorderParams {
    pub scope: SessionReorderScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    pub session_ids: Vec<String>,
}

/// セッション表示順の更新エントリ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionOrderEntry {
    pub session_id: String,
    #[ts(type = "number")]
    pub sort_order: i64,
    #[ts(type = "number")]
    pub project_sort_order: i64,
}

/// `session.reorder` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionReorderResult {
    pub updated: Vec<SessionOrderEntry>,
}

/// `pty.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyDeleteParams {
    pub pty_id: String,
    #[serde(default)]
    pub force_kill: bool,
}

/// `pty.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyDeleteResult {
    pub deleted: bool,
}

/// プロンプト添付ファイルの種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PromptAttachmentKind {
    Image,
    TextFile,
    BinaryFile,
    Directory,
}

/// `session.stage_attachment` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionStageAttachmentParams {
    pub session_id: String,
    pub file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mime_type: Option<String>,
    pub data_base64: String,
}

/// ステージング済みプロンプト添付のメタデータ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct StagedAttachment {
    pub attachment_id: String,
    pub kind: PromptAttachmentKind,
    pub display_name: String,
    pub staged_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mime_type: Option<String>,
    #[ts(type = "number")]
    pub byte_length: u64,
}

/// `session.send_turn` に渡す添付指定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum PromptAttachmentInput {
    Staged {
        attachment_id: String,
    },
    HostPath {
        path: String,
        kind: PromptAttachmentKind,
    },
}

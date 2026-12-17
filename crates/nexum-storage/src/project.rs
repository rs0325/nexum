//! `v1.5` 永続化拡張: 論理プロジェクト CRUD・ワークスペース/セッション更新・並べ替え・完了切替・稼働時刻追跡。

use std::collections::HashSet;

use nexum_contracts::{
    ExecutionTarget, ProjectRecord, ProjectUpdateParams, SessionOrderEntry, SessionReorderParams,
    SessionReorderScope, SessionSummary, SessionUpdateParams, WorkspaceRecord,
};
use sqlx::{FromRow, QueryBuilder, Sqlite};

use crate::{SessionRow, SqliteStorage, StorageError, WorkspaceRow, i64_to_u64, u64_to_i64};

const MAX_PROJECT_NAME_CHARS: usize = 80;
const MAX_PROJECT_DESCRIPTION_CHARS: usize = 1000;
const MAX_WORKSPACE_NAME_CHARS: usize = 120;
const MAX_SESSION_TITLE_CHARS: usize = 200;
const MAX_REASONING_EFFORT_CHARS: usize = 32;
const MAX_DRIVER_ID_CHARS: usize = 128;
const REORDER_STEP: i64 = 1000;
// ドライバー切替の判定に使う予約ドライバー ID（storage は harness クレートへ依存しないため値を直接持つ）。
const SYSTEM_DRIVER_ID: &str = "system";
const BUILTIN_HARNESS_DRIVER_ID: &str = "nexum-harness";
const IMPORT_DRIVER_PREFIX: &str = "import:";

/// プロジェクト名のバリデーション・正規化を行う。
pub fn validate_project_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "project name must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_PROJECT_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "project name must be at most {MAX_PROJECT_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "project name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// プロジェクトカラー（`#RRGGBB`）のバリデーションを行う。
pub fn validate_project_color(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let bytes = value.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return Err(StorageError::InvalidData(
            "project color must match #RRGGBB hex format".to_owned(),
        ));
    }
    Ok(Some(value.to_owned()))
}

/// プロジェクト説明文のバリデーション・正規化を行う。
pub fn validate_project_description(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if value.chars().count() > MAX_PROJECT_DESCRIPTION_CHARS {
        return Err(StorageError::InvalidData(format!(
            "project description must be at most {MAX_PROJECT_DESCRIPTION_CHARS} characters"
        )));
    }
    Ok(Some(value.to_owned()))
}

fn validate_workspace_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "workspace name must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_WORKSPACE_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "workspace name must be at most {MAX_WORKSPACE_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "workspace name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_session_title(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "session title must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_SESSION_TITLE_CHARS {
        return Err(StorageError::InvalidData(format!(
            "session title must be at most {MAX_SESSION_TITLE_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "session title must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 切替先 `driver_id` をトリムし、空・制御文字・長さ超過・`system`・取込アーカイブ（`import:*`）を拒否する。
pub fn validate_driver_id(raw: &str) -> Result<&str, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.chars().count() > MAX_DRIVER_ID_CHARS
    {
        return Err(StorageError::InvalidData(format!(
            "driver_id must be 1-{MAX_DRIVER_ID_CHARS} characters without control characters"
        )));
    }
    if trimmed == SYSTEM_DRIVER_ID || trimmed.starts_with(IMPORT_DRIVER_PREFIX) {
        return Err(StorageError::InvalidData(format!(
            "sessions cannot switch to reserved driver: {trimmed}"
        )));
    }
    Ok(trimmed)
}

/// `reasoning_effort` パラメータをトリム・文字種・文字数検証する。
pub fn validate_reasoning_effort(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if value.chars().count() > MAX_REASONING_EFFORT_CHARS || value.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "reasoning_effort contains invalid characters or exceeds length limit".to_owned(),
        ));
    }
    Ok(Some(value.to_owned()))
}

#[derive(FromRow)]
struct ProjectRow {
    project_id: String,
    name: String,
    color: Option<String>,
    description: Option<String>,
    sort_order: i64,
    is_collapsed: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<ProjectRow> for ProjectRecord {
    type Error = StorageError;

    fn try_from(row: ProjectRow) -> Result<Self, Self::Error> {
        Ok(Self {
            project_id: row.project_id,
            name: row.name,
            color: row.color,
            description: row.description,
            sort_order: row.sort_order,
            is_collapsed: row.is_collapsed != 0,
            created_at_ms: i64_to_u64(row.created_at_ms, "projects.created_at_ms")?,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "projects.updated_at_ms")?,
        })
    }
}

impl SqliteStorage {
    // -------------------------------------------------------------------------
    // Project CRUD
    // -------------------------------------------------------------------------

    /// 登録済みプロジェクト一覧を表示順で返す。
    pub async fn list_projects(&self) -> Result<Vec<ProjectRecord>, StorageError> {
        let rows: Vec<ProjectRow> = sqlx::query_as(
            "SELECT project_id, name, color, description, sort_order, is_collapsed, \
                    created_at_ms, updated_at_ms \
             FROM projects \
             ORDER BY sort_order ASC, created_at_ms ASC, project_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// `project_id` でプロジェクトを取得する。
    pub async fn get_project(
        &self,
        project_id: &str,
    ) -> Result<Option<ProjectRecord>, StorageError> {
        let row: Option<ProjectRow> = sqlx::query_as(
            "SELECT project_id, name, color, description, sort_order, is_collapsed, \
                    created_at_ms, updated_at_ms \
             FROM projects WHERE project_id = ?1",
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 論理プロジェクトを新規作成する（`name` 重複時は `StorageError::Conflict`）。
    pub async fn create_project(
        &self,
        record: &ProjectRecord,
    ) -> Result<ProjectRecord, StorageError> {
        let name = validate_project_name(&record.name)?;
        let color = validate_project_color(record.color.as_deref())?;
        let description = validate_project_description(record.description.as_deref())?;
        let created_at_ms = u64_to_i64(record.created_at_ms, "project.created_at_ms")?;
        let updated_at_ms = u64_to_i64(record.updated_at_ms, "project.updated_at_ms")?;
        let is_collapsed = i64::from(record.is_collapsed);

        sqlx::query(
            "INSERT INTO projects \
             (project_id, name, color, description, sort_order, is_collapsed, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(&record.project_id)
        .bind(&name)
        .bind(&color)
        .bind(&description)
        .bind(record.sort_order)
        .bind(is_collapsed)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(ProjectRecord {
            project_id: record.project_id.clone(),
            name,
            color,
            description,
            sort_order: record.sort_order,
            is_collapsed: record.is_collapsed,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
        })
    }

    /// 論理プロジェクトを更新する（存在しない場合は `Ok(None)`）。
    pub async fn update_project(
        &self,
        params: &ProjectUpdateParams,
        updated_at_ms: u64,
    ) -> Result<Option<ProjectRecord>, StorageError> {
        let Some(existing) = self.get_project(&params.project_id).await? else {
            return Ok(None);
        };

        let next_name = match params.name.as_deref() {
            Some(raw) => validate_project_name(raw)?,
            None => existing.name,
        };
        let next_color = if params.update_color {
            validate_project_color(params.color.as_deref())?
        } else {
            existing.color
        };
        let next_description = if params.update_description {
            validate_project_description(params.description.as_deref())?
        } else {
            existing.description
        };
        let next_collapsed = params.is_collapsed.unwrap_or(existing.is_collapsed);
        let updated_at_i64 = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        sqlx::query(
            "UPDATE projects \
             SET name = ?1, color = ?2, description = ?3, is_collapsed = ?4, updated_at_ms = ?5 \
             WHERE project_id = ?6",
        )
        .bind(&next_name)
        .bind(&next_color)
        .bind(&next_description)
        .bind(i64::from(next_collapsed))
        .bind(updated_at_i64)
        .bind(&params.project_id)
        .execute(&self.pool)
        .await?;

        Ok(Some(ProjectRecord {
            project_id: existing.project_id,
            name: next_name,
            color: next_color,
            description: next_description,
            sort_order: existing.sort_order,
            is_collapsed: next_collapsed,
            created_at_ms: existing.created_at_ms,
            updated_at_ms,
        }))
    }

    /// 論理プロジェクトを安全に削除する。
    ///
    /// 配下セッションは削除せず `project_id = NULL, project_sort_order = 0` に退避し、
    /// 影響を受けた `unassigned_session_ids` を返す。対象プロジェクトが存在しない場合は `Ok(None)`。
    pub async fn delete_project(
        &self,
        project_id: &str,
        updated_at_ms: u64,
    ) -> Result<Option<Vec<String>>, StorageError> {
        let updated_at_i64 = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM projects WHERE project_id = ?1")
                .bind(project_id)
                .fetch_optional(&mut *tx)
                .await?;
        if exists.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }

        let unassigned_session_ids: Vec<String> = sqlx::query_scalar(
            "SELECT session_id FROM sessions \
             WHERE project_id = ?1 \
             ORDER BY project_sort_order ASC, updated_at_ms DESC, session_id ASC",
        )
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE sessions \
             SET project_id = NULL, project_sort_order = 0, updated_at_ms = ?1 \
             WHERE project_id = ?2",
        )
        .bind(updated_at_i64)
        .bind(project_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM projects WHERE project_id = ?1")
            .bind(project_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(Some(unassigned_session_ids))
    }

    /// プロジェクトの表示順を一括更新する（指定 ID 順に `(idx + 1) * 1000` を採番）。
    pub async fn reorder_projects(
        &self,
        project_ids: &[String],
        updated_at_ms: u64,
    ) -> Result<Vec<ProjectRecord>, StorageError> {
        let updated_at_i64 = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let existing_ids: Vec<String> = sqlx::query_scalar(
            "SELECT project_id FROM projects \
             ORDER BY sort_order ASC, created_at_ms ASC, project_id ASC",
        )
        .fetch_all(&mut *tx)
        .await?;

        let ordered = build_deterministic_order(project_ids, &existing_ids);
        for (idx, project_id) in ordered.iter().enumerate() {
            let sort_order = ((idx as i64) + 1) * REORDER_STEP;
            sqlx::query(
                "UPDATE projects SET sort_order = ?1, updated_at_ms = ?2 WHERE project_id = ?3",
            )
            .bind(sort_order)
            .bind(updated_at_i64)
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        }

        let rows: Vec<ProjectRow> = sqlx::query_as(
            "SELECT project_id, name, color, description, sort_order, is_collapsed, \
                    created_at_ms, updated_at_ms \
             FROM projects \
             ORDER BY sort_order ASC, created_at_ms ASC, project_id ASC",
        )
        .fetch_all(&mut *tx)
        .await?;

        tx.commit().await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    // -------------------------------------------------------------------------
    // Workspace 拡張（名称・折り畳み・並べ替え）
    // -------------------------------------------------------------------------

    /// ワークスペースの名称および折り畳み状態を更新する。
    pub async fn update_workspace(
        &self,
        workspace_id: &str,
        name: Option<&str>,
        is_collapsed: Option<bool>,
        updated_at_ms: u64,
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let Some(existing) = self.get_workspace(workspace_id).await? else {
            return Ok(None);
        };

        let next_name = match name {
            Some(raw) => validate_workspace_name(raw)?,
            None => existing.name,
        };
        let next_collapsed = is_collapsed.unwrap_or(existing.is_collapsed);
        let updated_at_i64 = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        sqlx::query(
            "UPDATE workspaces \
             SET name = ?1, is_collapsed = ?2, updated_at_ms = ?3 \
             WHERE workspace_id = ?4",
        )
        .bind(&next_name)
        .bind(i64::from(next_collapsed))
        .bind(updated_at_i64)
        .bind(workspace_id)
        .execute(&self.pool)
        .await?;

        Ok(Some(WorkspaceRecord {
            workspace_id: existing.workspace_id,
            name: next_name,
            root_path: existing.root_path,
            is_git_repo: existing.is_git_repo,
            dock_layout_json: existing.dock_layout_json,
            sort_order: existing.sort_order,
            is_collapsed: next_collapsed,
            is_scratch: existing.is_scratch,
            root_missing: existing.root_missing,
            created_at_ms: existing.created_at_ms,
            updated_at_ms,
        }))
    }

    /// ワークスペースの表示順を一括更新する。
    pub async fn reorder_workspaces(
        &self,
        workspace_ids: &[String],
        updated_at_ms: u64,
    ) -> Result<Vec<WorkspaceRecord>, StorageError> {
        let _ = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let existing_ids: Vec<String> = sqlx::query_scalar(
            "SELECT workspace_id FROM workspaces \
             ORDER BY sort_order ASC, updated_at_ms DESC, workspace_id ASC",
        )
        .fetch_all(&mut *tx)
        .await?;

        let ordered = build_deterministic_order(workspace_ids, &existing_ids);
        for (idx, workspace_id) in ordered.iter().enumerate() {
            let sort_order = ((idx as i64) + 1) * REORDER_STEP;
            sqlx::query("UPDATE workspaces SET sort_order = ?1 WHERE workspace_id = ?2")
                .bind(sort_order)
                .bind(workspace_id)
                .execute(&mut *tx)
                .await?;
        }

        let rows: Vec<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, \
                    sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms \
             FROM workspaces \
             ORDER BY sort_order ASC, updated_at_ms DESC, workspace_id ASC",
        )
        .fetch_all(&mut *tx)
        .await?;

        tx.commit().await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    // -------------------------------------------------------------------------
    // Session 拡張（フィルタ一覧・更新・削除・完了切替・並べ替え・稼働時刻）
    // -------------------------------------------------------------------------

    /// ワークスペース・プロジェクト・完了状態で絞り込んだセッション一覧を取得する。
    pub async fn list_sessions_filtered(
        &self,
        workspace_id: Option<&str>,
        project_id: Option<&str>,
        include_completed: bool,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                    title, status, target_json, worktree_path, model_override, reasoning_effort, \
                    permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                    last_turn_started_at_ms, last_output_at_ms, harness_name, \
                    harness_role, workflow_run_id, workflow_stage_id, last_error, \
                    created_at_ms, updated_at_ms \
             FROM sessions WHERE 1=1",
        );

        if let Some(ws_id) = workspace_id {
            qb.push(" AND workspace_id = ").push_bind(ws_id);
        }
        if let Some(proj_id) = project_id {
            qb.push(" AND project_id = ").push_bind(proj_id);
        }
        if !include_completed {
            qb.push(" AND completed_at_ms IS NULL");
        }

        if project_id.is_some() {
            qb.push(" ORDER BY project_sort_order ASC, updated_at_ms DESC, session_id ASC");
        } else {
            qb.push(" ORDER BY sort_order ASC, updated_at_ms DESC, session_id ASC");
        }

        let rows: Vec<SessionRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// セッションのタイトル・プロジェクト・モデル上書き・思考レベル・権限モード・ドライバーを更新する。
    ///
    /// `clear_worktree_path == Some(true)` のときはワークツリー紐づけを解除し、ローカル実行先を
    /// 所属ワークスペースのルートへ戻す。`driver_id` が現在と異なる場合は旧ドライバー固有の
    /// `external_session_id` を破棄し、内蔵ハーネス以外へ切り替えるときはハーネス名・ロールも外す。
    /// 既存イベントがあれば `self_handover_upto_seq_id` を最大 `seq_id` に設定し、次ターンで
    /// Direct Self-Handover により直近会話を引き継ぐ。不正な `driver_id`（[`validate_driver_id`]）、
    /// `system` セッション・取込アーカイブ（`import:*`）からの切替は [`StorageError::InvalidData`]
    /// を返す。全項目を検証してから単一の UPDATE で反映するため、検証エラー時は何も変更しない。
    pub async fn update_session(
        &self,
        params: &SessionUpdateParams,
        updated_at_ms: u64,
    ) -> Result<Option<SessionSummary>, StorageError> {
        let Some(existing) = self.get_session(&params.session_id).await? else {
            return Ok(None);
        };

        let next_title = match params.title.as_deref() {
            Some(raw) => validate_session_title(raw)?,
            None => existing.title.clone(),
        };

        let (next_project_id, next_project_sort_order) = if params.update_project {
            match params
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(proj_id) => {
                    if self.get_project(proj_id).await?.is_none() {
                        return Err(StorageError::NotFound(format!(
                            "project not found: {proj_id}"
                        )));
                    }
                    let sort = if existing.project_id.as_deref() == Some(proj_id) {
                        existing.project_sort_order
                    } else {
                        0
                    };
                    (Some(proj_id.to_owned()), sort)
                }
                None => (None, 0),
            }
        } else {
            (existing.project_id.clone(), existing.project_sort_order)
        };

        let next_model_override = if params.update_model {
            params
                .model_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            existing.model_override.clone()
        };

        let next_reasoning_effort = if params.update_reasoning_effort {
            validate_reasoning_effort(params.reasoning_effort.as_deref())?
        } else {
            existing.reasoning_effort.clone()
        };

        let next_permission_mode = if params.update_permission_mode.unwrap_or(false) {
            params.permission_mode.unwrap_or_default()
        } else {
            existing.effective_permission_mode()
        };

        let (next_target, next_worktree_path) = if params.clear_worktree_path == Some(true) {
            let root_path: Option<String> =
                sqlx::query_scalar("SELECT root_path FROM workspaces WHERE workspace_id = ?1")
                    .bind(&existing.workspace_id)
                    .fetch_optional(&self.pool)
                    .await?;
            let Some(working_dir) = root_path else {
                return Err(StorageError::NotFound(format!(
                    "workspace not found: {}",
                    existing.workspace_id
                )));
            };
            (ExecutionTarget::Local { working_dir }, None)
        } else {
            (existing.target.clone(), existing.worktree_path.clone())
        };

        let next_driver_id = match params.driver_id.as_deref() {
            Some(raw) => validate_driver_id(raw)?,
            None => existing.driver_id.as_str(),
        };
        let driver_changed = next_driver_id != existing.driver_id;
        if driver_changed
            && (existing.driver_id == SYSTEM_DRIVER_ID
                || existing.driver_id.starts_with(IMPORT_DRIVER_PREFIX))
        {
            return Err(StorageError::InvalidData(format!(
                "{} sessions cannot switch drivers",
                existing.driver_id
            )));
        }
        let clear_harness = driver_changed && next_driver_id != BUILTIN_HARNESS_DRIVER_ID;

        let updated_at_i64 = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        // ドライバー切替時の外部セッション破棄とハンドオーバー境界の設定は、
        // 同一 UPDATE 内のサブクエリで評価して原子的に反映する。
        sqlx::query(
            "UPDATE sessions \
             SET title = ?1, project_id = ?2, project_sort_order = ?3, \
                 model_override = ?4, reasoning_effort = ?5, permission_mode = ?6, \
                 target_json = ?7, worktree_path = ?8, updated_at_ms = ?9, \
                 driver_id = ?11, \
                 external_session_id = CASE WHEN ?12 THEN NULL ELSE external_session_id END, \
                 harness_name = CASE WHEN ?13 THEN NULL ELSE harness_name END, \
                 harness_role = CASE WHEN ?13 THEN NULL ELSE harness_role END, \
                 self_handover_upto_seq_id = CASE WHEN ?12 THEN \
                     (SELECT MAX(seq_id) FROM session_events \
                      WHERE session_id = ?10 AND seq_id > 0) \
                     ELSE self_handover_upto_seq_id END \
             WHERE session_id = ?10",
        )
        .bind(&next_title)
        .bind(&next_project_id)
        .bind(next_project_sort_order)
        .bind(&next_model_override)
        .bind(&next_reasoning_effort)
        .bind(next_permission_mode.as_str())
        .bind(serde_json::to_string(&next_target)?)
        .bind(&next_worktree_path)
        .bind(updated_at_i64)
        .bind(&params.session_id)
        .bind(next_driver_id)
        .bind(driver_changed)
        .bind(clear_harness)
        .execute(&self.pool)
        .await?;

        self.get_session(&params.session_id).await
    }

    /// セッションを削除する（配下の events / messages + FTS5 / attentions / compactions / edges / glossary 等がカスケード削除）。
    pub async fn delete_session(&self, session_id: &str) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM sessions WHERE session_id = ?1")
            .bind(session_id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }

    /// 指定セッションが稼働中ワークフロー（`running` / `waiting_gate`）に紐づいているか判定する。
    pub async fn has_active_workflow_for_session(
        &self,
        session_id: &str,
    ) -> Result<bool, StorageError> {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 \
             FROM workflow_stage_runs s \
             JOIN workflow_runs r ON r.workflow_run_id = s.workflow_run_id \
             WHERE s.session_id = ?1 AND r.status IN ('running', 'waiting_gate') \
             LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(found.is_some())
    }

    /// セッションの手動完了状態を切り替える。
    pub async fn set_session_completed(
        &self,
        session_id: &str,
        completed: bool,
        timestamp_ms: u64,
    ) -> Result<Option<SessionSummary>, StorageError> {
        let ts_i64 = u64_to_i64(timestamp_ms, "timestamp_ms")?;
        let completed_at: Option<i64> = if completed { Some(ts_i64) } else { None };

        let result = sqlx::query(
            "UPDATE sessions \
             SET completed_at_ms = ?1, updated_at_ms = ?2 \
             WHERE session_id = ?3",
        )
        .bind(completed_at)
        .bind(ts_i64)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_session(session_id).await
    }

    /// セッションの表示順をスコープ（Workspace / Project）単位で一括更新する。
    pub async fn reorder_sessions(
        &self,
        params: &SessionReorderParams,
        updated_at_ms: u64,
    ) -> Result<Vec<SessionOrderEntry>, StorageError> {
        let _ = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let existing_rows: Vec<(String, i64, i64)> = match params.scope {
            SessionReorderScope::Workspace => {
                let ws_id = params
                    .workspace_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        StorageError::InvalidData(
                            "workspace_id is required when scope is workspace".to_owned(),
                        )
                    })?;
                sqlx::query_as(
                    "SELECT session_id, sort_order, project_sort_order \
                     FROM sessions WHERE workspace_id = ?1 \
                     ORDER BY sort_order ASC, updated_at_ms DESC, session_id ASC",
                )
                .bind(ws_id)
                .fetch_all(&mut *tx)
                .await?
            }
            SessionReorderScope::Project => {
                let proj_id = params
                    .project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        StorageError::InvalidData(
                            "project_id is required when scope is project".to_owned(),
                        )
                    })?;
                sqlx::query_as(
                    "SELECT session_id, sort_order, project_sort_order \
                     FROM sessions WHERE project_id = ?1 \
                     ORDER BY project_sort_order ASC, updated_at_ms DESC, session_id ASC",
                )
                .bind(proj_id)
                .fetch_all(&mut *tx)
                .await?
            }
        };

        let existing_ids: Vec<String> = existing_rows.iter().map(|(id, _, _)| id.clone()).collect();
        let ordered = build_deterministic_order(&params.session_ids, &existing_ids);

        let mut updated = Vec::with_capacity(ordered.len());
        for (idx, session_id) in ordered.iter().enumerate() {
            let new_order = ((idx as i64) + 1) * REORDER_STEP;
            let current = existing_rows
                .iter()
                .find(|(id, _, _)| id == session_id)
                .copied_orders();
            match params.scope {
                SessionReorderScope::Workspace => {
                    sqlx::query("UPDATE sessions SET sort_order = ?1 WHERE session_id = ?2")
                        .bind(new_order)
                        .bind(session_id)
                        .execute(&mut *tx)
                        .await?;
                    updated.push(SessionOrderEntry {
                        session_id: session_id.clone(),
                        sort_order: new_order,
                        project_sort_order: current.1,
                    });
                }
                SessionReorderScope::Project => {
                    sqlx::query(
                        "UPDATE sessions SET project_sort_order = ?1 WHERE session_id = ?2",
                    )
                    .bind(new_order)
                    .bind(session_id)
                    .execute(&mut *tx)
                    .await?;
                    updated.push(SessionOrderEntry {
                        session_id: session_id.clone(),
                        sort_order: current.0,
                        project_sort_order: new_order,
                    });
                }
            }
        }

        tx.commit().await?;
        Ok(updated)
    }

    /// ターン開始時刻 `last_turn_started_at_ms` を永続化する。
    pub async fn touch_session_turn_started(
        &self,
        session_id: &str,
        timestamp_ms: u64,
    ) -> Result<bool, StorageError> {
        let ts_i64 = u64_to_i64(timestamp_ms, "timestamp_ms")?;
        let result = sqlx::query(
            "UPDATE sessions \
             SET last_turn_started_at_ms = ?1, updated_at_ms = MAX(updated_at_ms, ?1) \
             WHERE session_id = ?2",
        )
        .bind(ts_i64)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// 最終アシスタント出力時刻 `last_output_at_ms` を永続化する。
    pub async fn touch_session_output(
        &self,
        session_id: &str,
        timestamp_ms: u64,
    ) -> Result<bool, StorageError> {
        let ts_i64 = u64_to_i64(timestamp_ms, "timestamp_ms")?;
        let result = sqlx::query(
            "UPDATE sessions \
             SET last_output_at_ms = ?1, updated_at_ms = MAX(updated_at_ms, ?1) \
             WHERE session_id = ?2",
        )
        .bind(ts_i64)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }
}

trait ExistingOrderExt {
    fn copied_orders(self) -> (i64, i64);
}

impl ExistingOrderExt for Option<&(String, i64, i64)> {
    fn copied_orders(self) -> (i64, i64) {
        self.map_or((0, 0), |(_, s, p)| (*s, *p))
    }
}

/// 指定 ID 列（存在する重複除去済み ID）を先頭に、未指定の既存 ID を後続に並べる決定論的順序を構築する。
fn build_deterministic_order(requested: &[String], existing: &[String]) -> Vec<String> {
    let existing_set: HashSet<&str> = existing.iter().map(String::as_str).collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(existing.len());
    let mut ordered = Vec::with_capacity(existing.len());

    for id in requested {
        let s = id.as_str();
        if existing_set.contains(s) && seen.insert(s) {
            ordered.push(id.clone());
        }
    }
    for id in existing {
        if seen.insert(id.as_str()) {
            ordered.push(id.clone());
        }
    }
    ordered
}

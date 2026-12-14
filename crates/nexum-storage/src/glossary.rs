//! `v1.2` / `v1.5` 略語・専門用語ハイブリッドアシスト永続化層（4 スコープ対応）。

use std::collections::HashSet;

use nexum_contracts::{
    GlossaryCategoryKind, GlossaryConflictPolicy, GlossaryEntryRecord, GlossaryEntrySource,
    GlossaryExtraSense, GlossaryImportScopeParams, GlossaryImportScopeResult, GlossaryListParams,
    GlossaryScope, GlossaryScopeTarget, GlossarySettings, GlossarySettingsUpdateParams,
    GlossaryUpsertParams,
};
use nexum_core::id::new_id;
use sqlx::{FromRow, QueryBuilder, Sqlite};

use crate::{SqliteStorage, StorageError, i64_to_u64, u64_to_i64};

const MIN_MAX_CONTEXT_CHARS: u32 = 80;
const MAX_MAX_CONTEXT_CHARS: u32 = 400;
const DEFAULT_MAX_CONTEXT_CHARS: u32 = 300;
const MIN_TIMEOUT_SECS: u32 = 5;
const MAX_TIMEOUT_SECS: u32 = 60;
const DEFAULT_TIMEOUT_SECS: u32 = 25;
/// SQLite バインドパラメータ上限を絶対に超えないよう `IN (...)` を安全サイズでチャンク分割する。
const IMPORT_ENTRY_ID_CHUNK_SIZE: usize = 500;

/// 用語文字列を正規化検索キーへ変換する。
///
/// 前後空白を除去し、連続する空白を単一スペースに折り畳み、ASCII 英字を大文字化する。
pub fn normalize_term_key(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    let mut prev_space = false;
    for ch in term.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch.to_ascii_uppercase());
            prev_space = false;
        }
    }
    out
}

/// 検証済みの 4 スコープ排他ターゲット。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGlossaryScope {
    pub scope: GlossaryScope,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub scope_key: String,
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// `GlossaryScopeTarget` を 4 スコープ排他規則に従って検証・解決する。
pub fn resolve_glossary_scope_target(
    target: &GlossaryScopeTarget,
) -> Result<ResolvedGlossaryScope, StorageError> {
    let proj = non_empty_trimmed(target.project_id.as_deref());
    let ws = non_empty_trimmed(target.workspace_id.as_deref());
    let sess = non_empty_trimmed(target.session_id.as_deref());

    match target.scope {
        GlossaryScope::Global => {
            if proj.is_some() || ws.is_some() || sess.is_some() {
                return Err(StorageError::InvalidData(
                    "global glossary scope must not specify project_id, workspace_id, or session_id"
                        .to_owned(),
                ));
            }
            Ok(ResolvedGlossaryScope {
                scope: GlossaryScope::Global,
                project_id: None,
                workspace_id: None,
                session_id: None,
                scope_key: "global".to_owned(),
            })
        }
        GlossaryScope::Project => {
            let Some(project_id) = proj else {
                return Err(StorageError::InvalidData(
                    "project glossary scope requires non-empty project_id".to_owned(),
                ));
            };
            if ws.is_some() || sess.is_some() {
                return Err(StorageError::InvalidData(
                    "project glossary scope must not specify workspace_id or session_id".to_owned(),
                ));
            }
            Ok(ResolvedGlossaryScope {
                scope: GlossaryScope::Project,
                project_id: Some(project_id.to_owned()),
                workspace_id: None,
                session_id: None,
                scope_key: format!("proj:{project_id}"),
            })
        }
        GlossaryScope::Workspace => {
            let Some(workspace_id) = ws else {
                return Err(StorageError::InvalidData(
                    "workspace glossary scope requires non-empty workspace_id".to_owned(),
                ));
            };
            if proj.is_some() || sess.is_some() {
                return Err(StorageError::InvalidData(
                    "workspace glossary scope must not specify project_id or session_id".to_owned(),
                ));
            }
            Ok(ResolvedGlossaryScope {
                scope: GlossaryScope::Workspace,
                project_id: None,
                workspace_id: Some(workspace_id.to_owned()),
                session_id: None,
                scope_key: format!("ws:{workspace_id}"),
            })
        }
        GlossaryScope::Session => {
            let Some(session_id) = sess else {
                return Err(StorageError::InvalidData(
                    "session glossary scope requires non-empty session_id".to_owned(),
                ));
            };
            if proj.is_some() || ws.is_some() {
                return Err(StorageError::InvalidData(
                    "session glossary scope must not specify project_id or workspace_id".to_owned(),
                ));
            }
            Ok(ResolvedGlossaryScope {
                scope: GlossaryScope::Session,
                project_id: None,
                workspace_id: None,
                session_id: Some(session_id.to_owned()),
                scope_key: format!("sess:{session_id}"),
            })
        }
    }
}

fn category_to_str(category: GlossaryCategoryKind) -> &'static str {
    match category {
        GlossaryCategoryKind::Testing => "testing",
        GlossaryCategoryKind::CicdGit => "cicd_git",
        GlossaryCategoryKind::WebNetwork => "web_network",
        GlossaryCategoryKind::Security => "security",
        GlossaryCategoryKind::DbStorage => "db_storage",
        GlossaryCategoryKind::OsRuntime => "os_runtime",
        GlossaryCategoryKind::Architecture => "architecture",
        GlossaryCategoryKind::AiAgent => "ai_agent",
        GlossaryCategoryKind::CloudInfra => "cloud_infra",
        GlossaryCategoryKind::Custom => "custom",
    }
}

fn parse_category(raw: &str) -> Result<GlossaryCategoryKind, StorageError> {
    match raw {
        "testing" => Ok(GlossaryCategoryKind::Testing),
        "cicd_git" => Ok(GlossaryCategoryKind::CicdGit),
        "web_network" => Ok(GlossaryCategoryKind::WebNetwork),
        "security" => Ok(GlossaryCategoryKind::Security),
        "db_storage" => Ok(GlossaryCategoryKind::DbStorage),
        "os_runtime" => Ok(GlossaryCategoryKind::OsRuntime),
        "architecture" => Ok(GlossaryCategoryKind::Architecture),
        "ai_agent" => Ok(GlossaryCategoryKind::AiAgent),
        "cloud_infra" => Ok(GlossaryCategoryKind::CloudInfra),
        "custom" => Ok(GlossaryCategoryKind::Custom),
        other => Err(StorageError::InvalidData(format!(
            "unknown glossary category: {other}"
        ))),
    }
}

fn source_to_str(source: GlossaryEntrySource) -> &'static str {
    match source {
        GlossaryEntrySource::Manual => "manual",
        GlossaryEntrySource::AgentCache => "agent_cache",
        GlossaryEntrySource::Imported => "imported",
    }
}

fn parse_source(raw: &str) -> Result<GlossaryEntrySource, StorageError> {
    match raw {
        "manual" => Ok(GlossaryEntrySource::Manual),
        "agent_cache" => Ok(GlossaryEntrySource::AgentCache),
        "imported" => Ok(GlossaryEntrySource::Imported),
        other => Err(StorageError::InvalidData(format!(
            "unknown glossary source: {other}"
        ))),
    }
}

#[derive(Debug, FromRow)]
struct GlossaryEntryRow {
    entry_id: String,
    project_id: Option<String>,
    workspace_id: Option<String>,
    session_id: Option<String>,
    scope_key: String,
    term: String,
    term_key: String,
    aliases_json: String,
    expansion: Option<String>,
    summary: String,
    context_note: Option<String>,
    category: String,
    extra_senses_json: String,
    source: String,
    agent_driver_id: Option<String>,
    agent_model: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<GlossaryEntryRow> for GlossaryEntryRecord {
    type Error = StorageError;

    fn try_from(row: GlossaryEntryRow) -> Result<Self, Self::Error> {
        let scope = match (
            row.project_id.as_deref(),
            row.workspace_id.as_deref(),
            row.session_id.as_deref(),
        ) {
            (None, None, None) => GlossaryScope::Global,
            (Some(_), None, None) => GlossaryScope::Project,
            (None, Some(_), None) => GlossaryScope::Workspace,
            (None, None, Some(_)) => GlossaryScope::Session,
            _ => {
                return Err(StorageError::InvalidData(format!(
                    "glossary entry {} has inconsistent scope columns (scope_key={})",
                    row.entry_id, row.scope_key
                )));
            }
        };
        let aliases: Vec<String> = serde_json::from_str(&row.aliases_json)?;
        let extra_senses: Vec<GlossaryExtraSense> = serde_json::from_str(&row.extra_senses_json)?;
        let category = parse_category(&row.category)?;
        let source = parse_source(&row.source)?;
        let created_at_ms = i64_to_u64(row.created_at_ms, "glossary.created_at_ms")?;
        let updated_at_ms = i64_to_u64(row.updated_at_ms, "glossary.updated_at_ms")?;

        Ok(Self {
            entry_id: row.entry_id,
            scope,
            project_id: row.project_id,
            workspace_id: row.workspace_id,
            session_id: row.session_id,
            term: row.term,
            term_key: row.term_key,
            aliases,
            expansion: row.expansion,
            summary: row.summary,
            context_note: row.context_note,
            category,
            extra_senses,
            source,
            agent_driver_id: row.agent_driver_id,
            agent_model: row.agent_model,
            created_at_ms,
            updated_at_ms,
        })
    }
}

#[derive(Debug, FromRow)]
struct GlossarySettingsRow {
    annotations_enabled: i64,
    highlight_unknown_acronyms: i64,
    auto_extract_conversation: i64,
    agent_enabled: i64,
    driver_id: Option<String>,
    model_override: Option<String>,
    harness_name: Option<String>,
    auto_cache: i64,
    max_context_chars: i64,
    timeout_secs: i64,
    updated_at_ms: i64,
}

impl TryFrom<GlossarySettingsRow> for GlossarySettings {
    type Error = StorageError;

    fn try_from(row: GlossarySettingsRow) -> Result<Self, Self::Error> {
        let max_context_chars = u32::try_from(row.max_context_chars).map_err(|_| {
            StorageError::InvalidData(format!(
                "glossary_settings.max_context_chars out of u32 range: {}",
                row.max_context_chars
            ))
        })?;
        let timeout_secs = u32::try_from(row.timeout_secs).map_err(|_| {
            StorageError::InvalidData(format!(
                "glossary_settings.timeout_secs out of u32 range: {}",
                row.timeout_secs
            ))
        })?;
        let updated_at_ms = i64_to_u64(row.updated_at_ms, "glossary_settings.updated_at_ms")?;

        Ok(Self {
            annotations_enabled: row.annotations_enabled != 0,
            highlight_unknown_acronyms: row.highlight_unknown_acronyms != 0,
            auto_extract_conversation: row.auto_extract_conversation != 0,
            agent_enabled: row.agent_enabled != 0,
            driver_id: row.driver_id,
            model_override: row.model_override,
            harness_name: row.harness_name,
            auto_cache: row.auto_cache != 0,
            max_context_chars,
            timeout_secs,
            updated_at_ms,
        })
    }
}

const SELECT_GLOSSARY_COLUMNS: &str = "SELECT entry_id, project_id, workspace_id, session_id, scope_key, \
     term, term_key, aliases_json, expansion, summary, context_note, category, \
     extra_senses_json, source, agent_driver_id, agent_model, created_at_ms, updated_at_ms \
     FROM glossary_entries";

async fn ensure_resolved_scope_exists<'e, E>(
    executor: E,
    resolved: &ResolvedGlossaryScope,
) -> Result<(), StorageError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    match resolved.scope {
        GlossaryScope::Global => Ok(()),
        GlossaryScope::Project => {
            let id = resolved.project_id.as_deref().unwrap_or_default();
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM projects WHERE project_id = ?1")
                    .bind(id)
                    .fetch_optional(executor)
                    .await?;
            if exists.is_none() {
                return Err(StorageError::NotFound(format!("project not found: {id}")));
            }
            Ok(())
        }
        GlossaryScope::Workspace => {
            let id = resolved.workspace_id.as_deref().unwrap_or_default();
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM workspaces WHERE workspace_id = ?1")
                    .bind(id)
                    .fetch_optional(executor)
                    .await?;
            if exists.is_none() {
                return Err(StorageError::NotFound(format!("workspace not found: {id}")));
            }
            Ok(())
        }
        GlossaryScope::Session => {
            let id = resolved.session_id.as_deref().unwrap_or_default();
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM sessions WHERE session_id = ?1")
                    .bind(id)
                    .fetch_optional(executor)
                    .await?;
            if exists.is_none() {
                return Err(StorageError::NotFound(format!("session not found: {id}")));
            }
            Ok(())
        }
    }
}

impl SqliteStorage {
    /// 指定セッションの所属 `(workspace_id, project_id)` を取得する。
    ///
    /// `glossary.explain` のクロスワークスペース混在防止と `project_id` 未指定時の自動補完に用いる。
    pub async fn get_session_scope_context(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, Option<String>)>, StorageError> {
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT workspace_id, project_id FROM sessions WHERE session_id = ?1")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    /// 指定した 4 スコープターゲットの実体（`projects` / `workspaces` / `sessions`）が存在するか確認する。
    pub async fn glossary_scope_target_exists(
        &self,
        target: &GlossaryScopeTarget,
    ) -> Result<bool, StorageError> {
        let resolved = resolve_glossary_scope_target(target)?;
        match ensure_resolved_scope_exists(&self.pool, &resolved).await {
            Ok(()) => Ok(true),
            Err(StorageError::NotFound(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// 4 スコープ対応の辞書エントリ一覧を取得する。
    ///
    /// - `params.scope` が指定された場合は該当単一スコープのみを返す（`include_global == Some(true)` 時は Global も併合）。
    /// - `params.scope` が未指定の場合は、指定された `session_id` / `workspace_id` / `project_id` および
    ///   `include_global`（既定 `true`）のスコープをまとめて返す。
    pub async fn list_glossary_entries_for_params(
        &self,
        params: &GlossaryListParams,
    ) -> Result<Vec<GlossaryEntryRecord>, StorageError> {
        let mut scope_keys: Vec<String> = Vec::with_capacity(4);

        if let Some(explicit_scope) = params.scope {
            match explicit_scope {
                GlossaryScope::Global => {
                    scope_keys.push("global".to_owned());
                }
                GlossaryScope::Project => {
                    let Some(pid) = non_empty_trimmed(params.project_id.as_deref()) else {
                        return Err(StorageError::InvalidData(
                            "project glossary list requires non-empty project_id".to_owned(),
                        ));
                    };
                    scope_keys.push(format!("proj:{pid}"));
                    if params.include_global == Some(true) {
                        scope_keys.push("global".to_owned());
                    }
                }
                GlossaryScope::Workspace => {
                    let Some(wid) = non_empty_trimmed(params.workspace_id.as_deref()) else {
                        return Err(StorageError::InvalidData(
                            "workspace glossary list requires non-empty workspace_id".to_owned(),
                        ));
                    };
                    scope_keys.push(format!("ws:{wid}"));
                    if params.include_global == Some(true) {
                        scope_keys.push("global".to_owned());
                    }
                }
                GlossaryScope::Session => {
                    let Some(sid) = non_empty_trimmed(params.session_id.as_deref()) else {
                        return Err(StorageError::InvalidData(
                            "session glossary list requires non-empty session_id".to_owned(),
                        ));
                    };
                    scope_keys.push(format!("sess:{sid}"));
                    if params.include_global == Some(true) {
                        scope_keys.push("global".to_owned());
                    }
                }
            }
        } else {
            if let Some(sid) = non_empty_trimmed(params.session_id.as_deref()) {
                scope_keys.push(format!("sess:{sid}"));
            }
            if let Some(wid) = non_empty_trimmed(params.workspace_id.as_deref()) {
                scope_keys.push(format!("ws:{wid}"));
            }
            if let Some(pid) = non_empty_trimmed(params.project_id.as_deref()) {
                scope_keys.push(format!("proj:{pid}"));
            }
            if params.include_global.unwrap_or(true) {
                scope_keys.push("global".to_owned());
            }
        }

        if scope_keys.is_empty() {
            return Ok(Vec::new());
        }

        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(SELECT_GLOSSARY_COLUMNS);
        qb.push(" WHERE scope_key IN (");
        {
            let mut separated = qb.separated(", ");
            for key in &scope_keys {
                separated.push_bind(key);
            }
        }
        qb.push(") ORDER BY updated_at_ms DESC, entry_id ASC");

        let rows: Vec<GlossaryEntryRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 互換ヘルパー: Workspace + Global 辞書エントリ一覧を取得する。
    pub async fn list_glossary_entries(
        &self,
        workspace_id: Option<&str>,
        include_global: bool,
    ) -> Result<Vec<GlossaryEntryRecord>, StorageError> {
        self.list_glossary_entries_for_params(&GlossaryListParams {
            scope: None,
            project_id: None,
            workspace_id: workspace_id.map(ToOwned::to_owned),
            session_id: None,
            include_global: Some(include_global),
        })
        .await
    }

    /// 指定 ID の辞書エントリを単一取得する。
    pub async fn get_glossary_entry_by_id(
        &self,
        entry_id: &str,
    ) -> Result<Option<GlossaryEntryRecord>, StorageError> {
        let row: Option<GlossaryEntryRow> = sqlx::query_as(
            "SELECT entry_id, project_id, workspace_id, session_id, scope_key, \
                    term, term_key, aliases_json, expansion, summary, context_note, category, \
                    extra_senses_json, source, agent_driver_id, agent_model, created_at_ms, updated_at_ms \
             FROM glossary_entries \
             WHERE entry_id = ?1",
        )
        .bind(entry_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(TryInto::try_into).transpose()
    }

    /// 指定 4 スコープターゲットと正規化キーで単一エントリを取得する。
    pub async fn get_glossary_entry_in_scope(
        &self,
        target: &GlossaryScopeTarget,
        term_key: &str,
    ) -> Result<Option<GlossaryEntryRecord>, StorageError> {
        let resolved = resolve_glossary_scope_target(target)?;
        let normalized_key = normalize_term_key(term_key);
        if normalized_key.is_empty() {
            return Ok(None);
        }

        let row: Option<GlossaryEntryRow> = sqlx::query_as(
            "SELECT entry_id, project_id, workspace_id, session_id, scope_key, \
                    term, term_key, aliases_json, expansion, summary, context_note, category, \
                    extra_senses_json, source, agent_driver_id, agent_model, created_at_ms, updated_at_ms \
             FROM glossary_entries \
             WHERE scope_key = ?1 AND term_key = ?2",
        )
        .bind(&resolved.scope_key)
        .bind(&normalized_key)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 互換ヘルパー: 指定スコープ（`workspace_id = None` は Global）と正規化キーで単一エントリを取得する。
    pub async fn get_glossary_entry_by_key(
        &self,
        workspace_id: Option<&str>,
        term_key: &str,
    ) -> Result<Option<GlossaryEntryRecord>, StorageError> {
        let target = match workspace_id {
            Some(ws_id) => GlossaryScopeTarget {
                scope: GlossaryScope::Workspace,
                project_id: None,
                workspace_id: Some(ws_id.to_owned()),
                session_id: None,
            },
            None => GlossaryScopeTarget {
                scope: GlossaryScope::Global,
                project_id: None,
                workspace_id: None,
                session_id: None,
            },
        };
        self.get_glossary_entry_in_scope(&target, term_key).await
    }

    /// 4 スコープ優先順位（`session > workspace > project > global`）で最狭一致エントリを 1 クエリで解決する。
    pub async fn resolve_glossary_entry_by_priority(
        &self,
        session_id: Option<&str>,
        workspace_id: Option<&str>,
        project_id: Option<&str>,
        term_key: &str,
    ) -> Result<Option<GlossaryEntryRecord>, StorageError> {
        let normalized_key = normalize_term_key(term_key);
        if normalized_key.is_empty() {
            return Ok(None);
        }

        let mut ordered_scope_keys: Vec<String> = Vec::with_capacity(4);
        if let Some(sid) = non_empty_trimmed(session_id) {
            ordered_scope_keys.push(format!("sess:{sid}"));
        }
        if let Some(wid) = non_empty_trimmed(workspace_id) {
            ordered_scope_keys.push(format!("ws:{wid}"));
        }
        if let Some(pid) = non_empty_trimmed(project_id) {
            ordered_scope_keys.push(format!("proj:{pid}"));
        }
        ordered_scope_keys.push("global".to_owned());

        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(SELECT_GLOSSARY_COLUMNS);
        qb.push(" WHERE term_key = ");
        qb.push_bind(&normalized_key);
        qb.push(" AND scope_key IN (");
        {
            let mut separated = qb.separated(", ");
            for key in &ordered_scope_keys {
                separated.push_bind(key);
            }
        }
        qb.push(")");

        let rows: Vec<GlossaryEntryRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        if rows.is_empty() {
            return Ok(None);
        }

        let mut best: Option<(usize, GlossaryEntryRow)> = None;
        for row in rows {
            if let Some(rank) = ordered_scope_keys.iter().position(|k| k == &row.scope_key)
                && best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank)
            {
                best = Some((rank, row));
            }
        }

        best.map(|(_, row)| row.try_into()).transpose()
    }

    /// `(scope_key, term_key)` で辞書エントリを原子的に Upsert する（全 4 スコープ対応）。
    pub async fn upsert_glossary_entry(
        &self,
        params: &GlossaryUpsertParams,
        agent_driver_id: Option<&str>,
        agent_model: Option<&str>,
        now_ms: u64,
    ) -> Result<GlossaryEntryRecord, StorageError> {
        let resolved = resolve_glossary_scope_target(&GlossaryScopeTarget {
            scope: params.scope,
            project_id: params.project_id.clone(),
            workspace_id: params.workspace_id.clone(),
            session_id: params.session_id.clone(),
        })?;

        let term = params.term.trim();
        let term_key = normalize_term_key(term);
        if term_key.is_empty() {
            return Err(StorageError::InvalidData(
                "glossary term must not be empty".to_owned(),
            ));
        }
        let summary = params.summary.trim();
        if summary.is_empty() {
            return Err(StorageError::InvalidData(
                "glossary summary must not be empty".to_owned(),
            ));
        }

        let entry_id = new_id("gls");
        let aliases_json = serde_json::to_string(&params.aliases)?;
        let extra_senses_json = serde_json::to_string(&params.extra_senses)?;
        let category = category_to_str(params.category);
        let source = source_to_str(params.source.unwrap_or(GlossaryEntrySource::Manual));
        let now_i64 = u64_to_i64(now_ms, "glossary.now_ms")?;

        let row: GlossaryEntryRow = sqlx::query_as(
            "INSERT INTO glossary_entries \
             (entry_id, project_id, workspace_id, session_id, scope_key, term, term_key, \
              aliases_json, expansion, summary, context_note, category, extra_senses_json, \
              source, agent_driver_id, agent_model, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?17) \
             ON CONFLICT(scope_key, term_key) DO UPDATE SET \
                 term = excluded.term, \
                 aliases_json = excluded.aliases_json, \
                 expansion = excluded.expansion, \
                 summary = excluded.summary, \
                 context_note = excluded.context_note, \
                 category = excluded.category, \
                 extra_senses_json = excluded.extra_senses_json, \
                 source = excluded.source, \
                 agent_driver_id = excluded.agent_driver_id, \
                 agent_model = excluded.agent_model, \
                 updated_at_ms = excluded.updated_at_ms \
             RETURNING entry_id, project_id, workspace_id, session_id, scope_key, term, term_key, \
                       aliases_json, expansion, summary, context_note, category, extra_senses_json, \
                       source, agent_driver_id, agent_model, created_at_ms, updated_at_ms",
        )
        .bind(entry_id)
        .bind(resolved.project_id.as_deref())
        .bind(resolved.workspace_id.as_deref())
        .bind(resolved.session_id.as_deref())
        .bind(&resolved.scope_key)
        .bind(term)
        .bind(term_key)
        .bind(aliases_json)
        .bind(params.expansion.as_deref())
        .bind(summary)
        .bind(params.context_note.as_deref())
        .bind(category)
        .bind(extra_senses_json)
        .bind(source)
        .bind(agent_driver_id)
        .bind(agent_model)
        .bind(now_i64)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    /// 指定元スコープ（全件または選択 `entry_ids`）から宛先スコープへ単一トランザクションでインポートする。
    pub async fn import_glossary_scope(
        &self,
        params: &GlossaryImportScopeParams,
        now_ms: u64,
    ) -> Result<GlossaryImportScopeResult, StorageError> {
        let source = resolve_glossary_scope_target(&params.source)?;
        let target = resolve_glossary_scope_target(&params.target)?;
        if source.scope_key == target.scope_key {
            return Err(StorageError::InvalidData(
                "source and target glossary scope must differ".to_owned(),
            ));
        }

        let now_i64 = u64_to_i64(now_ms, "glossary.import_now_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        // 元・宛先スコープの実体存在を検証（Global は常時存在）
        ensure_resolved_scope_exists(&mut *tx, &source).await?;
        ensure_resolved_scope_exists(&mut *tx, &target).await?;

        let source_rows: Vec<GlossaryEntryRow> = match params.entry_ids.as_deref() {
            Some(ids) => {
                let mut seen: HashSet<&str> = HashSet::new();
                let mut unique_ids: Vec<&str> = Vec::new();
                for raw_id in ids {
                    let trimmed = raw_id.trim();
                    if !trimmed.is_empty() && seen.insert(trimmed) {
                        unique_ids.push(trimmed);
                    }
                }
                if unique_ids.is_empty() {
                    tx.commit().await?;
                    return Ok(GlossaryImportScopeResult {
                        imported_count: 0,
                        overwritten_count: 0,
                        skipped_count: 0,
                    });
                }

                let mut rows: Vec<GlossaryEntryRow> = Vec::new();
                for chunk in unique_ids.chunks(IMPORT_ENTRY_ID_CHUNK_SIZE) {
                    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(SELECT_GLOSSARY_COLUMNS);
                    qb.push(" WHERE scope_key = ");
                    qb.push_bind(&source.scope_key);
                    qb.push(" AND entry_id IN (");
                    {
                        let mut separated = qb.separated(", ");
                        for id in chunk {
                            separated.push_bind(*id);
                        }
                    }
                    qb.push(")");
                    let mut chunk_rows: Vec<GlossaryEntryRow> =
                        qb.build_query_as().fetch_all(&mut *tx).await?;
                    rows.append(&mut chunk_rows);
                }
                rows.sort_by(|a, b| {
                    a.created_at_ms
                        .cmp(&b.created_at_ms)
                        .then_with(|| a.entry_id.cmp(&b.entry_id))
                });
                rows
            }
            None => {
                sqlx::query_as(
                    "SELECT entry_id, project_id, workspace_id, session_id, scope_key, \
                            term, term_key, aliases_json, expansion, summary, context_note, category, \
                            extra_senses_json, source, agent_driver_id, agent_model, created_at_ms, updated_at_ms \
                     FROM glossary_entries \
                     WHERE scope_key = ?1 \
                     ORDER BY created_at_ms ASC, entry_id ASC",
                )
                .bind(&source.scope_key)
                .fetch_all(&mut *tx)
                .await?
            }
        };

        let mut imported_count: u32 = 0;
        let mut overwritten_count: u32 = 0;
        let mut skipped_count: u32 = 0;

        for row in source_rows {
            let existing: Option<String> = sqlx::query_scalar(
                "SELECT entry_id FROM glossary_entries WHERE scope_key = ?1 AND term_key = ?2",
            )
            .bind(&target.scope_key)
            .bind(&row.term_key)
            .fetch_optional(&mut *tx)
            .await?;

            match existing {
                None => {
                    let new_entry_id = new_id("gls");
                    sqlx::query(
                        "INSERT INTO glossary_entries \
                         (entry_id, project_id, workspace_id, session_id, scope_key, term, term_key, \
                          aliases_json, expansion, summary, context_note, category, extra_senses_json, \
                          source, agent_driver_id, agent_model, created_at_ms, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'imported', ?14, ?15, ?16, ?16)",
                    )
                    .bind(new_entry_id)
                    .bind(target.project_id.as_deref())
                    .bind(target.workspace_id.as_deref())
                    .bind(target.session_id.as_deref())
                    .bind(&target.scope_key)
                    .bind(&row.term)
                    .bind(&row.term_key)
                    .bind(&row.aliases_json)
                    .bind(row.expansion.as_deref())
                    .bind(&row.summary)
                    .bind(row.context_note.as_deref())
                    .bind(&row.category)
                    .bind(&row.extra_senses_json)
                    .bind(row.agent_driver_id.as_deref())
                    .bind(row.agent_model.as_deref())
                    .bind(now_i64)
                    .execute(&mut *tx)
                    .await?;
                    imported_count = imported_count.saturating_add(1);
                }
                Some(_) => match params.conflict_policy {
                    GlossaryConflictPolicy::Skip => {
                        skipped_count = skipped_count.saturating_add(1);
                    }
                    GlossaryConflictPolicy::Overwrite => {
                        sqlx::query(
                            "UPDATE glossary_entries SET \
                                 term = ?1, \
                                 aliases_json = ?2, \
                                 expansion = ?3, \
                                 summary = ?4, \
                                 context_note = ?5, \
                                 category = ?6, \
                                 extra_senses_json = ?7, \
                                 source = 'imported', \
                                 agent_driver_id = ?8, \
                                 agent_model = ?9, \
                                 updated_at_ms = ?10 \
                             WHERE scope_key = ?11 AND term_key = ?12",
                        )
                        .bind(&row.term)
                        .bind(&row.aliases_json)
                        .bind(row.expansion.as_deref())
                        .bind(&row.summary)
                        .bind(row.context_note.as_deref())
                        .bind(&row.category)
                        .bind(&row.extra_senses_json)
                        .bind(row.agent_driver_id.as_deref())
                        .bind(row.agent_model.as_deref())
                        .bind(now_i64)
                        .bind(&target.scope_key)
                        .bind(&row.term_key)
                        .execute(&mut *tx)
                        .await?;
                        overwritten_count = overwritten_count.saturating_add(1);
                    }
                },
            }
        }

        tx.commit().await?;

        Ok(GlossaryImportScopeResult {
            imported_count,
            overwritten_count,
            skipped_count,
        })
    }

    /// 指定 ID の辞書エントリを削除する。
    pub async fn delete_glossary_entry(&self, entry_id: &str) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM glossary_entries WHERE entry_id = ?1")
            .bind(entry_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 略語アシスト設定を取得する（未登録時は設計既定値を返す）。
    pub async fn get_glossary_settings(&self) -> Result<GlossarySettings, StorageError> {
        let row: Option<GlossarySettingsRow> = sqlx::query_as(
            "SELECT annotations_enabled, highlight_unknown_acronyms, auto_extract_conversation, \
                    agent_enabled, driver_id, model_override, harness_name, auto_cache, \
                    max_context_chars, timeout_secs, updated_at_ms \
             FROM glossary_settings \
             WHERE singleton_id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(existing) => existing.try_into(),
            None => Ok(GlossarySettings {
                annotations_enabled: true,
                highlight_unknown_acronyms: true,
                auto_extract_conversation: true,
                agent_enabled: false,
                driver_id: None,
                model_override: None,
                harness_name: None,
                auto_cache: true,
                max_context_chars: DEFAULT_MAX_CONTEXT_CHARS,
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                updated_at_ms: 0,
            }),
        }
    }

    /// 略語アシスト設定を原子的に保存・更新する。
    pub async fn update_glossary_settings(
        &self,
        params: &GlossarySettingsUpdateParams,
        now_ms: u64,
    ) -> Result<GlossarySettings, StorageError> {
        if !(MIN_MAX_CONTEXT_CHARS..=MAX_MAX_CONTEXT_CHARS).contains(&params.max_context_chars) {
            return Err(StorageError::InvalidData(format!(
                "max_context_chars must be in {MIN_MAX_CONTEXT_CHARS}..={MAX_MAX_CONTEXT_CHARS}, got {}",
                params.max_context_chars
            )));
        }
        if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&params.timeout_secs) {
            return Err(StorageError::InvalidData(format!(
                "timeout_secs must be in {MIN_TIMEOUT_SECS}..={MAX_TIMEOUT_SECS}, got {}",
                params.timeout_secs
            )));
        }

        let now_i64 = u64_to_i64(now_ms, "glossary_settings.updated_at_ms")?;

        let row: GlossarySettingsRow = sqlx::query_as(
            "INSERT INTO glossary_settings \
             (singleton_id, annotations_enabled, highlight_unknown_acronyms, \
              auto_extract_conversation, agent_enabled, driver_id, model_override, \
              harness_name, auto_cache, max_context_chars, timeout_secs, updated_at_ms) \
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
             ON CONFLICT(singleton_id) DO UPDATE SET \
                 annotations_enabled = excluded.annotations_enabled, \
                 highlight_unknown_acronyms = excluded.highlight_unknown_acronyms, \
                 auto_extract_conversation = excluded.auto_extract_conversation, \
                 agent_enabled = excluded.agent_enabled, \
                 driver_id = excluded.driver_id, \
                 model_override = excluded.model_override, \
                 harness_name = excluded.harness_name, \
                 auto_cache = excluded.auto_cache, \
                 max_context_chars = excluded.max_context_chars, \
                 timeout_secs = excluded.timeout_secs, \
                 updated_at_ms = excluded.updated_at_ms \
             RETURNING annotations_enabled, highlight_unknown_acronyms, auto_extract_conversation, \
                       agent_enabled, driver_id, model_override, harness_name, auto_cache, \
                       max_context_chars, timeout_secs, updated_at_ms",
        )
        .bind(i64::from(params.annotations_enabled))
        .bind(i64::from(params.highlight_unknown_acronyms))
        .bind(i64::from(params.auto_extract_conversation))
        .bind(i64::from(params.agent_enabled))
        .bind(params.driver_id.as_deref())
        .bind(params.model_override.as_deref())
        .bind(params.harness_name.as_deref())
        .bind(i64::from(params.auto_cache))
        .bind(i64::from(params.max_context_chars))
        .bind(i64::from(params.timeout_secs))
        .bind(now_i64)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }
}

//! `v1.2` 略語・専門用語ハイブリッドアシスト永続化層。

use nexum_contracts::{
    GlossaryCategoryKind, GlossaryEntryRecord, GlossaryEntrySource, GlossaryExtraSense,
    GlossaryScope, GlossarySettings, GlossarySettingsUpdateParams, GlossaryUpsertParams,
};
use nexum_core::id::new_id;
use sqlx::FromRow;

use crate::{SqliteStorage, StorageError, i64_to_u64, u64_to_i64};

const MIN_MAX_CONTEXT_CHARS: u32 = 80;
const MAX_MAX_CONTEXT_CHARS: u32 = 400;
const DEFAULT_MAX_CONTEXT_CHARS: u32 = 300;
const MIN_TIMEOUT_SECS: u32 = 5;
const MAX_TIMEOUT_SECS: u32 = 60;
const DEFAULT_TIMEOUT_SECS: u32 = 25;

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

fn scope_key_for(workspace_id: Option<&str>) -> String {
    match workspace_id {
        Some(ws_id) => format!("ws:{ws_id}"),
        None => "global".to_owned(),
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
    workspace_id: Option<String>,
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
        let scope = if row.workspace_id.is_some() {
            GlossaryScope::Workspace
        } else {
            GlossaryScope::Global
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
            project_id: None,
            workspace_id: row.workspace_id,
            session_id: None,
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

impl SqliteStorage {
    /// 辞書エントリ一覧を取得する。
    ///
    /// - `workspace_id = Some(ws)` かつ `include_global = true`: Global と当該 Workspace の双方を返す。
    /// - `workspace_id = Some(ws)` かつ `include_global = false`: 当該 Workspace のみ返す。
    /// - `workspace_id = None` かつ `include_global = true`: Global のみ返す。
    /// - `workspace_id = None` かつ `include_global = false`: 空配列を返す。
    pub async fn list_glossary_entries(
        &self,
        workspace_id: Option<&str>,
        include_global: bool,
    ) -> Result<Vec<GlossaryEntryRecord>, StorageError> {
        let rows: Vec<GlossaryEntryRow> = match (workspace_id, include_global) {
            (Some(ws_id), true) => {
                let ws_scope_key = scope_key_for(Some(ws_id));
                sqlx::query_as(
                    "SELECT entry_id, workspace_id, term, term_key, aliases_json, expansion, \
                            summary, context_note, category, extra_senses_json, source, \
                            agent_driver_id, agent_model, created_at_ms, updated_at_ms \
                     FROM glossary_entries \
                     WHERE scope_key IN ('global', ?1) \
                     ORDER BY updated_at_ms DESC, entry_id ASC",
                )
                .bind(ws_scope_key)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(ws_id), false) => {
                let ws_scope_key = scope_key_for(Some(ws_id));
                sqlx::query_as(
                    "SELECT entry_id, workspace_id, term, term_key, aliases_json, expansion, \
                            summary, context_note, category, extra_senses_json, source, \
                            agent_driver_id, agent_model, created_at_ms, updated_at_ms \
                     FROM glossary_entries \
                     WHERE scope_key = ?1 \
                     ORDER BY updated_at_ms DESC, entry_id ASC",
                )
                .bind(ws_scope_key)
                .fetch_all(&self.pool)
                .await?
            }
            (None, true) => {
                sqlx::query_as(
                    "SELECT entry_id, workspace_id, term, term_key, aliases_json, expansion, \
                            summary, context_note, category, extra_senses_json, source, \
                            agent_driver_id, agent_model, created_at_ms, updated_at_ms \
                     FROM glossary_entries \
                     WHERE scope_key = 'global' \
                     ORDER BY updated_at_ms DESC, entry_id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
            (None, false) => Vec::new(),
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 指定スコープ（`workspace_id = None` は Global）と正規化キーで単一エントリを取得する。
    pub async fn get_glossary_entry_by_key(
        &self,
        workspace_id: Option<&str>,
        term_key: &str,
    ) -> Result<Option<GlossaryEntryRecord>, StorageError> {
        let normalized_key = normalize_term_key(term_key);
        if normalized_key.is_empty() {
            return Ok(None);
        }
        let scope_key = scope_key_for(workspace_id);

        let row: Option<GlossaryEntryRow> = sqlx::query_as(
            "SELECT entry_id, workspace_id, term, term_key, aliases_json, expansion, \
                    summary, context_note, category, extra_senses_json, source, \
                    agent_driver_id, agent_model, created_at_ms, updated_at_ms \
             FROM glossary_entries \
             WHERE scope_key = ?1 AND term_key = ?2",
        )
        .bind(scope_key)
        .bind(normalized_key)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// `(scope_key, term_key)` で辞書エントリを原子的に Upsert する。
    pub async fn upsert_glossary_entry(
        &self,
        params: &GlossaryUpsertParams,
        agent_driver_id: Option<&str>,
        agent_model: Option<&str>,
        now_ms: u64,
    ) -> Result<GlossaryEntryRecord, StorageError> {
        let workspace_id: Option<&str> = match params.scope {
            GlossaryScope::Global => {
                if params.workspace_id.is_some() {
                    return Err(StorageError::InvalidData(
                        "global glossary entry must not specify workspace_id".to_owned(),
                    ));
                }
                None
            }
            GlossaryScope::Workspace => {
                let ws_id = params
                    .workspace_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        StorageError::InvalidData(
                            "workspace glossary entry requires non-empty workspace_id".to_owned(),
                        )
                    })?;
                Some(ws_id)
            }
            GlossaryScope::Project | GlossaryScope::Session => {
                return Err(StorageError::InvalidData(
                    "project/session glossary scope is not yet implemented".to_owned(),
                ));
            }
        };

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

        let scope_key = scope_key_for(workspace_id);
        let entry_id = new_id("gls");
        let aliases_json = serde_json::to_string(&params.aliases)?;
        let extra_senses_json = serde_json::to_string(&params.extra_senses)?;
        let category = category_to_str(params.category);
        let source = source_to_str(params.source.unwrap_or(GlossaryEntrySource::Manual));
        let now_i64 = u64_to_i64(now_ms, "glossary.now_ms")?;

        let row: GlossaryEntryRow = sqlx::query_as(
            "INSERT INTO glossary_entries \
             (entry_id, workspace_id, scope_key, term, term_key, aliases_json, expansion, \
              summary, context_note, category, extra_senses_json, source, \
              agent_driver_id, agent_model, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15) \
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
             RETURNING entry_id, workspace_id, term, term_key, aliases_json, expansion, \
                       summary, context_note, category, extra_senses_json, source, \
                       agent_driver_id, agent_model, created_at_ms, updated_at_ms",
        )
        .bind(entry_id)
        .bind(workspace_id)
        .bind(scope_key)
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

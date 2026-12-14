//! `v1.2` 共有契約: 略語・専門用語ハイブリッドアシスト & 専用解説エージェント。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// 略語アシスト関連の JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const GLOSSARY_LIST: &str = "glossary.list";
    pub const GLOSSARY_UPSERT: &str = "glossary.upsert";
    pub const GLOSSARY_DELETE: &str = "glossary.delete";
    pub const GLOSSARY_SETTINGS_GET: &str = "glossary.settings.get";
    pub const GLOSSARY_SETTINGS_UPDATE: &str = "glossary.settings.update";
    pub const GLOSSARY_EXPLAIN: &str = "glossary.explain";
    pub const GLOSSARY_IMPORT_SCOPE: &str = "glossary.import_scope";
}

/// 辞書スコープ種別（4 階層: Global / Project / Workspace / Session）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GlossaryScope {
    Global,
    Project,
    Workspace,
    Session,
}

/// 辞書エントリの登録由来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GlossaryEntrySource {
    Manual,
    AgentCache,
    Imported,
}

/// 用語カテゴリ識別子。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GlossaryCategoryKind {
    Testing,
    CicdGit,
    WebNetwork,
    Security,
    DbStorage,
    OsRuntime,
    Architecture,
    AiAgent,
    CloudInfra,
    #[default]
    Custom,
}

/// 同一略語に対する追加の意味候補。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryExtraSense {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub expansion: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub category: GlossaryCategoryKind,
}

/// 永続化された辞書エントリレコード（Global / Project / Workspace / Session 共通）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryEntryRecord {
    pub entry_id: String,
    pub scope: GlossaryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub term: String,
    pub term_key: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub expansion: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context_note: Option<String>,
    pub category: GlossaryCategoryKind,
    #[serde(default)]
    pub extra_senses: Vec<GlossaryExtraSense>,
    pub source: GlossaryEntrySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_driver_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_model: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `glossary.list` RPC パラメータ型。
/// 指定されたスコープ ID（`project_id` / `workspace_id` / `session_id`）および Global 辞書を返す。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub scope: Option<GlossaryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub include_global: Option<bool>,
}

/// `glossary.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryListResult {
    pub entries: Vec<GlossaryEntryRecord>,
}

/// `glossary.upsert` RPC パラメータ型（同一 `(scope, term_key)` は原子的上書き更新）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryUpsertParams {
    pub scope: GlossaryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub term: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub expansion: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context_note: Option<String>,
    #[serde(default)]
    pub category: GlossaryCategoryKind,
    #[serde(default)]
    pub extra_senses: Vec<GlossaryExtraSense>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source: Option<GlossaryEntrySource>,
}

/// `glossary.upsert` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryUpsertResult {
    pub entry: GlossaryEntryRecord,
}

/// `glossary.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryDeleteParams {
    pub entry_id: String,
}

/// `glossary.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryDeleteResult {
    pub deleted: bool,
}

/// 略語アシスト表示設定 & 専用解説エージェント設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossarySettings {
    pub annotations_enabled: bool,
    pub highlight_unknown_acronyms: bool,
    pub auto_extract_conversation: bool,
    pub agent_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub driver_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    pub auto_cache: bool,
    pub max_context_chars: u32,
    pub timeout_secs: u32,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `glossary.settings.update` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossarySettingsUpdateParams {
    pub annotations_enabled: bool,
    pub highlight_unknown_acronyms: bool,
    pub auto_extract_conversation: bool,
    pub agent_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub driver_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    pub auto_cache: bool,
    pub max_context_chars: u32,
    pub timeout_secs: u32,
}

/// 解説出力の希望言語。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GlossaryLanguage {
    #[default]
    Ja,
    En,
}

/// `glossary.explain` RPC パラメータ型（ユーザーの明示クリック時のみ送信）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryExplainParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_scope: Option<GlossaryScope>,
    pub term: String,
    /// 出現箇所前後の抜粋文脈（サーバー側でも `max_context_chars` 上限 400 文字 & 2 段階秘密マスクを強制適用）。
    pub context_excerpt: String,
    #[serde(default)]
    pub language: GlossaryLanguage,
    /// `true` の場合は既存キャッシュを無視して再調査する（既定 `false`）。
    #[serde(default)]
    pub force_refresh: bool,
}

/// `glossary.explain` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryExplainResult {
    pub term: String,
    pub term_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub expansion: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context_note: Option<String>,
    pub category: GlossaryCategoryKind,
    pub driver_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_used: Option<String>,
    /// 既存の辞書またはキャッシュから 0 トークン返却された場合は `true`。
    pub cached: bool,
    /// `auto_cache = true` により保存された（または既存の）辞書レコード。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub saved_entry: Option<GlossaryEntryRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub output_tokens: Option<u64>,
    #[ts(type = "number")]
    pub duration_ms: u64,
}

/// 辞書スコープ指定ターゲット（インポート元・宛先・更新イベント共通）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryScopeTarget {
    pub scope: GlossaryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
}

/// `glossary.import_scope` 実行時の同一用語キー重複ポリシー。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GlossaryConflictPolicy {
    #[default]
    Skip,
    Overwrite,
}

/// `glossary.import_scope` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryImportScopeParams {
    pub source: GlossaryScopeTarget,
    pub target: GlossaryScopeTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub entry_ids: Option<Vec<String>>,
    #[serde(default)]
    pub conflict_policy: GlossaryConflictPolicy,
}

/// `glossary.import_scope` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GlossaryImportScopeResult {
    pub imported_count: u32,
    pub overwritten_count: u32,
    pub skipped_count: u32,
}

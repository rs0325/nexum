//! 外部エージェント会話ログの読み取り専用セッションインポーター契約。

use std::fmt;
use std::path::{Path, PathBuf};

use nexum_contracts::{ErrorCode, ImportSourceKind, NormalizedAgentEvent};
use serde::{Deserialize, Serialize};

/// 発見されたインポート対象ログファイル記述子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredSourceFile {
    pub source_kind: ImportSourceKind,
    pub path: PathBuf,
    pub source_display_hint: String,
    pub source_session_key: String,
    pub title: Option<String>,
    pub cwd_hint: Option<String>,
    pub file_size_bytes: u64,
    pub modified_at_ms: Option<u64>,
}

/// インポートされた会話ターンの発話ロール。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportedRole {
    User,
    Assistant,
    System,
    Tool,
}

impl ImportedRole {
    /// DB・表示用の安定ロール文字列を返す。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Tool => "tool",
        }
    }
}

/// インポートされた会話の単一ターン正規化表現。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedTurn {
    pub turn_id: String,
    pub role: ImportedRole,
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_name: Option<String>,
    pub tool_input_preview: Option<String>,
    pub tool_output_preview: Option<String>,
    pub timestamp_ms: Option<u64>,
}

/// 外部ログファイルから抽出・正規化された会話全体表現。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportedConversation {
    pub source_kind: ImportSourceKind,
    pub source_session_key: String,
    pub source_file_sha256: String,
    pub source_display_hint: String,
    pub title: String,
    pub cwd_hint: Option<String>,
    pub upstream_session_id: Option<String>,
    pub native_resume_supported: bool,
    pub native_resume_driver_id: Option<String>,
    pub turns: Vec<ImportedTurn>,
    pub normalized_events: Vec<NormalizedAgentEvent>,
    pub skipped_lines: u32,
}

/// セッションインポート処理エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    InvalidSourcePath(String),
    FileTooLarge {
        path: String,
        size_bytes: u64,
        limit_bytes: u64,
    },
    UnsupportedFormat(String),
    ParseFailed(String),
    Io(String),
}

impl ImportError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidSourcePath(_) => ErrorCode::PathDenied,
            Self::FileTooLarge { .. } | Self::UnsupportedFormat(_) | Self::ParseFailed(_) => {
                ErrorCode::ImportParseFailed
            }
            Self::Io(_) => ErrorCode::InternalError,
        }
    }
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSourcePath(msg) => write!(f, "invalid import source path: {msg}"),
            Self::FileTooLarge {
                path,
                size_bytes,
                limit_bytes,
            } => write!(
                f,
                "import source file exceeds limit ({size_bytes} > {limit_bytes} bytes): {path}"
            ),
            Self::UnsupportedFormat(msg) => write!(f, "unsupported import format: {msg}"),
            Self::ParseFailed(msg) => write!(f, "failed to parse import source: {msg}"),
            Self::Io(msg) => write!(f, "import IO error: {msg}"),
        }
    }
}

impl std::error::Error for ImportError {}

/// `import.discover` 実行時にインポーターへ渡す探索コンテキスト。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoverContext {
    /// `custom_path` が指定された場合の明示探索ルート（空なら各アダプターの 3OS 既定パスを走査）。
    pub explicit_roots: Vec<PathBuf>,
    /// 登録済みワークスペースのルートパス一覧（Aider 等、プロジェクト直下履歴を探索するアダプターが利用）。
    pub registered_workspace_roots: Vec<PathBuf>,
    /// 1 アダプターあたりの最大返却候補数（既定 `100`）。
    pub per_source_limit: usize,
}

/// 高速探索で得られる拡張候補メタデータ（`DiscoveredSourceFile` を内包）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredSessionCandidate {
    pub file: DiscoveredSourceFile,
    pub worktree_path_hint: Option<String>,
    pub source_provider_hint: Option<String>,
    pub native_resume_driver_id: Option<String>,
    pub native_resume_available: bool,
    pub estimated_turn_count: Option<u32>,
}

/// 単一セッションのフルパース結果（`ImportedConversation` を内包）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportedSessionBundle {
    pub conversation: ImportedConversation,
    pub worktree_path_hint: Option<String>,
    pub source_provider_hint: Option<String>,
    pub model_hint: Option<String>,
    #[serde(default)]
    pub reasoning_effort_hint: Option<String>,
}

/// 推論レベル（Effort）の最大許容文字数。
const MAX_REASONING_EFFORT_HINT_CHARS: usize = 32;

/// モデルヒントの最大許容バイト長。
const MAX_MODEL_HINT_BYTES: usize = 128;

/// 外部ツール由来の推論レベル（Effort）文字列を Nexum 標準値（`low` / `medium` / `high` / `extra`）へ正規化する。
///
/// 制御文字・長さ超過・既定指定（`default` / `auto` / `none`）・未知値は安全に `None` として扱う。
pub fn normalize_reasoning_effort_hint(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_REASONING_EFFORT_HINT_CHARS {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "low" | "minimal" | "min" => Some("low".to_owned()),
        "medium" | "med" | "normal" | "balanced" => Some("medium".to_owned()),
        "high" => Some("high".to_owned()),
        "extra" | "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" | "ultrathink" => {
            Some("extra".to_owned())
        }
        "default" | "auto" | "none" | "" => None,
        _ => None,
    }
}

/// 外部ツール由来のモデル ID ヒントをサニタイズする（CLI オプション注入・制御文字・シェルメタ文字・長さ超過を拒否）。
pub fn sanitize_model_hint(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_MODEL_HINT_BYTES
        || trimmed.starts_with('-')
        || !trimmed.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '.' | '_' | ':' | '/' | '@' | '+' | '-' | '[' | ']' | '(' | ')'
                )
        })
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// 読み取り専用セッションインポーター契約。
///
/// 対象アプリ本体ファイルへの直接 SQLite 接続・書き込みを禁止し、
/// SQLite ソースは必ず `TempDir` 上の読み取り専用スナップショット経由でのみ読み取ること。
pub trait SessionImporter: Send + Sync {
    /// 担当するソース種別を返す。
    fn source_kind(&self) -> ImportSourceKind;

    /// UI 表示用のソース名称を返す。
    fn display_name(&self) -> &'static str;

    /// Layer 2 ネイティブ `--resume` に対応する既定ドライバー ID（非対応時は `None`）。
    fn default_native_driver_id(&self) -> Option<&'static str>;

    /// 指定ルート群配下を読み取り専用走査し、インポート候補ファイル一覧を返す。
    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile>;

    /// 単一ログファイルを読み取り専用でパースし、正規化済み会話を返す。
    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError>;

    /// 拡張メタデータ付きの候補探索（既定実装は `discover` へ委譲し `extra_importers()` 互換を維持）。
    fn discover_candidates(&self, ctx: &DiscoverContext) -> Vec<DiscoveredSessionCandidate> {
        let default_drv = self.default_native_driver_id().map(str::to_owned);
        let native_avail = default_drv.is_some();
        self.discover(&ctx.explicit_roots)
            .into_iter()
            .take(ctx.per_source_limit.max(1))
            .map(|file| DiscoveredSessionCandidate {
                file,
                worktree_path_hint: None,
                source_provider_hint: None,
                native_resume_driver_id: default_drv.clone(),
                native_resume_available: native_avail,
                estimated_turn_count: None,
            })
            .collect()
    }

    /// マルチセッション対応パース（既定実装は `parse_file` へ委譲し、キー指定時は一致検証を行う）。
    fn parse_session(
        &self,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let conversation = self.parse_file(path)?;
        if let Some(expected_key) = source_session_key.map(str::trim).filter(|s| !s.is_empty())
            && conversation.source_session_key != expected_key
        {
            return Err(ImportError::ParseFailed(format!(
                "requested source_session_key '{expected_key}' did not match '{}'",
                conversation.source_session_key
            )));
        }
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: None,
            model_hint: None,
            reasoning_effort_hint: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_reasoning_effort_hint, sanitize_model_hint};

    #[test]
    fn normalize_reasoning_effort_maps_aliases_and_rejects_invalid() {
        assert_eq!(
            normalize_reasoning_effort_hint("low").as_deref(),
            Some("low")
        );
        assert_eq!(
            normalize_reasoning_effort_hint(" MINIMAL ").as_deref(),
            Some("low")
        );
        assert_eq!(
            normalize_reasoning_effort_hint("min").as_deref(),
            Some("low")
        );

        assert_eq!(
            normalize_reasoning_effort_hint("medium").as_deref(),
            Some("medium")
        );
        assert_eq!(
            normalize_reasoning_effort_hint("med").as_deref(),
            Some("medium")
        );
        assert_eq!(
            normalize_reasoning_effort_hint("normal").as_deref(),
            Some("medium")
        );
        assert_eq!(
            normalize_reasoning_effort_hint("Balanced").as_deref(),
            Some("medium")
        );

        assert_eq!(
            normalize_reasoning_effort_hint("HIGH").as_deref(),
            Some("high")
        );

        for extra in [
            "extra",
            "xhigh",
            "XHIGH",
            "extra_high",
            "extra-high",
            "max",
            "ultra",
            "ultrathink",
        ] {
            assert_eq!(
                normalize_reasoning_effort_hint(extra).as_deref(),
                Some("extra"),
                "expected 'extra' for {extra}"
            );
        }

        for none_case in [
            "",
            "   ",
            "default",
            "auto",
            "none",
            "unknown-level",
            "high\n",
            "high\u{0000}",
        ] {
            assert_eq!(
                normalize_reasoning_effort_hint(none_case),
                None,
                "expected None for {none_case:?}"
            );
        }

        let too_long = "a".repeat(33);
        assert_eq!(normalize_reasoning_effort_hint(&too_long), None);
    }

    #[test]
    fn sanitize_model_hint_accepts_valid_and_rejects_unsafe() {
        assert_eq!(sanitize_model_hint(" gpt-5.4 ").as_deref(), Some("gpt-5.4"));
        assert_eq!(
            sanitize_model_hint("claude-opus-4-6[1m]").as_deref(),
            Some("claude-opus-4-6[1m]")
        );
        assert_eq!(
            sanitize_model_hint("openai::gpt-5.3-codex").as_deref(),
            Some("openai::gpt-5.3-codex")
        );
        assert_eq!(
            sanitize_model_hint("openrouter/anthropic/claude-sonnet-4.5").as_deref(),
            Some("openrouter/anthropic/claude-sonnet-4.5")
        );

        assert_eq!(sanitize_model_hint(""), None);
        assert_eq!(sanitize_model_hint("   "), None);
        assert_eq!(sanitize_model_hint("-model"), None);
        assert_eq!(sanitize_model_hint("--model=evil"), None);
        assert_eq!(sanitize_model_hint("gpt-5.4 extra"), None);
        assert_eq!(sanitize_model_hint("gpt-5.4\n"), None);
        assert_eq!(sanitize_model_hint("gpt-5.4\u{0000}"), None);
        for unsafe_meta in [
            "%OPENAI_API_KEY%&calc",
            "gpt-5.4|whoami",
            "gpt-5.4;rm",
            "$(whoami)",
            "`whoami`",
            "gpt\"5.4",
            "gpt'5.4",
            "gpt<5.4>",
            "gpt\\5.4",
            "gpt!5.4",
            "gpt^5.4",
            "gpt*5.4",
            "gpt?5.4",
            "gpt{5.4}",
        ] {
            assert_eq!(
                sanitize_model_hint(unsafe_meta),
                None,
                "expected None for {unsafe_meta:?}"
            );
        }
        let too_long = "m".repeat(129);
        assert_eq!(sanitize_model_hint(&too_long), None);
    }
}

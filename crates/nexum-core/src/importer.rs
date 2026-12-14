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
        })
    }
}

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

/// 読み取り専用セッションインポーター契約。
///
/// 実装は他アプリの内部 SQLite DB 等へ一切接続・書き込みを行わず、
/// 公開 JSON / JSONL ログの読み取りのみを行うこと。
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
}

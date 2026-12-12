//! 永続化層の構造化エラー型定義。

use std::fmt;

use nexum_contracts::ErrorCode;

/// SQLite / PostgreSQL 永続化層で発生するエラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// 対象レコードが存在しない。
    NotFound(String),
    /// 一意制約違反などによる競合。
    Conflict(String),
    /// 排他リース競合（`FailFast` による取得ブロック）。
    LeaseConflictBlocked(String),
    /// フェンシングトークン不一致・失効・旧エポックによる拒否。
    LeaseFencingRejected(String),
    /// 値の形式不正・オーバーフロー・整合性違反。
    InvalidData(String),
    /// SQLite / PostgreSQL / マイグレーション / I/O 基盤エラー。
    Database(String),
}

impl StorageError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::LeaseConflictBlocked(_) => ErrorCode::LeaseConflictBlocked,
            Self::LeaseFencingRejected(_) => ErrorCode::LeaseFencingRejected,
            Self::InvalidData(_) => ErrorCode::InvalidParams,
            Self::Database(_) => ErrorCode::InternalError,
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
            Self::LeaseConflictBlocked(msg) => write!(f, "lease conflict blocked: {msg}"),
            Self::LeaseFencingRejected(msg) => write!(f, "lease fencing rejected: {msg}"),
            Self::InvalidData(msg) => write!(f, "invalid data: {msg}"),
            Self::Database(msg) => write!(f, "database error: {msg}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<sqlx::Error> for StorageError {
    fn from(err: sqlx::Error) -> Self {
        match &err {
            sqlx::Error::RowNotFound => Self::NotFound("requested row was not found".to_owned()),
            sqlx::Error::Database(db_err) => {
                if db_err.is_unique_violation() {
                    Self::Conflict(db_err.message().to_owned())
                } else if db_err.is_foreign_key_violation() {
                    Self::InvalidData(format!("foreign key violation: {}", db_err.message()))
                } else {
                    Self::Database(db_err.message().to_owned())
                }
            }
            _ => Self::Database(err.to_string()),
        }
    }
}

impl From<sqlx::migrate::MigrateError> for StorageError {
    fn from(err: sqlx::migrate::MigrateError) -> Self {
        Self::Database(format!("migration failed: {err}"))
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(err: serde_json::Error) -> Self {
        Self::InvalidData(format!("json serialization error: {err}"))
    }
}

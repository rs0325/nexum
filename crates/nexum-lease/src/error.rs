//! `nexum-lease` 構造化エラー型定義。

use nexum_contracts::ErrorCode;
use nexum_core::driver::DriverError;
use nexum_storage::StorageError;
use thiserror::Error;

/// 排他リースエンジンで発生するエラー。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LeaseError {
    /// スコープ書式不正または `allow_subscopes = false` 違反。
    #[error("invalid lease scope: {0}")]
    InvalidScope(String),

    /// パラメータ不正。
    #[error("invalid lease params: {0}")]
    InvalidParams(String),

    /// 対象リースまたはターゲットが存在しない。
    #[error("lease not found: {0}")]
    NotFound(String),

    /// 排他競合かつ `FailFast` による取得ブロック。
    #[error("lease conflict blocked: {0}")]
    ConflictBlocked(String),

    /// 未保持・失効・強制回収済み・旧エポックトークンによる拒否。
    #[error("lease fencing rejected: {0}")]
    FencingRejected(String),

    /// 状態遷移の競合（終了済みリースの二重解放等）。
    #[error("lease state conflict: {0}")]
    Conflict(String),

    /// ストレージバックエンド内部エラー。
    #[error("lease storage error: {0}")]
    Storage(String),
}

impl LeaseError {
    /// JSON-RPC 構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidScope(_) | Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::ConflictBlocked(_) => ErrorCode::LeaseConflictBlocked,
            Self::FencingRejected(_) => ErrorCode::LeaseFencingRejected,
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::Storage(_) => ErrorCode::InternalError,
        }
    }

    /// `nexum_core::DriverError` へ変換する。
    pub fn into_driver_error(self) -> DriverError {
        DriverError::Coded {
            code: self.error_code(),
            message: self.to_string(),
        }
    }
}

impl From<StorageError> for LeaseError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::NotFound(msg) => Self::NotFound(msg),
            StorageError::Conflict(msg) => Self::Conflict(msg),
            StorageError::LeaseConflictBlocked(msg) => Self::ConflictBlocked(msg),
            StorageError::LeaseFencingRejected(msg) => Self::FencingRejected(msg),
            StorageError::InvalidData(msg) => Self::InvalidParams(msg),
            StorageError::Database(msg) => Self::Storage(msg),
        }
    }
}

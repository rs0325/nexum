//! 共有契約 #2: `AgentDriver` / `LiveSession` トレイト契約。
//!
//! 外部ドライバー（ACP / Claude CLI / モック）と将来の内蔵ハーネスが共通実装する
//! `Send + Sync` かつ `dyn` オブジェクト安全な最小非同期契約。

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub use nexum_contracts::{
    AttentionDecision, AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput,
    ErrorCode, ExecutionTarget, NormalizedAgentEvent, PermissionMode,
};
pub use tokio::sync::mpsc;

/// オブジェクト安全な `Send` 非同期戻り値型。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// ライブセッションからデーモンへ正規化イベントを送出するチャネル送信端。
pub type DriverEventSender = mpsc::Sender<NormalizedAgentEvent>;

/// セッション開始仕様。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStartSpec {
    pub session_id: String,
    pub driver_id: String,
    pub target: ExecutionTarget,
    /// 再開時に引き継ぐ外部ネイティブセッション ID（ACP sessionId / Claude `--resume <id>`）。
    pub resume_external_id: Option<String>,
    /// フォーク再開フラグ（Claude `--fork-session` 等）。
    pub fork_session: bool,
    pub model_override: Option<String>,
    pub reasoning_effort: Option<String>,
    /// 内蔵ハーネス利用時のハーネス名（外部 CLI ドライバーでは `None`）。
    pub harness_name: Option<String>,
    /// 内蔵ハーネス利用時の役割名（外部 CLI ドライバーでは `None`）。
    pub harness_role: Option<String>,
    /// セッションのアクセス権モード。
    pub permission_mode: PermissionMode,
}

/// ドライバー実行エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverError {
    UnsupportedTarget(String),
    Unsupported(String),
    Unavailable(String),
    InvalidState(String),
    ProcessFailed(String),
    ProtocolError(String),
    Cancelled,
    Io(String),
    Internal(String),
    Coded { code: ErrorCode, message: String },
}

impl DriverError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::UnsupportedTarget(_) => ErrorCode::UnsupportedTarget,
            Self::Unsupported(_) => ErrorCode::Conflict,
            Self::Unavailable(_) => ErrorCode::DriverUnavailable,
            Self::InvalidState(_) => ErrorCode::Conflict,
            Self::Coded { code, .. } => *code,
            Self::ProcessFailed(_)
            | Self::ProtocolError(_)
            | Self::Cancelled
            | Self::Io(_)
            | Self::Internal(_) => ErrorCode::InternalError,
        }
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedTarget(msg) => write!(f, "unsupported execution target: {msg}"),
            Self::Unsupported(msg) => write!(f, "driver operation unsupported: {msg}"),
            Self::Unavailable(msg) => write!(f, "driver unavailable: {msg}"),
            Self::InvalidState(msg) => write!(f, "invalid driver state: {msg}"),
            Self::ProcessFailed(msg) => write!(f, "driver process failed: {msg}"),
            Self::ProtocolError(msg) => write!(f, "driver protocol error: {msg}"),
            Self::Cancelled => write!(f, "driver operation cancelled"),
            Self::Io(msg) => write!(f, "driver I/O error: {msg}"),
            Self::Internal(msg) => write!(f, "driver internal error: {msg}"),
            Self::Coded { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DriverError {}

/// 起動済みライブセッション操作契約。
pub trait LiveSession: Send + Sync {
    /// 外部エージェントが採番した再開用セッション ID を返す（未確定時は `None`）。
    fn external_session_id(&self) -> Option<String>;

    /// 新規ターン入力を送信する。以降の出力は `start_session` 時の `event_tx` へ非同期送出される。
    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>>;

    /// 現在実行中のターンへ途中入力を注入する。非対応ドライバーは `DriverError::Unsupported` を返す。
    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let _ = input;
        Box::pin(async {
            Err(DriverError::Unsupported(
                "mid-turn steering is not supported by this driver".to_owned(),
            ))
        })
    }

    /// 現在実行中のターンを中断する（プロセスまたはプロトコルキャンセル）。
    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>>;

    /// 待機中の注意項目（Attention Queue）を解決する。
    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: nexum_contracts::AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        let _ = decision;
        let id = attention_id.to_owned();
        Box::pin(async move {
            Err(DriverError::InvalidState(format!(
                "attention resolution is not supported or not pending: {id}"
            )))
        })
    }

    /// セッションと背後プロセスをグレースフル終了する。
    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>>;

    /// このセッションが直接管理・起動している現在稼働中のルート OS 子プロセス PID 一覧。
    ///
    /// リソースモニター（タスクマネージャー）が各セッションに紐づく子孫プロセスツリーを
    /// 帰属させるための拡張フック。既定実装は空ベクタを返し、既存の外部／フォーク
    /// ドライバーとの完全な後方互換性を維持する。
    fn tracked_pids(&self) -> Vec<u32> {
        Vec::new()
    }

    /// このセッションが独立したデタッチワーカープロセス上で稼働しているかを返す。
    ///
    /// 既定実装は `false` とし、既存の外部／フォークドライバーとの 100% 後方互換性を維持する。
    fn is_detached_worker(&self) -> bool {
        false
    }
}

/// 外部エージェント・内蔵ハーネス共通ドライバー契約。
pub trait AgentDriver: Send + Sync {
    fn driver_id(&self) -> &str;
    fn display_name(&self) -> &str;
    fn capabilities(&self) -> DriverCapabilities;

    /// 課金通信を一切行わず、CLI 実行ファイルの解決可否のみを検査する。
    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability>;

    /// ライブセッションを開始し、正規化イベント送出先チャネルへ接続する。
    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: DriverEventSender,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn トレイトがオブジェクト安全かつsend_syncを満たす() {
        fn assert_object_safe<T: ?Sized + Send + Sync>() {}
        assert_object_safe::<dyn AgentDriver>();
        assert_object_safe::<dyn LiveSession>();
    }

    #[test]
    fn ドライバーエラーが適切なrpcエラーコードへ写像される() {
        assert_eq!(
            DriverError::UnsupportedTarget("ssh".to_owned()).error_code(),
            ErrorCode::UnsupportedTarget
        );
        assert_eq!(
            DriverError::Unavailable("missing cli".to_owned()).error_code(),
            ErrorCode::DriverUnavailable
        );
        assert_eq!(
            DriverError::InvalidState("busy".to_owned()).error_code(),
            ErrorCode::Conflict
        );
        let unsupported = DriverError::Unsupported("not implemented".to_owned());
        assert_eq!(unsupported.error_code(), ErrorCode::Conflict);
        assert_eq!(
            unsupported.to_string(),
            "driver operation unsupported: not implemented"
        );
    }

    #[test]
    fn live_sessionの既定tracked_pidsは空ベクタを返しdyn互換性を維持する() {
        struct DummySession;

        impl LiveSession for DummySession {
            fn external_session_id(&self) -> Option<String> {
                None
            }

            fn send_turn<'a>(
                &'a self,
                _input: DriverTurnInput,
            ) -> BoxFuture<'a, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }

            fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }

            fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let session: Arc<dyn LiveSession> = Arc::new(DummySession);
        assert!(session.tracked_pids().is_empty());
        assert!(!session.is_detached_worker());
    }

    #[tokio::test]
    async fn live_sessionの既定steer_turnはunsupportedエラーを返す() {
        struct DummySession;

        impl LiveSession for DummySession {
            fn external_session_id(&self) -> Option<String> {
                None
            }

            fn send_turn<'a>(
                &'a self,
                _input: DriverTurnInput,
            ) -> BoxFuture<'a, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }

            fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }

            fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let session: Arc<dyn LiveSession> = Arc::new(DummySession);
        let err = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "t1".to_owned(),
                prompt: "steer".to_owned(),
                permission_mode: PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect_err("default steer_turn must return Unsupported");
        assert!(matches!(err, DriverError::Unsupported(_)));
        assert_eq!(err.error_code(), ErrorCode::Conflict);
    }
}

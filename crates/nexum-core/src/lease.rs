//! M4 クレート間疎結合境界トレイト（Lease フェンシング・トンネル転送・SQL 承認・リモート実行）。
//!
//! `nexum-lease` / `nexum-remote` / `nexum-db-inspector` / `nexum-harness` / `nexumd` が
//! 互いの実装詳細へ直接依存せず並列実装できるよう、すべて `Send + Sync` かつ `dyn` オブジェクト安全な
//! 非同期トレイトとして定義する。

use std::net::SocketAddr;
use std::sync::Mutex;

use nexum_contracts::{LeaseKey, LeaseToken, SqlClassification};

use crate::driver::{BoxFuture, DriverError};

/// フェンシングトークン検証境界（`nexum-lease` が実装し、`nexum-remote` 等が呼び出す）。
pub trait LeaseFenceVerifier: Send + Sync {
    /// 指定 `(target_id, os_user, scope)` に対し `token` が現在有効な最新エポックか検証する。
    /// 無効・期限切れ・強制回収済みの場合は `DriverError::Coded { code: ErrorCode::LeaseFencingRejected, .. }` を返す。
    fn verify_fence<'a>(
        &'a self,
        key: &'a LeaseKey,
        token: &'a LeaseToken,
    ) -> BoxFuture<'a, Result<(), DriverError>>;
}

/// フェンシング失効・強制回収の即時通知境界（`nexum-remote` 等が実装し、`nexum-lease` が発火する）。
pub trait LeaseFenceObserver: Send + Sync {
    /// リースが `Expired` / `Revoked` へ遷移しエポックが前進した直後に呼ばれる。
    /// 実装側は該当 `(lease_id, invalidated_epoch)` に紐づくチャネル・SFTP・ポートフォワード・子プロセスを即時切断する。
    fn on_fence_invalidated<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        lease_id: &'a str,
        invalidated_epoch: u64,
        new_floor_epoch: u64,
    ) -> BoxFuture<'a, ()>;
}

/// ローカル Loopback ポートフォワードハンドル（Drop 時にバックグラウンド転送タスクを停止可能）。
pub struct LoopbackForwardHandle {
    /// バインドされた `127.0.0.1:<ephemeral>` アドレス。
    pub local_addr: SocketAddr,
    /// 転送停止用コールバック（任意、`close(&self)` と `Drop` で 1 回のみ実行）。
    on_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl std::fmt::Debug for LoopbackForwardHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopbackForwardHandle")
            .field("local_addr", &self.local_addr)
            .finish()
    }
}

impl LoopbackForwardHandle {
    /// 新しい Loopback フォワードハンドルを生成する。
    pub fn new(local_addr: SocketAddr, on_close: Option<Box<dyn FnOnce() + Send>>) -> Self {
        Self {
            local_addr,
            on_close: Mutex::new(on_close),
        }
    }

    /// 明示的にフォワードを閉じる（複数回・`Drop` との重複呼び出しでも 1 回のみ実行）。
    pub fn close(&self) {
        let cb = self
            .on_close
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(cb) = cb {
            cb();
        }
    }
}

impl Drop for LoopbackForwardHandle {
    fn drop(&mut self) {
        self.close();
    }
}

/// SSH リース連動ローカル Loopback ポートフォワード提供境界（`nexum-remote` が実装し `nexum-db-inspector` が利用）。
pub trait FencedTunnelProvider: Send + Sync {
    /// 有効な `LeaseToken` を検証した上で `127.0.0.1:0 -> remote_host:remote_port` の転送を開く。
    #[allow(clippy::too_many_arguments)]
    fn open_loopback_forward<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        scope: &'a str,
        token: &'a LeaseToken,
        remote_host: &'a str,
        remote_port: u16,
    ) -> BoxFuture<'a, Result<LoopbackForwardHandle, DriverError>>;
}

/// `WriteGated` SQL 実行に対する承認要求ペイロード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlApprovalRequest {
    pub workspace_id: String,
    pub session_id: Option<String>,
    pub profile_id: String,
    pub profile_name: String,
    pub sql: String,
    pub sql_sha256: String,
    pub classification: SqlClassification,
    /// `false` = Attention を起票し `Pending` を即返却、`true` = ユーザー解決まで待機し `ApprovedOnce` / `Denied` を返却。
    pub wait_for_resolution: bool,
}

/// `WriteGated` SQL 承認ゲートからの応答（無制限 `ApproveAlways` は設計上提供しない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlApprovalDecision {
    /// 承認待ちの `AttentionItem` を起票済み（非同期解決待ち）。
    Pending { attention_id: String },
    /// 今回限りの実行を承認済み。
    ApprovedOnce { attention_id: String },
    /// 実行を拒否。
    Denied { reason: Option<String> },
}

/// `nexum-db-inspector` が `AttentionKind::ToolApproval` を起票・照会するための境界トレイト。
pub trait SqlApprovalRequester: Send + Sync {
    /// `WriteGated` SQL に対する承認を起票（または解決結果を待機）する。
    fn request_sql_approval<'a>(
        &'a self,
        request: SqlApprovalRequest,
    ) -> BoxFuture<'a, Result<SqlApprovalDecision, DriverError>>;
}

/// リモートコマンド実行結果（`nexum-harness` の `ExecutionTarget::SshLease` 結線用軽量抽象）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub truncated: bool,
}

/// `ExecutionTarget::SshLease` 向けリモートコマンド実行ポート（`nexum-remote` が実装し `nexum-harness` が利用）。
pub trait RemoteTargetExecPort: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn exec_fenced<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        scope: &'a str,
        token: &'a LeaseToken,
        command: &'a str,
        working_dir: Option<&'a str>,
        timeout_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, DriverError>>;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn 全m4境界トレイトがオブジェクト安全かつsend_syncを満たす() {
        fn assert_object_safe<T: ?Sized + Send + Sync>() {}
        assert_object_safe::<dyn LeaseFenceVerifier>();
        assert_object_safe::<dyn LeaseFenceObserver>();
        assert_object_safe::<dyn FencedTunnelProvider>();
        assert_object_safe::<dyn SqlApprovalRequester>();
        assert_object_safe::<dyn RemoteTargetExecPort>();
        assert_object_safe::<LoopbackForwardHandle>();
    }

    #[test]
    fn loopback_forward_handleはdrop時にcloseコールバックを一度だけ呼ぶ() {
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let addr: SocketAddr = "127.0.0.1:45123".parse().expect("valid addr");
        {
            let handle = LoopbackForwardHandle::new(
                addr,
                Some(Box::new(move || {
                    flag.store(true, Ordering::SeqCst);
                })),
            );
            assert_eq!(handle.local_addr, addr);
            assert!(!closed.load(Ordering::SeqCst));
        }
        assert!(closed.load(Ordering::SeqCst));
    }

    #[test]
    fn loopback_forward_handleのclose重複呼び出しとdropでも一度だけ実行される() {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let addr: SocketAddr = "127.0.0.1:45124".parse().expect("valid addr");
        {
            let handle = LoopbackForwardHandle::new(
                addr,
                Some(Box::new(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                })),
            );
            handle.close();
            handle.close();
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn sql_approval_requestはwait_for_resolutionフラグを保持する() {
        let req_async = SqlApprovalRequest {
            workspace_id: "ws-1".to_string(),
            session_id: None,
            profile_id: "prof-1".to_string(),
            profile_name: "local-pg".to_string(),
            sql: "DELETE FROM items WHERE id = 1".to_string(),
            sql_sha256: "abc123".to_string(),
            classification: SqlClassification::WriteGated {
                reason: nexum_contracts::WriteGateReason::MutatingDml,
                statement_kinds: vec!["DELETE".to_string()],
            },
            wait_for_resolution: false,
        };
        assert!(!req_async.wait_for_resolution);

        let req_sync = SqlApprovalRequest {
            wait_for_resolution: true,
            ..req_async
        };
        assert!(req_sync.wait_for_resolution);
    }
}

//! M4 排他リース・リモートターゲット永続化用の共通リクエスト／レスポンス型。

use nexum_contracts::{LeaseConflictPolicy, LeaseRecord, LeaseState, LeaseToken};
use serde::{Deserialize, Serialize};

/// 排他リース取得要求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAcquireRequest {
    pub lease_id: String,
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub owner_daemon_id: String,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub holder_label: String,
    pub conflict_policy: LeaseConflictPolicy,
    pub conflict_attention_id: Option<String>,
    pub ttl_ms: u64,
    pub grace_period_ms: u64,
    /// `Some(bool)` で明示指定された場合はその値を使用し、`None` ならターゲット定義の `allow_subscopes` を参照する。
    pub allow_subscopes: Option<bool>,
}

/// 排他リース取得結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAcquireOutcome {
    pub lease: LeaseRecord,
    pub token: Option<LeaseToken>,
    /// `conflict_policy == AskAttention` かつ競合して `Queued` になった場合に `true`。
    pub conflict_attention_needed: bool,
    pub current_fencing_epoch: u64,
}

/// 失効・強制回収されたリースのフェンシング通知情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseInvalidation {
    pub target_id: String,
    pub os_user: String,
    pub lease_id: String,
    pub invalidated_epoch: u64,
    pub new_floor_epoch: u64,
    pub record: LeaseRecord,
}

/// 正常解放 (`release`) 結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseReleaseOutcome {
    pub released: LeaseRecord,
    pub promoted: Vec<LeaseRecord>,
    pub current_fencing_epoch: u64,
}

/// 強制回収 (`revoke`) 結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRevokeOutcome {
    pub revoked: LeaseRecord,
    pub invalidated_epoch: u64,
    /// `Revoked` 遷移直後に単調増加させたフェンシング下限エポック。
    pub new_floor_epoch: u64,
    /// 昇格後も含めた最新のフェンシングエポック。
    pub new_fencing_epoch: u64,
    pub promoted: Vec<LeaseRecord>,
}

/// 切断猶予 (`mark_grace_period`) 結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseGraceOutcome {
    pub lease: LeaseRecord,
    /// `grace_period_ms == 0` により即時 `Expired` となった場合のみ `Some`。
    pub invalidated: Option<LeaseInvalidation>,
    pub promoted: Vec<LeaseRecord>,
    pub current_fencing_epoch: u64,
}

/// 決定論的 Reaper (`tick`) 結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseTickOutcome {
    pub transitioned_to_grace: Vec<LeaseRecord>,
    pub expired: Vec<LeaseInvalidation>,
    pub promoted: Vec<LeaseRecord>,
}

/// 起動時クラッシュ回収 (`recover_owner_leases_on_startup`) 結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseRecoveryOutcome {
    pub expired: Vec<LeaseInvalidation>,
    pub promoted: Vec<LeaseRecord>,
}

/// リース一覧取得フィルタ。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseListFilter {
    pub target_id: Option<String>,
    pub os_user: Option<String>,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub state: Option<LeaseState>,
    pub include_ended: bool,
}

/// PostgreSQL `pg_notify('nexum_lease_events', ...)` ペイロード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseEventNotification {
    pub event_kind: String,
    pub target_id: String,
    pub os_user: String,
    pub lease_id: String,
    pub fencing_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promoted_lease_ids: Vec<String>,
    pub timestamp_ms: u64,
}

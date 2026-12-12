#![forbid(unsafe_code)]
//! Nexum 排他 Lease エンジン（`(target_id, os_user, scope)` 排他制御・単調増加フェンシングトークン・
//! 飢餓防止付き FIFO 待機キュー・`GracePeriod` 猶予・監査ログ秘密情報マスク）。

pub mod engine;
pub mod error;
pub mod mask;
pub mod scope;
pub mod store;

pub use engine::LeaseEngine;
pub use error::LeaseError;
pub use mask::{SecretMasker, mask_audit_summary};
pub use nexum_contracts::{
    LeaseConflictPolicy, LeaseKey, LeaseQueueSnapshot, LeaseRecord, LeaseState, LeaseToken,
};
pub use nexum_storage::{
    LeaseAcquireOutcome, LeaseAcquireRequest, LeaseEventNotification, LeaseGraceOutcome,
    LeaseInvalidation, LeaseListFilter, LeaseRecoveryOutcome, LeaseReleaseOutcome,
    LeaseRevokeOutcome, LeaseTickOutcome,
};
pub use scope::{scopes_conflict, select_promotable_indices, validate_scope};
pub use store::{InMemoryLeaseStore, LeaseStoreBackend, PostgresLeaseStore, SqliteLeaseStore};

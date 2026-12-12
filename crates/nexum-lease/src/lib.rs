//! Nexum 排他 Lease エンジン（Wave 2a: Issue #40 で本実装）。
//!
//! `(target_id, os_user, scope)` 単位の排他制御・単調増加フェンシングトークン・
//! 飢餓防止付き FIFO 待機キュー・`GracePeriod` 猶予・監査ログマスクを提供する。

pub use nexum_contracts::{LeaseConflictPolicy, LeaseKey, LeaseRecord, LeaseState, LeaseToken};

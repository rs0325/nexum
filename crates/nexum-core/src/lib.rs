//! Nexum 共通コア基盤。
//!
//! ブランド設定・ID 生成・外部エージェントプリセット・セキュリティ境界検証・
//! および `AgentDriver` / `LiveSession` トレイト契約を単一正本として提供する。

pub mod brand;
pub mod daemon_lock;
pub mod driver;
pub mod id;
pub mod importer;
pub mod lease;
pub mod presets;
pub mod secrets;
pub mod security;

pub use nexum_contracts::{ExecutionTarget, LeaseToken};

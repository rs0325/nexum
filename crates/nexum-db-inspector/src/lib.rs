//! Nexum 対象 DB Inspector・厳密 SQL 分類器・承認ゲート付き内蔵 MCP（Wave 2c: Issue #42 で本実装）。
//!
//! `sqlparser` による Fail-Closed SQL 分類、`sqlx` (`tls-native-tls`) 経由の対象 DB 接続、
//! および `AttentionKind::ToolApproval` 承認ゲートを提供する。

pub use nexum_contracts::{DbEngineKind, DbProfileRecord, SqlClassification, WriteGateReason};

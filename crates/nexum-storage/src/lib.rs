#![forbid(unsafe_code)]
//! Nexum 永続化層（SQLite WAL + FTS5 + `seq_id` イベントログ）。
//!
//! M1 後続タスクにて SQLite マイグレーションおよび `SqliteStorage` 実装を配置する骨格クレート。

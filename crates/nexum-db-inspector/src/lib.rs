//! Nexum 対象 DB Inspector・厳密 SQL 分類器・承認ゲート付き内蔵 MCP。
//!
//! - [`classifier`]: `sqlparser 0.64.0` による Fail-Closed SQL 分類器および `sql_sha256` ヘルパー。
//! - [`inspector`]: `sqlx` (`tls-native-tls`) + `FencedTunnelProvider` + ワンタイム承認台帳付き
//!   対象 DB スキーマインスペクタ・クエリ実行サービス（[`DbInspectorService`]）。
//! - [`mcp_tools`]: `nexum_db_schema` / `nexum_db_query` 内蔵 MCP ツール定義と統一ハンドラ（[`DbMcpToolHandler`]）。

pub mod classifier;
pub mod inspector;
pub mod mcp_tools;

pub use classifier::{classify_sql, sql_returns_rows, sql_sha256};
pub use inspector::{
    DEFAULT_MAX_ROWS, DbInspectorService, MAX_PENDING_APPROVALS, MAX_RESULT_PAYLOAD_BYTES,
    MAX_ROWS_LIMIT, PendingSqlApproval, clamp_max_rows, quote_sqlite_ident,
};
pub use mcp_tools::{
    DbMcpToolDefinition, DbMcpToolHandler, DbMcpToolResponse, DbProfileResolver,
    InMemoryDbProfileResolver, NEXUM_DB_QUERY_TOOL, NEXUM_DB_SCHEMA_TOOL, db_mcp_tool_definitions,
    db_query_tool_input_schema, db_schema_tool_input_schema,
};
pub use nexum_contracts::{
    DbColumnInfo, DbEngineKind, DbForeignKeyInfo, DbIndexInfo, DbProfileRecord, DbQueryOutcome,
    DbQueryParams, DbSchemaSnapshot, DbTableSchema, DbTunnelConfig, SqlClassification,
    WriteGateReason,
};

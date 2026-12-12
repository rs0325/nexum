//! 内蔵 MCP ツールハンドラ（`nexum_db_schema`, `nexum_db_query`）。
//!
//! `nexum-harness` の内蔵ツールレジストリおよび `nexumd` の MCP エンドポイント双方から
//! 同一ハンドラ経由で呼び出せる統一ディスパッチャと JSON Schema 定義を提供する。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use nexum_contracts::{DbProfileRecord, ErrorCode, LeaseToken};
use nexum_core::driver::{BoxFuture, DriverError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::inspector::{
    APPROVAL_DENIED_PREFIX, DEFAULT_MAX_ROWS, DbInspectorService, MAX_ROWS_LIMIT,
};

/// スキーマ取得用内蔵 MCP ツール名（常に自動許可）。
pub const NEXUM_DB_SCHEMA_TOOL: &str = "nexum_db_schema";

/// クエリ実行用内蔵 MCP ツール名（`ReadOnly` は即時実行、`WriteGated` は承認待機）。
pub const NEXUM_DB_QUERY_TOOL: &str = "nexum_db_query";

/// MCP ツール定義メタデータ（名前・説明・JSON Schema）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DbMcpToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

/// MCP ツール呼び出し結果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DbMcpToolResponse {
    pub is_error: bool,
    pub content: Value,
}

/// `profile_id` から `DbProfileRecord` を解決する疎結合トレイト。
pub trait DbProfileResolver: Send + Sync {
    fn resolve_profile<'a>(
        &'a self,
        profile_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<DbProfileRecord>, DriverError>>;
}

/// テスト・軽量利用向けのインメモリ `DbProfileResolver`。
#[derive(Debug, Default)]
pub struct InMemoryDbProfileResolver {
    profiles: RwLock<HashMap<String, DbProfileRecord>>,
}

impl InMemoryDbProfileResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, profile: DbProfileRecord) {
        if let Ok(mut guard) = self.profiles.write() {
            guard.insert(profile.profile_id.clone(), profile);
        }
    }
}

impl DbProfileResolver for InMemoryDbProfileResolver {
    fn resolve_profile<'a>(
        &'a self,
        profile_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<DbProfileRecord>, DriverError>> {
        let id = profile_id.to_owned();
        Box::pin(async move {
            let guard = self
                .profiles
                .read()
                .map_err(|_| DriverError::Internal("profile resolver lock poisoned".to_owned()))?;
            Ok(guard.get(&id).cloned())
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DbSchemaToolArgs {
    profile_id: String,
    #[serde(default)]
    table_filter: Option<String>,
    #[serde(default)]
    lease_token: Option<LeaseToken>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DbQueryToolArgs {
    profile_id: String,
    sql: String,
    #[serde(default)]
    max_rows: Option<u32>,
    #[serde(default)]
    lease_token: Option<LeaseToken>,
}

/// `nexum_db_schema` の JSON Schema 定義を返す。
pub fn db_schema_tool_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile_id": {
                "type": "string",
                "description": "Target DB profile identifier"
            },
            "table_filter": {
                "type": "string",
                "description": "Optional case-insensitive substring filter for table names"
            },
            "lease_token": {
                "type": "object",
                "description": "Optional SSH lease fencing token (required when profile uses ViaSshLease tunnel)",
                "properties": {
                    "lease_id": { "type": "string" },
                    "lease_epoch": { "type": "integer", "minimum": 0 }
                },
                "required": ["lease_id", "lease_epoch"]
            }
        },
        "required": ["profile_id"],
        "additionalProperties": false
    })
}

/// `nexum_db_query` の JSON Schema 定義を返す。
pub fn db_query_tool_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile_id": {
                "type": "string",
                "description": "Target DB profile identifier"
            },
            "sql": {
                "type": "string",
                "description": "SQL statement to execute (read-only executes immediately; write-gated requires operator approval)"
            },
            "max_rows": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_ROWS_LIMIT,
                "default": DEFAULT_MAX_ROWS,
                "description": "Maximum number of rows to return (clamped to 1..=1000)"
            },
            "lease_token": {
                "type": "object",
                "description": "Optional SSH lease fencing token (required when profile uses ViaSshLease tunnel)",
                "properties": {
                    "lease_id": { "type": "string" },
                    "lease_epoch": { "type": "integer", "minimum": 0 }
                },
                "required": ["lease_id", "lease_epoch"]
            }
        },
        "required": ["profile_id", "sql"],
        "additionalProperties": false
    })
}

/// 内蔵 DB MCP ツール定義一覧（`nexum_db_schema`, `nexum_db_query`）を返す。
pub fn db_mcp_tool_definitions() -> Vec<DbMcpToolDefinition> {
    vec![
        DbMcpToolDefinition {
            name: NEXUM_DB_SCHEMA_TOOL,
            description: "Inspect tables, columns, primary keys, foreign keys, and indexes of a configured target database profile (always read-only).",
            input_schema: db_schema_tool_input_schema(),
        },
        DbMcpToolDefinition {
            name: NEXUM_DB_QUERY_TOOL,
            description: "Execute a SQL query against a configured target database profile. Read-only queries run immediately; write-gated queries require explicit one-time operator approval.",
            input_schema: db_query_tool_input_schema(),
        },
    ]
}

/// 内蔵 DB MCP ツール統一ディスパッチャ。
pub struct DbMcpToolHandler {
    inspector: Arc<DbInspectorService>,
    profile_resolver: Arc<dyn DbProfileResolver>,
}

impl std::fmt::Debug for DbMcpToolHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbMcpToolHandler")
            .field("inspector", &self.inspector)
            .finish()
    }
}

impl DbMcpToolHandler {
    /// `DbInspectorService` と `DbProfileResolver` からハンドラを構築する。
    pub fn new(
        inspector: Arc<DbInspectorService>,
        profile_resolver: Arc<dyn DbProfileResolver>,
    ) -> Self {
        Self {
            inspector,
            profile_resolver,
        }
    }

    /// 公開ツール定義一覧を返す。
    pub fn tool_definitions() -> Vec<DbMcpToolDefinition> {
        db_mcp_tool_definitions()
    }

    /// 指定ツール名がこのハンドラの担当対象かを返す。
    pub fn handles_tool(tool_name: &str) -> bool {
        matches!(tool_name, NEXUM_DB_SCHEMA_TOOL | NEXUM_DB_QUERY_TOOL)
    }

    /// MCP ツール呼び出しをディスパッチし、構造化 JSON 応答を返す。
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
        session_id: Option<&str>,
    ) -> DbMcpToolResponse {
        match tool_name {
            NEXUM_DB_SCHEMA_TOOL => self.handle_schema(arguments).await,
            NEXUM_DB_QUERY_TOOL => self.handle_query(arguments, session_id).await,
            other => error_response(
                ErrorCode::InvalidParams,
                format!("unknown DB MCP tool: {other}"),
                false,
            ),
        }
    }

    async fn handle_schema(&self, arguments: Value) -> DbMcpToolResponse {
        let args: DbSchemaToolArgs = match serde_json::from_value(arguments) {
            Ok(parsed) => parsed,
            Err(err) => {
                return error_response(
                    ErrorCode::InvalidParams,
                    format!("invalid arguments for {NEXUM_DB_SCHEMA_TOOL}: {err}"),
                    false,
                );
            }
        };

        let profile = match self.resolve_profile_or_error(&args.profile_id).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };

        match self
            .inspector
            .inspect_schema(
                &profile,
                args.table_filter.as_deref(),
                args.lease_token.as_ref(),
            )
            .await
        {
            Ok(snapshot) => match serde_json::to_value(snapshot) {
                Ok(content) => DbMcpToolResponse {
                    is_error: false,
                    content,
                },
                Err(err) => error_response(
                    ErrorCode::InternalError,
                    format!("failed to serialize schema snapshot: {err}"),
                    false,
                ),
            },
            Err(err) => error_response(err.error_code(), err.to_string(), false),
        }
    }

    async fn handle_query(&self, arguments: Value, session_id: Option<&str>) -> DbMcpToolResponse {
        let args: DbQueryToolArgs = match serde_json::from_value(arguments) {
            Ok(parsed) => parsed,
            Err(err) => {
                return error_response(
                    ErrorCode::InvalidParams,
                    format!("invalid arguments for {NEXUM_DB_QUERY_TOOL}: {err}"),
                    false,
                );
            }
        };

        let profile = match self.resolve_profile_or_error(&args.profile_id).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };

        // 内蔵 MCP 経由は `wait_for_resolution = true` で承認解決を待機する
        match self
            .inspector
            .execute_query(
                &profile,
                &args.sql,
                args.max_rows,
                args.lease_token.as_ref(),
                session_id,
                true,
            )
            .await
        {
            Ok(outcome) => match serde_json::to_value(outcome) {
                Ok(content) => DbMcpToolResponse {
                    is_error: false,
                    content,
                },
                Err(err) => error_response(
                    ErrorCode::InternalError,
                    format!("failed to serialize query outcome: {err}"),
                    false,
                ),
            },
            Err(err) => {
                let msg = err.to_string();
                let denied = msg.contains(APPROVAL_DENIED_PREFIX);
                error_response(err.error_code(), msg, denied)
            }
        }
    }

    async fn resolve_profile_or_error(
        &self,
        profile_id: &str,
    ) -> Result<DbProfileRecord, DbMcpToolResponse> {
        match self.profile_resolver.resolve_profile(profile_id).await {
            Ok(Some(profile)) => Ok(profile),
            Ok(None) => Err(error_response(
                ErrorCode::NotFound,
                format!("DB profile not found: {profile_id}"),
                false,
            )),
            Err(err) => Err(error_response(err.error_code(), err.to_string(), false)),
        }
    }
}

fn error_response(code: ErrorCode, message: String, denied: bool) -> DbMcpToolResponse {
    DbMcpToolResponse {
        is_error: true,
        content: json!({
            "error": message,
            "code": code,
            "denied": denied,
        }),
    }
}

//! 軸 3b: `rmcp` クライアントプール（`stdio` / `streamable_http`）および
//! 役割別 Deny-overrides-Allow MCP ツールフィルタ。

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use glob::Pattern;
use nexum_contracts::{McpServerConfig, McpTransportConfig, ToolsAxisConfig};
use nexum_core::security::sanitize_plan_cli_env;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::{
    ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess,
    streamable_http_client::StreamableHttpClientTransportConfig,
};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::RwLock;

use crate::llm::is_loopback_endpoint;
use crate::ports::{HarnessError, McpToolBridge, ToolDefinition, ToolExecutionOutput};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// MCP ツールを LLM 向け一意名 `mcp__<server_id>__<tool_name>` へ整形する。
pub fn format_mcp_tool_name(server_id: &str, tool_name: &str) -> String {
    format!("mcp__{server_id}__{tool_name}")
}

/// `mcp__<server_id>__<tool_name>` 形式のツール名を `(server_id, tool_name)` へ分解する。
pub fn parse_mcp_tool_name(qualified: &str) -> Option<(&str, &str)> {
    let rest = qualified.strip_prefix("mcp__")?;
    let (server_id, tool_name) = rest.split_once("__")?;
    if server_id.is_empty() || tool_name.is_empty() {
        return None;
    }
    Some((server_id, tool_name))
}

/// 役割別 Deny-overrides-Allow MCP ツールフィルタ評価器。
pub struct McpFilterPolicy;

impl McpFilterPolicy {
    /// 指定された `(server_id, tool_name)` が役割・ベース設定において許可されるかを判定する。
    ///
    /// 評価規則:
    /// 1. `base_tools.mcp_deny` または `role_override.mcp_deny` のいずれかに一致すれば **必ず拒否**（Deny-overrides-Allow）。
    /// 2. `role_override.mcp_allow` が `Some(list)` ならそのリストを採用（`Some(vec![])` は全拒否）。
    ///    `None` なら `base_tools.mcp_allow` を継承。
    /// 3. 採用された許可リストのいずれかのパターンに一致した場合のみ `true`。
    pub fn is_allowed(
        server_id: &str,
        tool_name: &str,
        base_tools: &ToolsAxisConfig,
        role: Option<&str>,
    ) -> bool {
        let candidates = [
            format!("mcp:{server_id}:{tool_name}"),
            format!("{server_id}:{tool_name}"),
            format_mcp_tool_name(server_id, tool_name),
            tool_name.to_owned(),
        ];

        let role_override = role.and_then(|r| base_tools.roles.get(r));

        if matches_any_pattern(&base_tools.mcp_deny, &candidates) {
            return false;
        }
        if let Some(ov) = role_override
            && matches_any_pattern(&ov.mcp_deny, &candidates)
        {
            return false;
        }

        let effective_allow: &[String] = match role_override.and_then(|ov| ov.mcp_allow.as_deref())
        {
            Some(role_allow) => role_allow,
            None => &base_tools.mcp_allow,
        };

        matches_any_pattern(effective_allow, &candidates)
    }
}

fn matches_any_pattern(patterns: &[String], candidates: &[String]) -> bool {
    patterns.iter().any(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed == "*" {
            return true;
        }
        let Ok(pat) = Pattern::new(trimmed) else {
            return false;
        };
        candidates.iter().any(|candidate| pat.matches(candidate))
    })
}

#[derive(Debug, Default, Clone)]
struct NexumMcpClientHandler;

impl rmcp::ClientHandler for NexumMcpClientHandler {}

struct ConnectedMcpServer {
    config: McpServerConfig,
    service: RunningService<RoleClient, NexumMcpClientHandler>,
    child_pid: Option<u32>,
}

/// `rmcp` クライアントプール（`McpToolBridge` 実装）。
pub struct RmcpClientPool {
    servers: RwLock<HashMap<String, Arc<ConnectedMcpServer>>>,
    stdio_pids: StdMutex<HashSet<u32>>,
    tools_config: ToolsAxisConfig,
    role: Option<String>,
}

impl RmcpClientPool {
    /// 空のプールを構築する（フィルタ設定付き）。
    pub fn new(tools_config: ToolsAxisConfig, role: Option<String>) -> Self {
        Self {
            servers: RwLock::new(HashMap::new()),
            stdio_pids: StdMutex::new(HashSet::new()),
            tools_config,
            role,
        }
    }

    /// 現在稼働中の `stdio` MCP サーバー子プロセス PID 一覧を同期取得する。
    pub fn tracked_pids(&self) -> Vec<u32> {
        let mut pids: Vec<u32> = self
            .stdio_pids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .copied()
            .filter(|&pid| pid != 0)
            .collect();
        pids.sort_unstable();
        pids
    }

    /// `ToolsAxisConfig` 内の有効な全 MCP サーバー（`enabled == true`）へ接続したプールを構築する。
    pub async fn connect_from_config(
        tools_config: ToolsAxisConfig,
        role: Option<String>,
    ) -> Result<Self, HarnessError> {
        let pool = Self::new(tools_config.clone(), role);
        for server in &tools_config.mcp_servers {
            if server.enabled
                && let Err(err) = pool.connect_server(server.clone()).await
            {
                let _ = pool.shutdown().await;
                return Err(err);
            }
        }
        Ok(pool)
    }

    /// 単一 `McpServerConfig` へ接続してプールへ登録する。
    pub async fn connect_server(&self, config: McpServerConfig) -> Result<(), HarnessError> {
        if !config.enabled {
            return Ok(());
        }
        let startup_timeout = Duration::from_millis(config.startup_timeout_ms.max(100));
        let server_id = config.id.clone();

        let (service, child_pid) = match &config.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                let cmd = Command::new(command).configure(|c| {
                    c.args(args);
                    c.kill_on_drop(true);
                    // 親プロセス由来の従量課金 API キー・NEXUM_* 環境変数をすべて除去してから
                    // 明示指定された env のみを設定する。
                    sanitize_plan_cli_env(c);
                    for (k, v) in env {
                        c.env(k, v);
                    }
                    #[cfg(windows)]
                    {
                        c.creation_flags(CREATE_NO_WINDOW);
                    }
                });

                let transport = TokioChildProcess::new(cmd).map_err(|err| {
                    HarnessError::McpError(format!(
                        "failed to spawn stdio MCP server '{server_id}': {err}"
                    ))
                })?;
                let child_pid = transport.id().filter(|&pid| pid != 0);

                let service =
                    tokio::time::timeout(startup_timeout, NexumMcpClientHandler.serve(transport))
                        .await
                        .map_err(|_| {
                            HarnessError::McpError(format!(
                                "MCP server '{server_id}' startup timed out after {}ms",
                                config.startup_timeout_ms
                            ))
                        })?
                        .map_err(|err| {
                            HarnessError::McpError(format!(
                                "MCP server '{server_id}' initialize failed: {err}"
                            ))
                        })?;
                (service, child_pid)
            }
            McpTransportConfig::StreamableHttp { url, headers } => {
                let parsed_url = reqwest::Url::parse(url).map_err(|err| {
                    HarnessError::InvalidConfig(format!(
                        "invalid HTTP MCP server URL for '{server_id}': {err}"
                    ))
                })?;
                if !matches!(parsed_url.scheme(), "http" | "https") {
                    return Err(HarnessError::InvalidConfig(format!(
                        "unsupported HTTP MCP server URL scheme '{}' for '{server_id}': only http and https are allowed",
                        parsed_url.scheme()
                    )));
                }

                let mut client_builder = reqwest::Client::builder();
                if is_loopback_endpoint(url) {
                    client_builder = client_builder.no_proxy();
                }
                let http_client = client_builder.build().map_err(|err| {
                    HarnessError::McpError(format!(
                        "failed to build HTTP client for MCP server '{server_id}': {err}"
                    ))
                })?;

                let mut custom_headers = HashMap::with_capacity(headers.len());
                for (k, v) in headers {
                    let name = HeaderName::from_str(k).map_err(|err| {
                        HarnessError::InvalidConfig(format!(
                            "invalid MCP header name '{k}' for '{server_id}': {err}"
                        ))
                    })?;
                    let value = HeaderValue::from_str(v).map_err(|err| {
                        HarnessError::InvalidConfig(format!(
                            "invalid MCP header value for '{k}' on '{server_id}': {err}"
                        ))
                    })?;
                    custom_headers.insert(name, value);
                }

                let mut transport_config =
                    StreamableHttpClientTransportConfig::with_uri(url.as_str());
                if !custom_headers.is_empty() {
                    transport_config = transport_config.custom_headers(custom_headers);
                }

                let transport =
                    StreamableHttpClientTransport::with_client(http_client, transport_config);

                let service =
                    tokio::time::timeout(startup_timeout, NexumMcpClientHandler.serve(transport))
                        .await
                        .map_err(|_| {
                            HarnessError::McpError(format!(
                                "HTTP MCP server '{server_id}' startup timed out after {}ms",
                                config.startup_timeout_ms
                            ))
                        })?
                        .map_err(|err| {
                            HarnessError::McpError(format!(
                                "HTTP MCP server '{server_id}' initialize failed: {err}"
                            ))
                        })?;
                (service, None)
            }
        };

        let mut guard = self.servers.write().await;
        if let Some(pid) = child_pid {
            self.stdio_pids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(pid);
        }
        if let Some(prev) = guard.insert(
            server_id,
            Arc::new(ConnectedMcpServer {
                config,
                service,
                child_pid,
            }),
        ) && let Some(prev_pid) = prev.child_pid
            && Some(prev_pid) != child_pid
        {
            self.stdio_pids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&prev_pid);
        }
        Ok(())
    }

    /// 接続済みサーバー ID 一覧を返す。
    pub async fn connected_server_ids(&self) -> Vec<String> {
        let guard = self.servers.read().await;
        let mut ids: Vec<String> = guard.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// 全 MCP クライアント接続および子プロセスをクリーン終了する。
    pub async fn shutdown(&self) -> Result<(), HarnessError> {
        let drained: Vec<(String, Arc<ConnectedMcpServer>)> = {
            let mut guard = self.servers.write().await;
            guard.drain().collect()
        };

        for (server_id, conn) in drained {
            let child_pid = conn.child_pid;
            match Arc::try_unwrap(conn) {
                Ok(owned) => {
                    if let Err(err) = owned.service.cancel().await {
                        tracing::warn!(server_id = %server_id, error = %err, "failed to cancel MCP service cleanly");
                    }
                }
                Err(shared) => {
                    // 他タスクが参照中の場合は cancellation_token 経由で終了を促す。
                    shared.service.cancellation_token().cancel();
                }
            }
            if let Some(pid) = child_pid {
                self.stdio_pids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&pid);
            }
        }
        Ok(())
    }

    fn check_allowed(&self, server_id: &str, tool_name: &str) -> Result<(), HarnessError> {
        if !McpFilterPolicy::is_allowed(
            server_id,
            tool_name,
            &self.tools_config,
            self.role.as_deref(),
        ) {
            return Err(HarnessError::McpError(format!(
                "MCP tool 'mcp:{server_id}:{tool_name}' is denied by harness policy"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl McpToolBridge for RmcpClientPool {
    async fn list_mcp_tools(&self) -> Result<Vec<ToolDefinition>, HarnessError> {
        let snapshot: Vec<(String, Arc<ConnectedMcpServer>)> = {
            let guard = self.servers.read().await;
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };

        let mut definitions = Vec::new();
        for (server_id, conn) in snapshot {
            let timeout = Duration::from_millis(conn.config.call_timeout_ms.max(100));
            let tools = tokio::time::timeout(timeout, conn.service.peer().list_all_tools())
                .await
                .map_err(|_| {
                    HarnessError::McpError(format!("MCP server '{server_id}' tools/list timed out"))
                })?
                .map_err(|err| {
                    HarnessError::McpError(format!(
                        "MCP server '{server_id}' tools/list failed: {err}"
                    ))
                })?;

            for tool in tools {
                let raw_name = tool.name.as_ref();
                if !McpFilterPolicy::is_allowed(
                    &server_id,
                    raw_name,
                    &self.tools_config,
                    self.role.as_deref(),
                ) {
                    continue;
                }
                let schema_value = Value::Object((*tool.input_schema).clone());
                definitions.push(ToolDefinition {
                    name: format_mcp_tool_name(&server_id, raw_name),
                    description: tool
                        .description
                        .map(|d| d.into_owned())
                        .unwrap_or_else(|| format!("MCP tool {server_id}:{raw_name}")),
                    input_schema: schema_value,
                });
            }
        }

        definitions.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(definitions)
    }

    async fn call_mcp_tool(
        &self,
        server_id: &str,
        tool_name: &str,
        call_id: &str,
        arguments: Value,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        self.check_allowed(server_id, tool_name)?;

        let conn = {
            let guard = self.servers.read().await;
            guard.get(server_id).cloned()
        }
        .ok_or_else(|| {
            HarnessError::McpError(format!("MCP server '{server_id}' is not connected"))
        })?;

        let mut params = CallToolRequestParams::new(tool_name.to_owned());
        if let Value::Object(map) = arguments {
            params = params.with_arguments(map);
        } else if !arguments.is_null() {
            return Err(HarnessError::McpError(format!(
                "MCP tool '{server_id}:{tool_name}' expects JSON object arguments"
            )));
        }

        let timeout = Duration::from_millis(conn.config.call_timeout_ms.max(100));
        let result = tokio::time::timeout(timeout, conn.service.peer().call_tool(params))
            .await
            .map_err(|_| {
                HarnessError::McpError(format!(
                    "MCP tool '{server_id}:{tool_name}' timed out after {}ms",
                    conn.config.call_timeout_ms
                ))
            })?
            .map_err(|err| {
                HarnessError::McpError(format!("MCP tool '{server_id}:{tool_name}' failed: {err}"))
            })?;

        Ok(convert_call_tool_result(
            server_id, tool_name, call_id, result,
        ))
    }
}

fn convert_call_tool_result(
    server_id: &str,
    tool_name: &str,
    call_id: &str,
    result: CallToolResult,
) -> ToolExecutionOutput {
    let mut parts = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(text) => parts.push(text.text.clone()),
            other => {
                if let Ok(json_str) = serde_json::to_string(other) {
                    parts.push(json_str);
                }
            }
        }
    }
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
        && let Ok(json_str) = serde_json::to_string(structured)
    {
        parts.push(json_str);
    }

    let is_error = result.is_error.unwrap_or(false);
    let qualified = format_mcp_tool_name(server_id, tool_name);
    ToolExecutionOutput {
        call_id: call_id.to_owned(),
        tool_name: qualified,
        content: parts.join("\n"),
        is_error,
        summary: Some(if is_error {
            format!("mcp {server_id}:{tool_name} returned error")
        } else {
            format!("mcp {server_id}:{tool_name} succeeded")
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nexum_contracts::RoleToolsOverride;

    use super::*;

    #[test]
    fn mcpフィルタがdeny_overrides_allowと役割別空リスト全拒否を厳格適用する() {
        let mut roles = BTreeMap::new();
        roles.insert(
            "architect".to_owned(),
            RoleToolsOverride {
                builtin: None,
                mcp_allow: Some(vec!["mcp:local_tools:read_*".to_owned()]),
                mcp_deny: vec!["mcp:*:delete_*".to_owned()],
            },
        );
        roles.insert(
            "locked".to_owned(),
            RoleToolsOverride {
                builtin: None,
                mcp_allow: Some(vec![]),
                mcp_deny: vec![],
            },
        );

        let config = ToolsAxisConfig {
            mcp_allow: vec!["*".to_owned()],
            mcp_deny: vec!["mcp:local_tools:write_secret".to_owned()],
            roles,
            ..ToolsAxisConfig::default()
        };

        // ベース設定
        assert!(McpFilterPolicy::is_allowed(
            "local_tools",
            "read_note",
            &config,
            None
        ));
        assert!(!McpFilterPolicy::is_allowed(
            "local_tools",
            "write_secret",
            &config,
            None
        ));

        // architect: read_* のみ許可、write_* や delete_* は拒否
        assert!(McpFilterPolicy::is_allowed(
            "local_tools",
            "read_note",
            &config,
            Some("architect")
        ));
        assert!(!McpFilterPolicy::is_allowed(
            "local_tools",
            "write_note",
            &config,
            Some("architect")
        ));
        assert!(!McpFilterPolicy::is_allowed(
            "local_tools",
            "delete_note",
            &config,
            Some("architect")
        ));

        // locked: Some(vec![]) は全拒否
        assert!(!McpFilterPolicy::is_allowed(
            "local_tools",
            "read_note",
            &config,
            Some("locked")
        ));
    }

    #[test]
    fn mcpツール名のフォーマットとパースが往復一致する() {
        let qualified = format_mcp_tool_name("local_tools", "read_note");
        assert_eq!(qualified, "mcp__local_tools__read_note");
        assert_eq!(
            parse_mcp_tool_name(&qualified),
            Some(("local_tools", "read_note"))
        );
        assert_eq!(parse_mcp_tool_name("fs_read"), None);
    }

    #[tokio::test]
    async fn stdio_mcp接続中にtracked_pidsが非ゼロpidを返しshutdown後に空になる() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("mock_mcp_server.rs");
        let tmp_dir = tempfile::tempdir().expect("tempdir for mock mcp");
        let bin_name = if cfg!(windows) {
            "mock_mcp_server.exe"
        } else {
            "mock_mcp_server"
        };
        let out_bin = tmp_dir.path().join(bin_name);
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
        let output = std::process::Command::new(rustc)
            .arg("--edition")
            .arg("2021")
            .arg(&src)
            .arg("-o")
            .arg(&out_bin)
            .output()
            .expect("invoke rustc for mock_mcp_server");
        assert!(
            output.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let server = McpServerConfig {
            id: "mock_stdio".to_owned(),
            enabled: true,
            transport: McpTransportConfig::Stdio {
                command: out_bin.to_string_lossy().into_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
            startup_timeout_ms: 10_000,
            call_timeout_ms: 5_000,
        };
        let tools_cfg = ToolsAxisConfig {
            mcp_servers: vec![server],
            mcp_allow: vec!["*".to_owned()],
            ..ToolsAxisConfig::default()
        };

        let pool = RmcpClientPool::connect_from_config(tools_cfg, None)
            .await
            .expect("connect stdio mock mcp");
        let pids = pool.tracked_pids();
        assert_eq!(pids.len(), 1);
        assert!(pids[0] > 0);

        pool.shutdown().await.expect("shutdown mcp pool");
        assert!(pool.tracked_pids().is_empty());
    }
}

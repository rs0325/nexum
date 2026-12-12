//! Nexum 共有 RPC / イベント / 稼働情報契約。
//!
//! 本クレートは Rust と TypeScript (`packages/rpc-types`) の単一正本です。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

/// JSON-RPC プロトコルバージョン定数。
pub const JSONRPC_VERSION: &str = "2.0";

/// 構造化エラーコード（フロントエンド i18n と対応付けるための安定識別子）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
}

/// JSON-RPC 2.0 リクエスト封筒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[ts(type = "JsonValue")]
    pub id: Value,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "JsonValue")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 エラーオブジェクト。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct JsonRpcError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "JsonValue")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 レスポンス封筒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[ts(type = "JsonValue")]
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "JsonValue")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// 成功レスポンスを生成する。
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// エラーレスポンスを生成する。
    pub fn err(
        id: Value,
        code: ErrorCode,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// `GET /health` 応答型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub pid: u32,
    #[ts(type = "number")]
    pub uptime_ms: u64,
}

/// `system.ping` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemPingResult {
    pub pong: bool,
    #[ts(type = "number")]
    pub server_time_ms: u64,
}

/// `system.info` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemInfoResult {
    pub app_name: String,
    pub daemon_name: String,
    pub version: String,
    pub pid: u32,
    #[ts(type = "number")]
    pub uptime_ms: u64,
}

/// `system.shutdown` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemShutdownResult {
    pub shutting_down: bool,
}

/// WebSocket サーバー配信イベント。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent {
    Connected {
        server_version: String,
        #[ts(type = "number")]
        current_seq_id: u64,
    },
    Heartbeat {
        #[ts(type = "number")]
        uptime_ms: u64,
    },
}

/// WebSocket サーバー配信封筒型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WsServerEnvelope {
    #[ts(type = "number")]
    pub seq_id: u64,
    #[ts(type = "number")]
    pub timestamp_ms: u64,
    pub event: DaemonEvent,
}

/// デスクトップシェルから WebView へ注入する起動設定契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct NexumBootstrapConfig {
    pub daemon_http_url: String,
    pub daemon_ws_url: String,
    pub auth_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub launched_at_epoch_ms: Option<u64>,
}

/// `<data_dir>/daemon.json` に書き出す稼働情報ファイル契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DaemonRuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub http_url: String,
    pub ws_url: String,
    pub token_path: String,
    pub version: String,
}

/// TypeScript 型定義ファイルを決定論的に生成する。
pub fn render_typescript_definitions() -> String {
    let config = ts_rs::Config::default();
    let decls = [
        ErrorCode::decl(&config),
        JsonRpcRequest::decl(&config),
        JsonRpcError::decl(&config),
        JsonRpcResponse::decl(&config),
        HealthResponse::decl(&config),
        SystemPingResult::decl(&config),
        SystemInfoResult::decl(&config),
        SystemShutdownResult::decl(&config),
        DaemonEvent::decl(&config),
        WsServerEnvelope::decl(&config),
        NexumBootstrapConfig::decl(&config),
        DaemonRuntimeInfo::decl(&config),
    ];

    let mut out = String::new();
    out.push_str("// @generated by `cargo run -p nexum-contracts --bin export-types`\n");
    out.push_str("// 手編集禁止: 変更は `crates/nexum-contracts` で行い再生成してください。\n\n");
    out.push_str(
        "export type JsonValue =\n  | null\n  | boolean\n  | number\n  | string\n  | JsonValue[]\n  | { [key: string]: JsonValue };\n\n",
    );

    for decl in decls {
        let normalized = decl.replace("\r\n", "\n");
        let trimmed = normalized.trim();
        if !trimmed.starts_with("export ") {
            out.push_str("export ");
        }
        out.push_str(trimmed);
        out.push_str("\n\n");
    }

    out.trim_end().to_owned() + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn エラーコードがスネークケースでシリアライズされる() {
        let json = serde_json::to_string(&ErrorCode::MethodNotFound).expect("serialize");
        assert_eq!(json, "\"method_not_found\"");
    }

    #[test]
    fn デーモンイベントがタグ付きでシリアライズされる() {
        let event = DaemonEvent::Connected {
            server_version: "0.1".to_owned(),
            current_seq_id: 1,
        };
        let value = serde_json::to_value(&event).expect("serialize");
        assert_eq!(value["type"], "connected");
        assert_eq!(value["server_version"], "0.1");
        assert_eq!(value["current_seq_id"], 1);
    }

    #[test]
    fn ts定義生成が決定論的かつlf改行のみである() {
        let first = render_typescript_definitions();
        let second = render_typescript_definitions();
        assert_eq!(first, second);
        assert!(!first.contains('\r'));
        assert!(first.contains("export type ErrorCode ="));
        assert!(first.contains("export type JsonRpcRequest ="));
        assert!(first.contains("export type DaemonRuntimeInfo ="));
    }
}

//! `v1.6` 共有契約: プロバイダー接続設定・CLI/認証状態ライブ検出・利用可能モデルカタログ。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::AuthLayer;

/// プロバイダー接続管理関連の JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const PROVIDER_CONNECTIONS_LIST: &str = "provider.connections.list";
    pub const PROVIDER_CONNECTIONS_REFRESH: &str = "provider.connections.refresh";
    pub const PROVIDER_CONNECTIONS_UPDATE: &str = "provider.connections.update";
    pub const PROVIDER_CONNECTIONS_TEST: &str = "provider.connections.test";
}

/// プロバイダー接続の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderConnectionKind {
    /// 定額プラン CLI（ACP / Claude Code CLI）。
    PlanCli,
    /// OS キーリング API キー認証（内蔵ハーネス向け）。
    ApiKey,
    /// クラウド IAM 認証（AWS Bedrock / Google Cloud Vertex AI）。
    CloudIam,
    /// ローカル推論サーバー（Ollama 等）。
    Local,
}

/// プロバイダーの認証・導入状態（平文トークン・メールアドレス等の PII を一切含まない）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderAuthStatus {
    Authenticated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        plan_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        detail: Option<String>,
    },
    Unauthenticated {
        hint: String,
    },
    NotInstalled {
        expected_command: String,
    },
    Disabled,
    Error {
        message: String,
    },
}

/// SQLite に永続化するプロバイダー接続のユーザー設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionConfig {
    pub provider_id: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub home_dir: Option<String>,
    pub usage_access_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub endpoint_override: Option<String>,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// 利用可能モデルカタログの単一モデル記述子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderModelDescriptor {
    pub model_id: String,
    pub display_name: String,
    pub provider_id: String,
    pub driver_id: String,
    pub supports_reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context_window_tokens: Option<u32>,
    pub is_default: bool,
    // モデル一覧の由来（"live_probe" | "driver_catalog" | "preset"）。
    pub source: String,
}

/// UI へ返すプロバイダー接続のライブ検査結果ビュー。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionView {
    pub provider_id: String,
    pub driver_id: String,
    pub kind: ProviderConnectionKind,
    pub auth_layer: AuthLayer,
    pub default_display_name: String,
    pub display_name: String,
    pub enabled: bool,
    pub usable: bool,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub detected_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resolved_binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub binary_path_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub home_dir_env_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub home_dir_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_home_dir: Option<String>,
    pub usage_access_enabled: bool,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub endpoint_override: Option<String>,
    pub auth_status: ProviderAuthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub login_command_hint: Option<String>,
    #[serde(default)]
    pub available_models: Vec<ProviderModelDescriptor>,
    #[ts(type = "number")]
    pub checked_at_ms: u64,
}

/// `provider.connections.list` および `provider.connections.refresh` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionsListResult {
    pub providers: Vec<ProviderConnectionView>,
    #[ts(type = "number")]
    pub checked_at_ms: u64,
}

/// `provider.connections.refresh` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionsRefreshParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub provider_id: Option<String>,
}

/// `provider.connections.update` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionUpdateParams {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_display_name: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_binary_path: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub home_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_home_dir: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub usage_access_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub endpoint_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_endpoint_override: Option<bool>,
}

/// `provider.connections.test` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionTestParams {
    pub provider_id: String,
}

/// `provider.connections.test` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderConnectionTestResult {
    pub provider: ProviderConnectionView,
    pub ok: bool,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_typescript_definitions;

    #[test]
    fn provider_connection_contracts_roundtrip_and_export_ts_without_bigint() {
        assert_eq!(
            rpc_methods::PROVIDER_CONNECTIONS_LIST,
            "provider.connections.list"
        );
        assert_eq!(
            rpc_methods::PROVIDER_CONNECTIONS_REFRESH,
            "provider.connections.refresh"
        );
        assert_eq!(
            rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
            "provider.connections.update"
        );
        assert_eq!(
            rpc_methods::PROVIDER_CONNECTIONS_TEST,
            "provider.connections.test"
        );

        let view = ProviderConnectionView {
            provider_id: "acp:codex".to_owned(),
            driver_id: "acp:codex".to_owned(),
            kind: ProviderConnectionKind::PlanCli,
            auth_layer: AuthLayer::PlanCli,
            default_display_name: "Codex (ACP)".to_owned(),
            display_name: "Codex (ACP)".to_owned(),
            enabled: true,
            usable: true,
            installed: true,
            detected_version: Some("v0.174.0".to_owned()),
            resolved_binary_path: Some("/usr/local/bin/codex-acp".to_owned()),
            default_command: Some("codex-acp".to_owned()),
            binary_path_override: None,
            home_dir_env_name: Some("CODEX_HOME".to_owned()),
            home_dir_override: None,
            default_home_dir: Some("~/.codex".to_owned()),
            usage_access_enabled: true,
            has_api_key: false,
            default_endpoint: None,
            endpoint_override: None,
            auth_status: ProviderAuthStatus::Authenticated {
                plan_label: Some("ChatGPT Plus".to_owned()),
                detail: None,
            },
            login_command_hint: Some("codex login".to_owned()),
            available_models: vec![ProviderModelDescriptor {
                model_id: "gpt-5.4".to_owned(),
                display_name: "GPT-5.4".to_owned(),
                provider_id: "acp:codex".to_owned(),
                driver_id: "acp:codex".to_owned(),
                supports_reasoning: true,
                context_window_tokens: Some(1_047_576),
                is_default: true,
                source: "driver_catalog".to_owned(),
            }],
            checked_at_ms: 1_700_000_000_000,
        };

        let json = serde_json::to_string(&view).expect("serialize ProviderConnectionView");
        let decoded: ProviderConnectionView =
            serde_json::from_str(&json).expect("deserialize ProviderConnectionView");
        assert_eq!(decoded, view);

        let ts = render_typescript_definitions();
        assert!(!ts.contains("bigint"), "TS definitions must not use bigint");
        for name in [
            "ProviderConnectionKind",
            "ProviderAuthStatus",
            "ProviderConnectionConfig",
            "ProviderModelDescriptor",
            "ProviderConnectionView",
            "ProviderConnectionsListResult",
            "ProviderConnectionsRefreshParams",
            "ProviderConnectionUpdateParams",
            "ProviderConnectionTestParams",
            "ProviderConnectionTestResult",
        ] {
            assert!(
                ts.contains(&format!("export type {name} =")),
                "missing TS export for {name}"
            );
        }
        assert!(ts.contains("\"provider_connections_changed\""));
    }
}

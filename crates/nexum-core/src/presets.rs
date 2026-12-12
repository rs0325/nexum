//! フォーク境界 #2: `presets/drivers/external-agents.toml` の宣言的ローダ。

use nexum_contracts::AuthLayer;
use serde::{Deserialize, Serialize};

const EXTERNAL_AGENTS_TOML: &str = include_str!("../../../presets/drivers/external-agents.toml");

/// 外部エージェント CLI との通信プロトコル種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverProtocol {
    Acp,
    ClaudeCli,
}

/// 外部エージェントプリセット定義。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentPreset {
    pub id: String,
    pub display_name: String,
    pub protocol: DriverProtocol,
    pub auth_layer: AuthLayer,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub supports_native_resume: bool,
    #[serde(default)]
    pub supports_fork_session: bool,
}

#[derive(Debug, Deserialize)]
struct ExternalAgentsFile {
    drivers: Vec<ExternalAgentPreset>,
}

/// 埋め込み済み `presets/drivers/external-agents.toml` を読み込む。
pub fn load_builtin_external_agents() -> Vec<ExternalAgentPreset> {
    parse_external_agents_toml(EXTERNAL_AGENTS_TOML)
        .expect("presets/drivers/external-agents.toml must be valid TOML")
}

/// 任意の外部エージェント定義 TOML を解析する（設定上書き用）。
pub fn parse_external_agents_toml(raw: &str) -> Result<Vec<ExternalAgentPreset>, toml::de::Error> {
    let parsed: ExternalAgentsFile = toml::from_str(raw)?;
    Ok(parsed.drivers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 組み込み外部エージェントプリセットが全5件読み込める() {
        let presets = load_builtin_external_agents();
        assert_eq!(presets.len(), 5);

        let ids: Vec<&str> = presets.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "acp:codex",
                "acp:gemini",
                "acp:opencode",
                "acp:agy",
                "claude-cli"
            ]
        );

        for preset in &presets {
            assert_eq!(preset.auth_layer, AuthLayer::PlanCli);
            assert!(!preset.command.is_empty());
        }

        let codex = presets.iter().find(|p| p.id == "acp:codex").unwrap();
        assert_eq!(codex.protocol, DriverProtocol::Acp);
        assert_eq!(codex.command, "codex-acp");
        assert!(codex.args.is_empty());

        let claude = presets.iter().find(|p| p.id == "claude-cli").unwrap();
        assert_eq!(claude.protocol, DriverProtocol::ClaudeCli);
        assert_eq!(claude.command, "claude");
        assert!(claude.supports_fork_session);
        assert!(claude.args.contains(&"stream-json".to_owned()));
    }
}

//! フォーク境界 #2: `presets/` 配下の宣言的プリセットローダ。
//!
//! 外部エージェント CLI 定義・標準 LLM プロバイダ定義・標準内蔵ハーネス定義・
//! および標準プロンプトテンプレートを `include_str!` でバイナリ単体同梱する。

use nexum_contracts::{AuthLayer, HarnessConfig, ProviderPresetDescriptor};
use serde::{Deserialize, Serialize};

const EXTERNAL_AGENTS_TOML: &str = include_str!("../../../presets/drivers/external-agents.toml");
const PROVIDERS_DEFAULT_TOML: &str = include_str!("../../../presets/providers/default.toml");
const HARNESS_DEFAULT_TOML: &str = include_str!("../../../presets/harnesses/default.toml");
const HARNESS_BASE_PROMPT_MD: &str = include_str!("../../../presets/harnesses/prompts/base.md");
const HARNESS_COMPACTION_PROMPT_MD: &str =
    include_str!("../../../presets/harnesses/prompts/compaction.md");

/// 外部エージェント CLI との通信プロトコル種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverProtocol {
    Acp,
    ClaudeCli,
    CodexAppServer,
}

/// 外部エージェント専用モデルカタログのプリセット定義。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentModelPreset {
    pub model_id: String,
    pub display_name: String,
    #[serde(default)]
    pub supports_reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u32>,
    #[serde(default)]
    pub is_default: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_dir_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_home_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_fallback_command: Option<String>,
    /// ネイティブ CLI セルフアップデート用サブコマンド引数（例: `["update"]` / `["upgrade"]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_args: Option<Vec<String>>,
    /// 最新版チェックおよび許可リスト済み `npm install -g <pkg>@latest` 用公式 npm パッケージ名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npm_package: Option<String>,
    /// `version_fallback_command` 利用時の最新版チェック用公式 npm パッケージ名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_npm_package: Option<String>,
    /// 読み取り専用 CLI サブコマンドでライブモデル一覧を取得する際の引数（例: `["models"]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_args: Option<Vec<String>>,
    #[serde(default)]
    pub models: Vec<ExternalAgentModelPreset>,
}

#[derive(Debug, Deserialize)]
struct ExternalAgentsFile {
    drivers: Vec<ExternalAgentPreset>,
}

#[derive(Debug, Deserialize)]
struct ProvidersFile {
    providers: Vec<ProviderPresetDescriptor>,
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

/// 埋め込み済み `presets/providers/default.toml` を読み込む。
pub fn load_builtin_providers() -> Vec<ProviderPresetDescriptor> {
    parse_providers_toml(PROVIDERS_DEFAULT_TOML)
        .expect("presets/providers/default.toml must be valid TOML")
}

/// 任意のプロバイダ定義 TOML を解析する。
pub fn parse_providers_toml(raw: &str) -> Result<Vec<ProviderPresetDescriptor>, toml::de::Error> {
    let parsed: ProvidersFile = toml::from_str(raw)?;
    Ok(parsed.providers)
}

/// 埋め込み済み `presets/harnesses/default.toml` の生 TOML 文字列を返す。
pub fn builtin_default_harness_toml() -> &'static str {
    HARNESS_DEFAULT_TOML
}

/// 埋め込み済み `presets/harnesses/default.toml` を `HarnessConfig` として読み込む。
pub fn load_builtin_default_harness() -> HarnessConfig {
    parse_harness_toml(HARNESS_DEFAULT_TOML)
        .expect("presets/harnesses/default.toml must be valid HarnessConfig TOML")
}

/// 任意のハーネス定義 TOML を解析する。
pub fn parse_harness_toml(raw: &str) -> Result<HarnessConfig, toml::de::Error> {
    toml::from_str(raw)
}

/// 埋め込み済み標準ベースプロンプト (`presets/harnesses/prompts/base.md`) を返す。
pub fn builtin_base_prompt() -> &'static str {
    HARNESS_BASE_PROMPT_MD
}

/// 埋め込み済み標準コンパクション要約プロンプト (`presets/harnesses/prompts/compaction.md`) を返す。
pub fn builtin_compaction_prompt() -> &'static str {
    HARNESS_COMPACTION_PROMPT_MD
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::brand::BrandConfig;

    use super::*;

    const UPSTREAM_BUNDLE_ID: &str = "dev.nexum.desktop";

    fn is_upstream_brand() -> bool {
        BrandConfig::load().bundle_identifier == UPSTREAM_BUNDLE_ID
    }

    // --- 全フォーク共通の構造不変条件テスト ---

    #[test]
    fn 組み込み外部エージェントプリセットの構造不変条件を満たす() {
        let presets = load_builtin_external_agents();
        assert!(!presets.is_empty());

        let mut seen = HashSet::new();
        for preset in &presets {
            assert!(!preset.id.trim().is_empty());
            assert!(
                seen.insert(preset.id.as_str()),
                "duplicate external agent preset id: {}",
                preset.id
            );
            assert!(!preset.display_name.trim().is_empty());
            assert_eq!(preset.auth_layer, AuthLayer::PlanCli);
            assert!(!preset.command.trim().is_empty());
        }
    }

    #[test]
    fn 組み込みプロバイダプリセットの構造不変条件を満たす() {
        let providers = load_builtin_providers();
        assert!(!providers.is_empty());

        let mut seen = HashSet::new();
        for provider in &providers {
            assert!(!provider.provider_id.trim().is_empty());
            assert!(
                seen.insert(provider.provider_id.as_str()),
                "duplicate provider_id: {}",
                provider.provider_id
            );
            assert!(!provider.display_name.trim().is_empty());
            assert!(!provider.models.is_empty());
            for model in &provider.models {
                assert!(!model.model_id.trim().is_empty());
                assert!(!model.display_name.trim().is_empty());
                assert!(model.context_window_tokens > 0);
            }
        }
    }

    #[test]
    fn 組み込み標準ハーネスと標準プロンプトの構造不変条件を満たす() {
        let harness = load_builtin_default_harness();
        assert!(harness.schema_version >= 1);
        assert!(!harness.name.trim().is_empty());
        assert!(!harness.display_name.trim().is_empty());
        assert!(!harness.tools.builtin.is_empty());
        assert!(!harness.policy.rules.is_empty());
        assert!(!harness.models.primary.provider_id.trim().is_empty());
        assert!(!harness.models.primary.model_id.trim().is_empty());

        assert!(!builtin_base_prompt().trim().is_empty());
        assert!(!builtin_compaction_prompt().trim().is_empty());
    }

    #[test]
    fn 組み込み標準ハーネスtomlのラウンドトリップが一致する() {
        let original = parse_harness_toml(builtin_default_harness_toml())
            .expect("parse builtin default harness toml");
        let serialized = toml::to_string_pretty(&original).expect("serialize harness to toml");
        let reparsed = parse_harness_toml(&serialized).expect("reparse serialized harness toml");
        assert_eq!(reparsed, original);
    }

    // --- 上流標準カタログ厳密一致テスト（フォーク差し替え時はスキップ） ---

    #[test]
    fn 上流標準外部エージェントプリセット5件が仕様通り読み込める() {
        if !is_upstream_brand() {
            return;
        }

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

        let codex = presets.iter().find(|p| p.id == "acp:codex").unwrap();
        assert_eq!(codex.display_name, "Codex");
        assert_eq!(codex.protocol, DriverProtocol::CodexAppServer);
        assert_eq!(codex.command, "codex");
        assert_eq!(codex.args, vec!["app-server".to_owned()]);
        assert_eq!(codex.home_dir_env.as_deref(), Some("CODEX_HOME"));
        assert_eq!(codex.default_home_dir.as_deref(), Some("~/.codex"));
        assert_eq!(codex.login_hint.as_deref(), Some("codex login"));
        assert_eq!(codex.version_fallback_command, None);
        assert_eq!(codex.update_args, None);
        assert_eq!(codex.npm_package.as_deref(), Some("@openai/codex"));
        assert_eq!(codex.version_npm_package, None);
        assert_eq!(codex.models_args, None);
        assert!(
            codex
                .models
                .iter()
                .any(|m| m.model_id == "gpt-5.4" && m.is_default)
        );

        let gemini = presets.iter().find(|p| p.id == "acp:gemini").unwrap();
        assert_eq!(gemini.npm_package.as_deref(), Some("@google/gemini-cli"));
        assert_eq!(gemini.update_args, None);
        assert_eq!(gemini.models_args, None);

        let opencode = presets.iter().find(|p| p.id == "acp:opencode").unwrap();
        assert_eq!(
            opencode.update_args.as_deref(),
            Some(&["upgrade".to_owned()][..])
        );
        assert_eq!(
            opencode.models_args.as_deref(),
            Some(&["models".to_owned()][..])
        );

        let agy = presets.iter().find(|p| p.id == "acp:agy").unwrap();
        assert_eq!(agy.protocol, DriverProtocol::Acp);
        assert_eq!(agy.command, "agy");
        assert_eq!(agy.args, vec!["acp".to_owned()]);
        assert_eq!(agy.update_args.as_deref(), Some(&["update".to_owned()][..]));
        assert_eq!(agy.models_args.as_deref(), Some(&["models".to_owned()][..]));

        let claude = presets.iter().find(|p| p.id == "claude-cli").unwrap();
        assert_eq!(claude.protocol, DriverProtocol::ClaudeCli);
        assert_eq!(claude.command, "claude");
        assert!(claude.supports_fork_session);
        assert!(claude.args.contains(&"stream-json".to_owned()));
        assert_eq!(claude.home_dir_env.as_deref(), Some("CLAUDE_CONFIG_DIR"));
        assert_eq!(claude.default_home_dir.as_deref(), Some("~/.claude"));
        assert_eq!(claude.login_hint.as_deref(), Some("claude auth login"));
        assert_eq!(
            claude.update_args.as_deref(),
            Some(&["update".to_owned()][..])
        );
        assert_eq!(
            claude.npm_package.as_deref(),
            Some("@anthropic-ai/claude-code")
        );
        assert_eq!(claude.models_args, None);
        assert!(
            claude
                .models
                .iter()
                .any(|m| m.model_id == "claude-sonnet-4-6" && m.is_default)
        );
    }

    #[test]
    fn 上流標準プロバイダプリセット8件が仕様通り読み込める() {
        if !is_upstream_brand() {
            return;
        }

        let providers = load_builtin_providers();
        assert_eq!(providers.len(), 8);

        let seen: HashSet<&str> = providers.iter().map(|p| p.provider_id.as_str()).collect();
        let expected = [
            "openai",
            "anthropic",
            "gemini",
            "openrouter",
            "ollama",
            "bedrock",
            "vertex",
            "openai-compatible",
        ];
        for id in expected {
            assert!(seen.contains(id), "missing expected provider: {id}");
        }
    }

    #[test]
    fn 上流標準ハーネスカタログが仕様通り読み込める() {
        if !is_upstream_brand() {
            return;
        }

        let harness = load_builtin_default_harness();
        assert_eq!(harness.schema_version, 1);
        assert_eq!(harness.name, "default");
        assert!(harness.prompt.autoload_agents_md);
        assert!(harness.prompt.roles.contains_key("architect"));
        assert!(harness.prompt.roles.contains_key("implementer"));
        assert_eq!(harness.models.primary.provider_id, "openai");
        let wf = harness.workflow.expect("default harness includes workflow");
        assert_eq!(wf.id, "standard_pipeline");
        assert_eq!(wf.stages.len(), 5);
    }

    #[test]
    fn 最小構成のexternal_agents_tomlでも後方互換で読み込める() {
        let minimal = r#"
[[drivers]]
id = "acp:minimal"
display_name = "Minimal ACP"
protocol = "acp"
auth_layer = "plan_cli"
command = "minimal-acp"
"#;
        let parsed = parse_external_agents_toml(minimal).expect("minimal toml must parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].update_args, None);
        assert_eq!(parsed[0].npm_package, None);
        assert_eq!(parsed[0].version_npm_package, None);
        assert_eq!(parsed[0].models_args, None);
    }
}

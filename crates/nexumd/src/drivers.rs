//! 外部エージェントおよび注入ドライバーのレジストリ。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use nexum_contracts::{DriverDescriptor, ProviderConnectionConfig};
use nexum_core::driver::AgentDriver;
use nexum_core::presets::{DriverProtocol, load_builtin_external_agents};
use nexum_drivers::DriverRuntimeOverride;
use nexum_drivers::acp::AcpDriver;
use nexum_drivers::claude::ClaudeCliDriver;
use nexum_drivers::codex_app_server::CodexAppServerDriver;

#[derive(Clone)]
enum OverrideTarget {
    Acp(Arc<AcpDriver>),
    Claude(Arc<ClaudeCliDriver>),
    CodexAppServer(Arc<CodexAppServerDriver>),
}

#[derive(Clone)]
struct RegisteredDriver {
    driver: Arc<dyn AgentDriver>,
    override_target: Option<OverrideTarget>,
    default_home_dir_env: Option<String>,
}

/// 登録済み `AgentDriver` を挿入順で保持するレジストリ。
#[derive(Clone, Default)]
pub struct DriverRegistry {
    drivers: Vec<RegisteredDriver>,
    overrides: Arc<RwLock<HashMap<String, DriverRuntimeOverride>>>,
}

impl DriverRegistry {
    /// `presets/drivers/external-agents.toml` の全プリセットと追加ドライバーから構築する。
    pub fn with_builtin_and_extra(extra_drivers: Vec<Arc<dyn AgentDriver>>) -> Self {
        let mut registry = Self {
            drivers: Vec::new(),
            overrides: Arc::new(RwLock::new(HashMap::new())),
        };

        for preset in load_builtin_external_agents() {
            let default_home_dir_env = preset.home_dir_env.clone();
            match preset.protocol {
                DriverProtocol::Acp => {
                    let concrete = Arc::new(AcpDriver::from_preset(preset));
                    let driver: Arc<dyn AgentDriver> = concrete.clone();
                    registry.register_entry(RegisteredDriver {
                        driver,
                        override_target: Some(OverrideTarget::Acp(concrete)),
                        default_home_dir_env,
                    });
                }
                DriverProtocol::ClaudeCli => {
                    let concrete = Arc::new(ClaudeCliDriver::from_preset(preset));
                    let driver: Arc<dyn AgentDriver> = concrete.clone();
                    registry.register_entry(RegisteredDriver {
                        driver,
                        override_target: Some(OverrideTarget::Claude(concrete)),
                        default_home_dir_env,
                    });
                }
                DriverProtocol::CodexAppServer => {
                    let concrete = Arc::new(CodexAppServerDriver::from_preset(preset));
                    let driver: Arc<dyn AgentDriver> = concrete.clone();
                    registry.register_entry(RegisteredDriver {
                        driver,
                        override_target: Some(OverrideTarget::CodexAppServer(concrete)),
                        default_home_dir_env,
                    });
                }
            }
        }

        for driver in extra_drivers {
            registry.register(driver);
        }

        registry
    }

    fn register_entry(&mut self, entry: RegisteredDriver) {
        if let Some(slot) = self
            .drivers
            .iter_mut()
            .find(|existing| existing.driver.driver_id() == entry.driver.driver_id())
        {
            *slot = entry;
        } else {
            self.drivers.push(entry);
        }
    }

    /// ドライバーを登録する（同一 ID が既に存在する場合は置き換える）。
    pub fn register(&mut self, driver: Arc<dyn AgentDriver>) {
        self.register_entry(RegisteredDriver {
            driver,
            override_target: None,
            default_home_dir_env: None,
        });
    }

    /// 指定 ID のドライバーを取得する。
    pub fn get(&self, driver_id: &str) -> Option<Arc<dyn AgentDriver>> {
        self.drivers
            .iter()
            .find(|entry| entry.driver.driver_id() == driver_id)
            .map(|entry| Arc::clone(&entry.driver))
    }

    /// 指定 ID のドライバーが登録済みかどうかを返す。
    pub fn contains(&self, driver_id: &str) -> bool {
        self.drivers
            .iter()
            .any(|entry| entry.driver.driver_id() == driver_id)
    }

    /// プロバイダー接続設定を該当ドライバーへスレッドセーフに反映する。
    pub fn apply_provider_override(&self, config: &ProviderConnectionConfig) {
        let matched = self
            .drivers
            .iter()
            .find(|entry| entry.driver.driver_id() == config.provider_id);

        let override_cfg = DriverRuntimeOverride {
            enabled: config.enabled,
            display_name: config.display_name.clone(),
            binary_path: config.binary_path.clone(),
            home_dir_env: matched.and_then(|entry| entry.default_home_dir_env.clone()),
            home_dir: config.home_dir.clone(),
        };

        if let Some(entry) = matched
            && let Some(target) = &entry.override_target
        {
            match target {
                OverrideTarget::Acp(acp) => acp.apply_runtime_override(override_cfg.clone()),
                OverrideTarget::Claude(claude) => {
                    claude.apply_runtime_override(override_cfg.clone())
                }
                OverrideTarget::CodexAppServer(codex) => {
                    codex.apply_runtime_override(override_cfg.clone())
                }
            }
        }

        if let Ok(mut guard) = self.overrides.write() {
            guard.insert(config.provider_id.clone(), override_cfg);
        }
    }

    /// 指定ドライバーが現在有効かどうかを返す（未設定の既定値は `true`）。
    pub fn is_enabled(&self, driver_id: &str) -> bool {
        self.overrides
            .read()
            .ok()
            .and_then(|guard| guard.get(driver_id).map(|ov| ov.enabled))
            .unwrap_or(true)
    }

    /// 指定ドライバーに現在適用中の実行時上書き設定を取得する（デタッチワーカー伝播用）。
    pub fn get_override(&self, driver_id: &str) -> Option<DriverRuntimeOverride> {
        self.overrides
            .read()
            .ok()
            .and_then(|guard| guard.get(driver_id).cloned())
    }

    /// 指定ドライバーの現在の表示名（カスタム `display_name` 上書き優先）を返す。
    pub fn display_name(&self, driver_id: &str) -> Option<String> {
        let custom = self
            .overrides
            .read()
            .ok()
            .and_then(|guard| guard.get(driver_id).and_then(|ov| ov.display_name.clone()));
        if custom.is_some() {
            return custom;
        }
        self.drivers
            .iter()
            .find(|entry| entry.driver.driver_id() == driver_id)
            .map(|entry| entry.driver.display_name().to_owned())
    }

    /// 全登録ドライバーの記述子とローカル利用可否一覧を返す。
    pub async fn list_descriptors(&self) -> Vec<DriverDescriptor> {
        let overrides_snapshot = self
            .overrides
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default();

        let mut descriptors = Vec::with_capacity(self.drivers.len());
        for entry in &self.drivers {
            let driver_id = entry.driver.driver_id();
            let availability = entry.driver.check_availability().await;
            let display_name = overrides_snapshot
                .get(driver_id)
                .and_then(|ov| ov.display_name.clone())
                .unwrap_or_else(|| entry.driver.display_name().to_owned());
            descriptors.push(DriverDescriptor {
                driver_id: driver_id.to_owned(),
                display_name,
                capabilities: entry.driver.capabilities(),
                availability,
            });
        }
        descriptors
    }
}

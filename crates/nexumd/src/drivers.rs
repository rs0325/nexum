//! 外部エージェントおよび注入ドライバーのレジストリ。

use std::sync::Arc;

use nexum_contracts::DriverDescriptor;
use nexum_core::driver::AgentDriver;
use nexum_core::presets::{DriverProtocol, load_builtin_external_agents};
use nexum_drivers::acp::AcpDriver;
use nexum_drivers::claude::ClaudeCliDriver;

/// 登録済み `AgentDriver` を挿入順で保持するレジストリ。
#[derive(Clone, Default)]
pub struct DriverRegistry {
    drivers: Vec<Arc<dyn AgentDriver>>,
}

impl DriverRegistry {
    /// `presets/drivers/external-agents.toml` の全プリセットと追加ドライバーから構築する。
    pub fn with_builtin_and_extra(extra_drivers: Vec<Arc<dyn AgentDriver>>) -> Self {
        let mut registry = Self {
            drivers: Vec::new(),
        };

        for preset in load_builtin_external_agents() {
            let driver: Arc<dyn AgentDriver> = match preset.protocol {
                DriverProtocol::Acp => Arc::new(AcpDriver::from_preset(preset)),
                DriverProtocol::ClaudeCli => Arc::new(ClaudeCliDriver::from_preset(preset)),
            };
            registry.register(driver);
        }

        for driver in extra_drivers {
            registry.register(driver);
        }

        registry
    }

    /// ドライバーを登録する（同一 ID が既に存在する場合は置き換える）。
    pub fn register(&mut self, driver: Arc<dyn AgentDriver>) {
        if let Some(slot) = self
            .drivers
            .iter_mut()
            .find(|existing| existing.driver_id() == driver.driver_id())
        {
            *slot = driver;
        } else {
            self.drivers.push(driver);
        }
    }

    /// 指定 ID のドライバーを取得する。
    pub fn get(&self, driver_id: &str) -> Option<Arc<dyn AgentDriver>> {
        self.drivers
            .iter()
            .find(|driver| driver.driver_id() == driver_id)
            .cloned()
    }

    /// 指定 ID のドライバーが登録済みかどうかを返す。
    pub fn contains(&self, driver_id: &str) -> bool {
        self.drivers
            .iter()
            .any(|driver| driver.driver_id() == driver_id)
    }

    /// 全登録ドライバーの記述子とローカル利用可否一覧を返す。
    pub async fn list_descriptors(&self) -> Vec<DriverDescriptor> {
        let mut descriptors = Vec::with_capacity(self.drivers.len());
        for driver in &self.drivers {
            let availability = driver.check_availability().await;
            descriptors.push(DriverDescriptor {
                driver_id: driver.driver_id().to_owned(),
                display_name: driver.display_name().to_owned(),
                capabilities: driver.capabilities(),
                availability,
            });
        }
        descriptors
    }
}

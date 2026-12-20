//! Nexum フォーク境界 #3: 追加 Driver / Cloud Connector / Importer の登録点。
//!
//! コア層へフォーク固有の分岐をハードコードせず、本クレートの `registry` モジュールから
//! 追加拡張を登録する。

pub mod registry;

/// 追加クラウド接続プリセット拡張型（フォーク境界 #3）。
pub type CloudConnectorExtension = nexum_contracts::CloudPresetDescriptor;

pub use registry::{extra_cloud_connectors, extra_drivers, extra_importers};

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use nexum_contracts::{CloudPresetDescriptor, ImportSourceKind};
    use nexum_core::brand::BrandConfig;
    use nexum_core::driver::{
        AgentDriver, AuthLayer, BoxFuture, DriverAvailability, DriverCapabilities, DriverError,
        DriverEventSender, DriverTurnInput, LiveSession, SessionStartSpec,
    };
    use nexum_core::importer::{
        DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
    };

    use super::*;

    #[test]
    fn 上流既定ブランドでは拡張登録フックが空を返す() {
        if BrandConfig::load().bundle_identifier == "dev.nexum.desktop" {
            assert!(extra_drivers().is_empty());
            assert!(extra_cloud_connectors().is_empty());
            assert!(extra_importers().is_empty());
        }
    }

    #[test]
    fn 拡張点3系統の公開シグネチャと構造不変条件を満たす() {
        let drivers: Vec<Arc<dyn AgentDriver>> = extra_drivers();
        let mut driver_ids = HashSet::new();
        for driver in &drivers {
            assert!(!driver.driver_id().trim().is_empty());
            assert!(!driver.display_name().trim().is_empty());
            assert!(
                driver_ids.insert(driver.driver_id().to_owned()),
                "duplicate extra driver_id"
            );
        }

        let clouds: Vec<CloudConnectorExtension> = extra_cloud_connectors();
        let mut cloud_ids = HashSet::new();
        for cloud in &clouds {
            assert!(!cloud.preset_id.trim().is_empty());
            assert!(
                cloud_ids.insert(cloud.preset_id.clone()),
                "duplicate extra cloud preset_id"
            );
        }

        let importers: Vec<Arc<dyn SessionImporter>> = extra_importers();
        let mut importer_kinds = HashSet::new();
        for importer in &importers {
            assert!(
                importer_kinds.insert(importer.source_kind()),
                "duplicate extra importer source_kind"
            );
        }
    }

    #[test]
    fn 追加依存なしで3拡張点すべてを実装できる() {
        struct DummyLiveSession;

        impl LiveSession for DummyLiveSession {
            fn external_session_id(&self) -> Option<String> {
                None
            }

            fn send_turn<'a>(
                &'a self,
                _input: DriverTurnInput,
            ) -> BoxFuture<'a, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }

            fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }

            fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct DummyDriver;

        impl AgentDriver for DummyDriver {
            fn driver_id(&self) -> &str {
                "dummy-fork-driver"
            }

            fn display_name(&self) -> &str {
                "Dummy Fork Driver"
            }

            fn capabilities(&self) -> DriverCapabilities {
                DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: AuthLayer::ApiKeyOrIam,
                    supports_mid_turn_steer: false,
                }
            }

            fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
                Box::pin(async {
                    DriverAvailability {
                        available: true,
                        resolved_command: None,
                        reason: None,
                    }
                })
            }

            fn start_session<'a>(
                &'a self,
                _spec: SessionStartSpec,
                _event_tx: DriverEventSender,
            ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
                Box::pin(async { Ok(Arc::new(DummyLiveSession) as Arc<dyn LiveSession>) })
            }
        }

        struct DummyImporter;

        impl SessionImporter for DummyImporter {
            fn source_kind(&self) -> ImportSourceKind {
                ImportSourceKind::Codex
            }

            fn display_name(&self) -> &'static str {
                "Dummy Importer"
            }

            fn default_native_driver_id(&self) -> Option<&'static str> {
                None
            }

            fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
                Vec::new()
            }

            fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
                Err(ImportError::UnsupportedFormat("dummy".to_owned()))
            }
        }

        let driver: Arc<dyn AgentDriver> = Arc::new(DummyDriver);
        let cloud: CloudConnectorExtension = CloudPresetDescriptor {
            preset_id: "dummy-cloud".to_owned(),
            display_name: "Dummy Cloud".to_owned(),
            description: "Dummy fork cloud connector".to_owned(),
            auth_layer: AuthLayer::ApiKeyOrIam,
            required_binaries: Vec::new(),
            available: true,
            missing_binaries: Vec::new(),
            profiles: Vec::new(),
            unsupported_notice_i18n_key: None,
        };
        let importer: Arc<dyn SessionImporter> = Arc::new(DummyImporter);

        assert_eq!(driver.driver_id(), "dummy-fork-driver");
        assert_eq!(cloud.preset_id, "dummy-cloud");
        assert_eq!(importer.display_name(), "Dummy Importer");
    }
}

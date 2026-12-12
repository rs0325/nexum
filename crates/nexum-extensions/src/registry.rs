//! フォーク固有の拡張登録フック（既定実装は空）。

use std::sync::Arc;

use nexum_contracts::CloudPresetDescriptor;
use nexum_core::driver::AgentDriver;
use nexum_core::importer::SessionImporter;

/// 追加エージェントドライバーを返す拡張登録フック（既定は空）。
pub fn extra_drivers() -> Vec<Arc<dyn AgentDriver>> {
    Vec::new()
}

/// 追加クラウド接続プリセット記述子を返す拡張登録フック（既定は空）。
pub fn extra_cloud_connectors() -> Vec<CloudPresetDescriptor> {
    Vec::new()
}

/// 追加セッションインポーターを返す拡張登録フック（既定は空）。
pub fn extra_importers() -> Vec<Arc<dyn SessionImporter>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 既定の拡張登録フックは空を返す() {
        assert!(extra_drivers().is_empty());
        assert!(extra_cloud_connectors().is_empty());
        assert!(extra_importers().is_empty());
    }
}

//! Antigravity (AGY) セッションインポーター骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

/// Antigravity ネイティブ再開ドライバー ID。
pub const ANTIGRAVITY_NATIVE_DRIVER_ID: &str = "acp:agy";

/// Antigravity (AGY) 会話ログ用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct AntigravityImporter;

impl SessionImporter for AntigravityImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Antigravity
    }

    fn display_name(&self) -> &'static str {
        "Antigravity (AGY)"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        Some(ANTIGRAVITY_NATIVE_DRIVER_ID)
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat(
            "antigravity importer is not yet implemented".to_owned(),
        ))
    }
}

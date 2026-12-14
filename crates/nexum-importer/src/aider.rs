//! Aider セッションインポーター骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

/// Aider Markdown 履歴（`.aider.chat.history.md`）用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct AiderImporter;

impl SessionImporter for AiderImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Aider
    }

    fn display_name(&self) -> &'static str {
        "Aider"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat(
            "aider importer is not yet implemented".to_owned(),
        ))
    }
}

//! Continue セッションインポーター骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

/// Continue 会話履歴用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct ContinueDevImporter;

impl SessionImporter for ContinueDevImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::ContinueDev
    }

    fn display_name(&self) -> &'static str {
        "Continue"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat(
            "continue_dev importer is not yet implemented".to_owned(),
        ))
    }
}

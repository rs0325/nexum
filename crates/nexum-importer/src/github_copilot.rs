//! GitHub Copilot Chat セッションインポーター骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

/// GitHub Copilot Chat 会話履歴用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct GithubCopilotImporter;

impl SessionImporter for GithubCopilotImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::GithubCopilot
    }

    fn display_name(&self) -> &'static str {
        "GitHub Copilot Chat"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat(
            "github_copilot importer is not yet implemented".to_owned(),
        ))
    }
}

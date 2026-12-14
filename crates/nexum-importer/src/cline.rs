//! Cline (`saoudrizwan.claude-dev` / `~/.cline/data/tasks`) 読み取り専用セッションインポーター。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, SessionImporter,
};

use crate::cline_family::{
    discover_cline_family_candidates, discover_cline_family_tasks, parse_cline_family_task,
};

/// Cline タスク履歴用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct ClineImporter;

impl SessionImporter for ClineImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Cline
    }

    fn display_name(&self) -> &'static str {
        "Cline"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        discover_cline_family_tasks(ImportSourceKind::Cline, search_roots)
    }

    fn discover_candidates(&self, ctx: &DiscoverContext) -> Vec<DiscoveredSessionCandidate> {
        discover_cline_family_candidates(ImportSourceKind::Cline, ctx)
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        parse_cline_family_task(ImportSourceKind::Cline, path)
    }
}

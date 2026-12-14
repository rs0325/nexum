//! Cursor セッションインポーター骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

/// Cursor 会話履歴（`state.vscdb`）用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct CursorImporter;

impl SessionImporter for CursorImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Cursor
    }

    fn display_name(&self) -> &'static str {
        "Cursor"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat(
            "cursor importer is not yet implemented".to_owned(),
        ))
    }
}

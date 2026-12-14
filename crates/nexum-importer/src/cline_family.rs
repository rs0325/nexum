//! Cline / Roo Code 共通タスク履歴パーサ骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{DiscoveredSourceFile, ImportError, ImportedConversation};

/// Cline 系拡張機能タスクディレクトリ探索の共通補助。
pub fn discover_cline_family_tasks(
    _source_kind: ImportSourceKind,
    _search_roots: &[PathBuf],
) -> Vec<DiscoveredSourceFile> {
    Vec::new()
}

/// Cline 系拡張機能タスクファイル解析の共通補助。
pub fn parse_cline_family_task(
    source_kind: ImportSourceKind,
    _path: &Path,
) -> Result<ImportedConversation, ImportError> {
    Err(ImportError::UnsupportedFormat(format!(
        "{} importer is not yet implemented",
        source_kind.as_str()
    )))
}

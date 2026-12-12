#![forbid(unsafe_code)]
//! 外部エージェント会話ログの読み取り専用セッションインポーター基盤。
//!
//! Wave 1 では `ImporterRegistry` の骨格とフォーク境界 #3 (`nexum-extensions::extra_importers`)
//! の統合点のみを配置し、5 ソース実アダプターは Wave 2 で本クレートに実装する。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

/// バイト列の SHA-256 ダイジェストを小文字 16 進文字列で返す。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 指定ディレクトリ配下の通常ファイルを読み取り専用で列挙する（最大深度制限付き）。
pub fn walk_regular_files(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .collect()
}

/// 登録済みセッションインポーター群を管理するレジストリ。
#[derive(Default)]
pub struct ImporterRegistry {
    importers: HashMap<ImportSourceKind, Arc<dyn SessionImporter>>,
}

impl ImporterRegistry {
    /// 空のレジストリを作成する。
    pub fn new() -> Self {
        Self::default()
    }

    /// 内蔵インポーターおよびフォーク境界 #3 拡張インポーターを登録したレジストリを構築する。
    pub fn with_builtin_and_extensions() -> Self {
        let mut registry = Self::new();
        for importer in nexum_extensions::extra_importers() {
            registry.register(importer);
        }
        registry
    }

    /// インポーターを登録する（同一 `ImportSourceKind` は後勝ちで上書き）。
    pub fn register(&mut self, importer: Arc<dyn SessionImporter>) {
        self.importers.insert(importer.source_kind(), importer);
    }

    /// ソース種別に対応するインポーターを取得する。
    pub fn get(&self, kind: ImportSourceKind) -> Option<&Arc<dyn SessionImporter>> {
        self.importers.get(&kind)
    }

    /// 登録済みインポーター数を返す。
    pub fn len(&self) -> usize {
        self.importers.len()
    }

    /// レジストリが空かどうかを返す。
    pub fn is_empty(&self) -> bool {
        self.importers.is_empty()
    }

    /// 指定されたソース種別群（省略時は登録済み全種別）に対して候補ファイルを探索する。
    pub fn discover(
        &self,
        source_kinds: Option<&[ImportSourceKind]>,
        search_roots: &[PathBuf],
    ) -> Vec<DiscoveredSourceFile> {
        let mut results = Vec::new();
        for (kind, importer) in &self.importers {
            if let Some(filter) = source_kinds
                && !filter.contains(kind)
            {
                continue;
            }
            results.extend(importer.discover(search_roots));
        }
        results
    }

    /// 指定ソース種別・パスを読み取り専用でパースする。
    pub fn parse_file(
        &self,
        kind: ImportSourceKind,
        path: &Path,
    ) -> Result<ImportedConversation, ImportError> {
        let importer = self.importers.get(&kind).ok_or_else(|| {
            ImportError::UnsupportedFormat(format!(
                "no importer registered for source kind '{}'",
                kind.as_str()
            ))
        })?;
        importer.parse_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 骨格レジストリが拡張フック統合で初期化でき未登録ソースを拒否する() {
        let registry = ImporterRegistry::with_builtin_and_extensions();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        assert!(registry.discover(None, &[]).is_empty());

        let err = registry
            .parse_file(ImportSourceKind::Codex, Path::new("sample.jsonl"))
            .expect_err("unregistered importer must return error");
        assert!(matches!(err, ImportError::UnsupportedFormat(_)));
    }
}

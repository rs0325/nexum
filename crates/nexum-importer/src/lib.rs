#![forbid(unsafe_code)]
//! 外部エージェント会話ログの読み取り専用セッションインポーター基盤。
//!
//! 5 ソース（Codex / Gemini CLI / OpenCode / Claude Code / T3 Code エクスポート）と
//! フォーク境界 #3 (`nexum-extensions::extra_importers`) を統合管理する。

pub mod claude_code;
pub mod codex;
pub mod common;
pub mod gemini_cli;
pub mod opencode;
pub mod t3_code;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexum_contracts::{ImportMessagePreview, ImportPreviewResult, ImportSourceKind};
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, SessionImporter,
};

pub use claude_code::{CLAUDE_CODE_NATIVE_DRIVER_ID, ClaudeCodeImporter};
pub use codex::{CODEX_NATIVE_DRIVER_ID, CodexImporter};
pub use common::{
    DEFAULT_DISCOVER_LIMIT, DEFAULT_MAX_DISCOVER_DEPTH, ImportedFtsMessage, MAX_DISCOVER_FILES,
    MAX_DISCOVER_SCAN_ENTRIES, MAX_PREVIEW_EXCERPT_CHARS, MAX_UPSTREAM_SESSION_ID_BYTES,
    conversation_to_fts_entries, conversation_to_fts_messages, is_blocked_db_path,
    normalize_display_hint, sanitize_upstream_session_id, sha256_hex, strip_utf8_bom,
    truncate_chars, turns_to_normalized_events, walk_regular_files,
};
pub use gemini_cli::{GEMINI_CLI_NATIVE_DRIVER_ID, GeminiCliImporter};
pub use opencode::{OPENCODE_NATIVE_DRIVER_ID, OpenCodeImporter};
pub use t3_code::T3CodeImporter;

const PREVIEW_SAMPLE_COUNT: usize = 3;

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

    /// 内蔵 5 インポーターおよびフォーク境界 #3 拡張インポーターを登録したレジストリを構築する。
    pub fn with_builtin_and_extensions() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(CodexImporter));
        registry.register(Arc::new(GeminiCliImporter));
        registry.register(Arc::new(OpenCodeImporter));
        registry.register(Arc::new(ClaudeCodeImporter));
        registry.register(Arc::new(T3CodeImporter));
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
        let mut kinds: Vec<&ImportSourceKind> = self.importers.keys().collect();
        kinds.sort_by_key(|k| k.as_str());

        for kind in kinds {
            if let Some(filter) = source_kinds
                && !filter.contains(kind)
            {
                continue;
            }
            if let Some(importer) = self.importers.get(kind) {
                for item in importer.discover(search_roots) {
                    results.push(item);
                    if results.len() >= MAX_DISCOVER_FILES {
                        break;
                    }
                }
            }
            if results.len() >= MAX_DISCOVER_FILES {
                break;
            }
        }
        results.sort_by(|a, b| {
            b.modified_at_ms
                .cmp(&a.modified_at_ms)
                .then_with(|| a.source_session_key.cmp(&b.source_session_key))
        });
        results
    }

    /// RPC `import.discover` 相当の探索 API（`custom_path` と件数上限 `limit` を適用）。
    pub fn discover_with_limit(
        &self,
        source_kinds: Option<&[ImportSourceKind]>,
        custom_path: Option<&Path>,
        limit: Option<usize>,
    ) -> Vec<DiscoveredSourceFile> {
        let roots: Vec<PathBuf> = custom_path
            .map(|p| vec![p.to_path_buf()])
            .unwrap_or_default();
        let mut found = self.discover(source_kinds, &roots);
        let cap = limit.unwrap_or(DEFAULT_DISCOVER_LIMIT);
        found.truncate(cap);
        found
    }

    /// 指定ソース種別・パスを読み取り専用でプレビューする（実書き込みなし）。
    pub fn preview(
        &self,
        kind: ImportSourceKind,
        path: &Path,
    ) -> Result<ImportPreviewResult, ImportError> {
        let conv = self.parse_file(kind, path)?;
        let fts_messages = conversation_to_fts_messages(&conv);

        let previews: Vec<ImportMessagePreview> = conv
            .turns
            .iter()
            .filter_map(|t| {
                let raw = if !t.text.trim().is_empty() {
                    t.text.trim()
                } else if let Some(out) = t.tool_output_preview.as_deref() {
                    out.trim()
                } else {
                    t.reasoning.as_deref()?.trim()
                };
                if raw.is_empty() {
                    return None;
                }
                Some(ImportMessagePreview {
                    role: t.role.as_str().to_owned(),
                    excerpt: truncate_chars(raw, MAX_PREVIEW_EXCERPT_CHARS),
                    timestamp_ms: t.timestamp_ms,
                })
            })
            .collect();

        let first_messages = previews
            .iter()
            .take(PREVIEW_SAMPLE_COUNT)
            .cloned()
            .collect();
        let last_messages = if previews.len() > PREVIEW_SAMPLE_COUNT {
            let tail_start = previews
                .len()
                .saturating_sub(PREVIEW_SAMPLE_COUNT)
                .max(PREVIEW_SAMPLE_COUNT);
            previews[tail_start..].to_vec()
        } else {
            Vec::new()
        };

        Ok(ImportPreviewResult {
            source_kind: conv.source_kind,
            source_path: conv.source_display_hint,
            source_session_key: conv.source_session_key,
            title: conv.title,
            cwd_hint: conv.cwd_hint,
            upstream_session_id: conv.upstream_session_id,
            turn_count: conv.turns.len() as u32,
            message_count: fts_messages.len() as u32,
            event_count: conv.normalized_events.len() as u32,
            skipped_lines: conv.skipped_lines,
            native_resume_available: conv.native_resume_supported,
            native_resume_driver_id: conv.native_resume_driver_id,
            first_messages,
            last_messages,
        })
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

    /// `parse_file` の短縮エイリアス。
    pub fn parse(
        &self,
        kind: ImportSourceKind,
        path: &Path,
    ) -> Result<ImportedConversation, ImportError> {
        self.parse_file(kind, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 既定レジストリが5種内蔵インポーターを登録する() {
        let registry = ImporterRegistry::with_builtin_and_extensions();
        assert_eq!(registry.len(), 5);
        assert!(registry.get(ImportSourceKind::Codex).is_some());
        assert!(registry.get(ImportSourceKind::GeminiCli).is_some());
        assert!(registry.get(ImportSourceKind::Opencode).is_some());
        assert!(registry.get(ImportSourceKind::ClaudeCode).is_some());
        assert!(registry.get(ImportSourceKind::T3Code).is_some());
    }

    #[test]
    fn 空レジストリは未登録ソースをunsupported_formatで拒否する() {
        let registry = ImporterRegistry::new();
        assert!(registry.is_empty());
        let err = registry
            .parse_file(ImportSourceKind::Codex, Path::new("sample.jsonl"))
            .expect_err("unregistered importer must return error");
        assert!(matches!(err, ImportError::UnsupportedFormat(_)));
    }
}

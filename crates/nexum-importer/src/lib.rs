#![forbid(unsafe_code)]
//! 外部エージェント会話ログの読み取り専用セッションインポーター基盤。
//!
//! 12 ソース（T3 Code / Antigravity / Claude Code / Codex / Gemini CLI / OpenCode /
//! Cursor / GitHub Copilot Chat / Cline / Roo Code / Continue / Aider）と
//! フォーク境界 #3 (`nexum-extensions::extra_importers`) を統合管理する。

pub mod aider;
pub mod antigravity;
pub mod claude_code;
pub mod cline;
pub mod cline_family;
pub mod codex;
pub mod common;
pub mod continue_dev;
pub mod cursor;
pub mod gemini_cli;
pub mod github_copilot;
pub mod opencode;
pub mod roo_code;
pub mod sqlite_snapshot;
pub mod t3_code;
pub mod vscode_workspace;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexum_contracts::{ImportMessagePreview, ImportPreviewResult, ImportSourceKind};
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedSessionBundle, SessionImporter,
};

pub use aider::AiderImporter;
pub use antigravity::{ANTIGRAVITY_NATIVE_DRIVER_ID, AntigravityImporter};
pub use claude_code::{CLAUDE_CODE_NATIVE_DRIVER_ID, ClaudeCodeImporter};
pub use cline::ClineImporter;
pub use codex::{CODEX_NATIVE_DRIVER_ID, CodexImporter};
pub use common::{
    DEFAULT_DISCOVER_LIMIT, DEFAULT_MAX_DISCOVER_DEPTH, ImportedFtsMessage, MAX_DISCOVER_FILES,
    MAX_DISCOVER_SCAN_ENTRIES, MAX_PREVIEW_EXCERPT_CHARS, MAX_UPSTREAM_SESSION_ID_BYTES,
    PER_SOURCE_DISCOVER_CAP, conversation_to_fts_entries, conversation_to_fts_messages,
    is_blocked_db_path, normalize_display_hint, sanitize_upstream_session_id, sha256_hex,
    strip_utf8_bom, truncate_chars, turns_to_normalized_events, walk_regular_files,
};
pub use continue_dev::ContinueDevImporter;
pub use cursor::CursorImporter;
pub use gemini_cli::{GEMINI_CLI_NATIVE_DRIVER_ID, GeminiCliImporter};
pub use github_copilot::GithubCopilotImporter;
pub use opencode::{OPENCODE_NATIVE_DRIVER_ID, OpenCodeImporter};
pub use roo_code::RooCodeImporter;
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

    /// 内蔵 12 インポーターのみを登録したレジストリを構築する。
    pub fn with_builtin() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(T3CodeImporter));
        registry.register(Arc::new(AntigravityImporter));
        registry.register(Arc::new(ClaudeCodeImporter));
        registry.register(Arc::new(CodexImporter));
        registry.register(Arc::new(GeminiCliImporter));
        registry.register(Arc::new(OpenCodeImporter));
        registry.register(Arc::new(CursorImporter));
        registry.register(Arc::new(GithubCopilotImporter));
        registry.register(Arc::new(ClineImporter));
        registry.register(Arc::new(RooCodeImporter));
        registry.register(Arc::new(ContinueDevImporter));
        registry.register(Arc::new(AiderImporter));
        registry
    }

    /// 内蔵 12 インポーターおよびフォーク境界 #3 拡張インポーターを登録したレジストリを構築する。
    pub fn with_builtin_and_extensions() -> Self {
        let mut registry = Self::with_builtin();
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

    /// ツール別枠収集後に全体最新順ソートを行う拡張候補探索 API。
    ///
    /// 各アダプターから最新順で最大 `PER_SOURCE_DISCOVER_CAP` 件を収集してから
    /// 全体を `modified_at_ms DESC, source_session_key ASC` でソートし、`limit` 件へ切り詰める。
    pub fn discover_candidates_with_context(
        &self,
        source_kinds: Option<&[ImportSourceKind]>,
        ctx: &DiscoverContext,
        limit: Option<usize>,
    ) -> Vec<DiscoveredSessionCandidate> {
        let per_source_cap = if ctx.per_source_limit == 0 {
            PER_SOURCE_DISCOVER_CAP
        } else {
            ctx.per_source_limit.min(PER_SOURCE_DISCOVER_CAP)
        };
        let per_source_ctx = DiscoverContext {
            explicit_roots: ctx.explicit_roots.clone(),
            registered_workspace_roots: ctx.registered_workspace_roots.clone(),
            per_source_limit: per_source_cap,
        };

        let mut kinds: Vec<&ImportSourceKind> = self.importers.keys().collect();
        kinds.sort_by_key(|k| k.as_str());

        let mut results = Vec::new();
        for kind in kinds {
            if let Some(filter) = source_kinds
                && !filter.contains(kind)
            {
                continue;
            }
            if let Some(importer) = self.importers.get(kind) {
                let mut found = importer.discover_candidates(&per_source_ctx);
                found.sort_by(|a, b| {
                    b.file
                        .modified_at_ms
                        .cmp(&a.file.modified_at_ms)
                        .then_with(|| a.file.source_session_key.cmp(&b.file.source_session_key))
                });
                found.truncate(per_source_cap);
                results.extend(found);
            }
        }

        results.sort_by(|a, b| {
            b.file
                .modified_at_ms
                .cmp(&a.file.modified_at_ms)
                .then_with(|| a.file.source_session_key.cmp(&b.file.source_session_key))
        });

        let final_cap = limit
            .unwrap_or(DEFAULT_DISCOVER_LIMIT)
            .min(MAX_DISCOVER_FILES);
        results.truncate(final_cap);
        results
    }

    /// 指定されたソース種別群（省略時は登録済み全種別）に対して候補ファイルを探索する（後方互換 API）。
    pub fn discover(
        &self,
        source_kinds: Option<&[ImportSourceKind]>,
        search_roots: &[PathBuf],
    ) -> Vec<DiscoveredSourceFile> {
        let ctx = DiscoverContext {
            explicit_roots: search_roots.to_vec(),
            registered_workspace_roots: Vec::new(),
            per_source_limit: PER_SOURCE_DISCOVER_CAP,
        };
        self.discover_candidates_with_context(source_kinds, &ctx, Some(MAX_DISCOVER_FILES))
            .into_iter()
            .map(|c| c.file)
            .collect()
    }

    /// RPC `import.discover` 相当の探索 API（`custom_path` と件数上限 `limit` を適用、後方互換 API）。
    pub fn discover_with_limit(
        &self,
        source_kinds: Option<&[ImportSourceKind]>,
        custom_path: Option<&Path>,
        limit: Option<usize>,
    ) -> Vec<DiscoveredSourceFile> {
        let roots: Vec<PathBuf> = custom_path
            .map(|p| vec![p.to_path_buf()])
            .unwrap_or_default();
        let ctx = DiscoverContext {
            explicit_roots: roots,
            registered_workspace_roots: Vec::new(),
            per_source_limit: PER_SOURCE_DISCOVER_CAP,
        };
        self.discover_candidates_with_context(source_kinds, &ctx, limit)
            .into_iter()
            .map(|c| c.file)
            .collect()
    }

    /// マルチセッション対応の読み取り専用プレビュー（実書き込みなし）。
    pub fn preview_session(
        &self,
        kind: ImportSourceKind,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportPreviewResult, ImportError> {
        let bundle = self.parse_session(kind, path, source_session_key)?;
        let conv = bundle.conversation;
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
            worktree_path_hint: bundle.worktree_path_hint,
            source_provider_hint: bundle.source_provider_hint,
            resolved_workspace_root: None,
            matched_workspace_id: None,
            matched_workspace_name: None,
            workspace_will_be_created: false,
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

    /// 指定ソース種別・パスを読み取り専用でプレビューする（後方互換 API）。
    pub fn preview(
        &self,
        kind: ImportSourceKind,
        path: &Path,
    ) -> Result<ImportPreviewResult, ImportError> {
        self.preview_session(kind, path, None)
    }

    /// マルチセッション対応のフルパースを実行する。
    pub fn parse_session(
        &self,
        kind: ImportSourceKind,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let importer = self.importers.get(&kind).ok_or_else(|| {
            ImportError::UnsupportedFormat(format!(
                "no importer registered for source kind '{}'",
                kind.as_str()
            ))
        })?;
        importer.parse_session(path, source_session_key)
    }

    /// 指定ソース種別・パスを読み取り専用でパースする（後方互換 API）。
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
    fn 既定レジストリが12種内蔵インポーターを登録する() {
        let registry = ImporterRegistry::with_builtin_and_extensions();
        assert_eq!(registry.len(), 12);
        for kind in [
            ImportSourceKind::T3Code,
            ImportSourceKind::Antigravity,
            ImportSourceKind::ClaudeCode,
            ImportSourceKind::Codex,
            ImportSourceKind::GeminiCli,
            ImportSourceKind::Opencode,
            ImportSourceKind::Cursor,
            ImportSourceKind::GithubCopilot,
            ImportSourceKind::Cline,
            ImportSourceKind::RooCode,
            ImportSourceKind::ContinueDev,
            ImportSourceKind::Aider,
        ] {
            assert!(
                registry.get(kind).is_some(),
                "missing builtin importer for {}",
                kind.as_str()
            );
        }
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

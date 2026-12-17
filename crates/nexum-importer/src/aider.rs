//! Aider Markdown 会話履歴（`.aider.chat.history.md`）読み取り専用セッションインポーター。
//!
//! `# aider chat started at <YYYY-MM-DD HH:MM:SS>` 見出しごとに個別セッション候補へ分割し、
//! `#### ` ユーザー発話と通常 Markdown アシスタント応答を抽出する。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedRole, ImportedSessionBundle, ImportedTurn, SessionImporter,
};
use walkdir::WalkDir;

use crate::common::{
    MAX_DISCOVER_FILES, MAX_DISCOVER_SCAN_ENTRIES, MAX_TITLE_CHARS, PER_SOURCE_DISCOVER_CAP,
    dedup_paths, default_home_dir, derive_title, file_metadata_summary, normalize_display_hint,
    parse_timestamp_ms, read_verified_file, sha256_hex, strip_source_key_prefix, strip_utf8_bom,
    truncate_chars, turns_to_normalized_events,
};

const AIDER_HISTORY_FILE_NAME: &str = ".aider.chat.history.md";
const AIDER_HEADER_PREFIX: &str = "# aider chat started at ";
const AIDER_SHALLOW_SCAN_DEPTH: usize = 4;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".venv",
    "__pycache__",
];

const NOISE_QUOTE_PREFIXES: &[&str] = &[
    "> Tokens:",
    "> Cost:",
    "> Model:",
    "> Git repo:",
    "> Repo-map:",
    "> Added ",
    "> Dropped ",
    "> Applied edit",
    "> Committing ",
    "> Commit ",
    "> Aider v",
    "> Main model:",
    "> Weak model:",
    "> Use /help",
];

/// Aider Markdown 履歴（`.aider.chat.history.md`）用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct AiderImporter;

#[derive(Debug, Clone)]
struct AiderSessionBlock {
    slug: String,
    started_at_ms: Option<u64>,
    turns: Vec<ImportedTurn>,
}

fn path_hash8(canonical: &Path) -> String {
    let full = sha256_hex(canonical.to_string_lossy().as_bytes());
    full.chars().take(8).collect()
}

fn sanitize_timestamp_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if matches!(ch, ' ' | 'T' | '_' | '-') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_noise_quote_line(trimmed: &str) -> bool {
    NOISE_QUOTE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn parse_aider_markdown_sessions(content: &str) -> Vec<AiderSessionBlock> {
    let stripped = strip_utf8_bom(content);

    struct RawBlock<'a> {
        slug: String,
        started_at_ms: Option<u64>,
        lines: Vec<&'a str>,
    }

    let mut raw_blocks: Vec<RawBlock<'_>> = Vec::new();
    let mut current: Option<RawBlock<'_>> = None;

    for line in stripped.lines() {
        let trimmed = line.trim();
        if let Some(ts_part) = trimmed.strip_prefix(AIDER_HEADER_PREFIX) {
            if let Some(prev) = current.take() {
                raw_blocks.push(prev);
            }
            let slug = sanitize_timestamp_slug(ts_part);
            let started_at_ms =
                parse_timestamp_ms(&serde_json::Value::String(ts_part.trim().to_owned()));
            current = Some(RawBlock {
                slug,
                started_at_ms,
                lines: Vec::new(),
            });
        } else {
            if current.is_none() {
                current = Some(RawBlock {
                    slug: "default".to_owned(),
                    started_at_ms: None,
                    lines: Vec::new(),
                });
            }
            if let Some(blk) = current.as_mut() {
                blk.lines.push(line);
            }
        }
    }
    if let Some(prev) = current {
        raw_blocks.push(prev);
    }

    // 同一ファイル内に同秒の見出しが重複しても一意スラッグを保証
    let mut slug_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut sessions = Vec::new();

    for blk in raw_blocks {
        let mut turns = Vec::new();
        let mut user_buf: Vec<String> = Vec::new();
        let mut assistant_buf: Vec<String> = Vec::new();

        let flush_user = |buf: &mut Vec<String>, turns: &mut Vec<ImportedTurn>, ts: Option<u64>| {
            let text = buf.join("\n").trim().to_owned();
            buf.clear();
            if !text.is_empty() {
                turns.push(ImportedTurn {
                    turn_id: format!("aider-turn-{}", turns.len() + 1),
                    role: ImportedRole::User,
                    text,
                    reasoning: None,
                    tool_name: None,
                    tool_input_preview: None,
                    tool_output_preview: None,
                    timestamp_ms: ts,
                });
            }
        };
        let flush_assistant =
            |buf: &mut Vec<String>, turns: &mut Vec<ImportedTurn>, ts: Option<u64>| {
                let text = buf.join("\n").trim().to_owned();
                buf.clear();
                if !text.is_empty() {
                    turns.push(ImportedTurn {
                        turn_id: format!("aider-turn-{}", turns.len() + 1),
                        role: ImportedRole::Assistant,
                        text,
                        reasoning: None,
                        tool_name: None,
                        tool_input_preview: None,
                        tool_output_preview: None,
                        timestamp_ms: ts,
                    });
                }
            };

        for line in blk.lines {
            let trimmed = line.trim();
            if let Some(user_line) = line.strip_prefix("#### ") {
                flush_assistant(&mut assistant_buf, &mut turns, blk.started_at_ms);
                user_buf.push(user_line.trim_end().to_owned());
            } else if trimmed == "####" {
                flush_assistant(&mut assistant_buf, &mut turns, blk.started_at_ms);
            } else if is_noise_quote_line(trimmed) {
                continue;
            } else {
                if !user_buf.is_empty() {
                    flush_user(&mut user_buf, &mut turns, blk.started_at_ms);
                }
                // まだ最初のユーザー発話より前にある純粋なシステム引用行は除外
                if turns.is_empty() && assistant_buf.is_empty() && trimmed.starts_with('>') {
                    continue;
                }
                assistant_buf.push(line.to_owned());
            }
        }
        flush_user(&mut user_buf, &mut turns, blk.started_at_ms);
        flush_assistant(&mut assistant_buf, &mut turns, blk.started_at_ms);

        if turns.is_empty() {
            continue;
        }

        let count = slug_counts.entry(blk.slug.clone()).or_insert(0);
        *count += 1;
        let unique_slug = if *count == 1 {
            blk.slug
        } else {
            format!("{}-{}", blk.slug, *count)
        };

        sessions.push(AiderSessionBlock {
            slug: unique_slug,
            started_at_ms: blk.started_at_ms,
            turns,
        });
    }

    sessions
}

impl AiderImporter {
    fn is_aider_history_filename(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower == AIDER_HISTORY_FILE_NAME || lower.ends_with(".aider.chat.history.md")
            })
    }

    fn walk_aider_files(root: &Path) -> Vec<PathBuf> {
        let Ok(meta) = fs::symlink_metadata(root) else {
            return Vec::new();
        };
        if meta.file_type().is_symlink() {
            return Vec::new();
        }
        if meta.is_file() {
            return if Self::is_aider_history_filename(root) {
                vec![root.to_path_buf()]
            } else {
                Vec::new()
            };
        }
        if !meta.is_dir() {
            return Vec::new();
        }

        let mut files = Vec::new();
        let mut scanned = 0usize;
        let walker = WalkDir::new(root)
            .max_depth(AIDER_SHALLOW_SCAN_DEPTH)
            .follow_links(false)
            .follow_root_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_type().is_dir() {
                    let name = entry.file_name().to_string_lossy();
                    return !SKIP_DIRS.iter().any(|skip| name.eq_ignore_ascii_case(skip));
                }
                true
            });

        for entry in walker {
            scanned = scanned.saturating_add(1);
            if scanned > MAX_DISCOVER_SCAN_ENTRIES {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if entry.file_type().is_file() && Self::is_aider_history_filename(entry.path()) {
                files.push(entry.into_path());
                if files.len() >= MAX_DISCOVER_FILES {
                    break;
                }
            }
        }
        files
    }

    fn cwd_from_file_path(canonical: &Path) -> Option<String> {
        canonical
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
    }

    fn build_session_conversation(
        canonical: &Path,
        digest: String,
        block: AiderSessionBlock,
    ) -> ImportedConversation {
        let display_hint = normalize_display_hint(canonical);
        let title = derive_title(None, &block.turns, &display_hint);
        let hash8 = path_hash8(canonical);
        let source_session_key = format!("aider:{hash8}:{}", block.slug);
        let cwd_hint = Self::cwd_from_file_path(canonical);
        let normalized_events = turns_to_normalized_events(&block.turns, None);

        ImportedConversation {
            source_kind: ImportSourceKind::Aider,
            source_session_key,
            source_file_sha256: digest,
            source_display_hint: display_hint,
            title,
            cwd_hint,
            upstream_session_id: None,
            native_resume_supported: false,
            native_resume_driver_id: None,
            turns: block.turns,
            normalized_events,
            skipped_lines: 0,
        }
    }
}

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

    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        let ctx = DiscoverContext {
            explicit_roots: search_roots.to_vec(),
            registered_workspace_roots: Vec::new(),
            per_source_limit: MAX_DISCOVER_FILES,
        };
        self.discover_candidates(&ctx)
            .into_iter()
            .map(|c| c.file)
            .collect()
    }

    fn discover_candidates(&self, ctx: &DiscoverContext) -> Vec<DiscoveredSessionCandidate> {
        let limit = if ctx.per_source_limit == 0 {
            PER_SOURCE_DISCOVER_CAP
        } else {
            ctx.per_source_limit.min(MAX_DISCOVER_FILES)
        };

        let mut target_files = Vec::new();
        if ctx.explicit_roots.is_empty() {
            for ws_root in &ctx.registered_workspace_roots {
                let candidate = ws_root.join(AIDER_HISTORY_FILE_NAME);
                if fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_file()) {
                    target_files.push(candidate);
                }
            }
            if let Some(home) = default_home_dir() {
                let home_history = home.join(AIDER_HISTORY_FILE_NAME);
                if fs::symlink_metadata(&home_history).is_ok_and(|m| m.file_type().is_file()) {
                    target_files.push(home_history);
                }
            }
        } else {
            for root in &ctx.explicit_roots {
                target_files.extend(Self::walk_aider_files(root));
            }
        }

        let mut seen_keys = HashSet::new();
        let mut results = Vec::new();

        for path in dedup_paths(target_files) {
            if results.len() >= limit {
                break;
            }
            let Ok((canonical, content, _digest)) = read_verified_file(&path) else {
                continue;
            };
            let sessions = parse_aider_markdown_sessions(&content);
            if sessions.is_empty() {
                continue;
            }

            let display_hint = normalize_display_hint(&canonical);
            let cwd_hint = Self::cwd_from_file_path(&canonical);
            let hash8 = path_hash8(&canonical);
            let (file_size_bytes, file_mtime) = file_metadata_summary(&canonical);

            for block in sessions.into_iter().rev() {
                if results.len() >= limit {
                    break;
                }
                let key = format!("aider:{hash8}:{}", block.slug);
                if !seen_keys.insert(key.clone()) {
                    continue;
                }
                let title = derive_title(None, &block.turns, &display_hint);
                results.push(DiscoveredSessionCandidate {
                    file: DiscoveredSourceFile {
                        source_kind: ImportSourceKind::Aider,
                        path: canonical.clone(),
                        source_display_hint: display_hint.clone(),
                        source_session_key: key,
                        title: Some(truncate_chars(&title, MAX_TITLE_CHARS)),
                        cwd_hint: cwd_hint.clone(),
                        file_size_bytes,
                        modified_at_ms: block.started_at_ms.or(file_mtime),
                    },
                    worktree_path_hint: None,
                    source_provider_hint: None,
                    native_resume_driver_id: None,
                    native_resume_available: false,
                    estimated_turn_count: Some(block.turns.len() as u32),
                });
            }
        }

        results
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        Ok(self.parse_session(path, None)?.conversation)
    }

    fn parse_session(
        &self,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let (canonical, content, digest) = read_verified_file(path)?;

        // 誤認防止: Aider ファイル名でない場合は Aider 固有マーカーが必須
        if !Self::is_aider_history_filename(&canonical)
            && !content.contains(AIDER_HEADER_PREFIX)
            && !content.lines().any(|l| l.starts_with("#### "))
        {
            return Err(ImportError::UnsupportedFormat(
                "file does not match Aider chat history Markdown format".to_owned(),
            ));
        }

        let sessions = parse_aider_markdown_sessions(&content);
        if sessions.is_empty() {
            return Err(ImportError::ParseFailed(format!(
                "no valid Aider conversation sessions found in {}",
                normalize_display_hint(&canonical)
            )));
        }

        let hash8 = path_hash8(&canonical);
        let selected =
            if let Some(raw_key) = source_session_key.map(str::trim).filter(|s| !s.is_empty()) {
                let stripped = strip_source_key_prefix(raw_key, ImportSourceKind::Aider);
                sessions
                    .into_iter()
                    .find(|blk| {
                        let full_key = format!("aider:{hash8}:{}", blk.slug);
                        let suffix_key = format!("{hash8}:{}", blk.slug);
                        raw_key == full_key || stripped == suffix_key || stripped == blk.slug
                    })
                    .ok_or_else(|| {
                        ImportError::ParseFailed(format!(
                            "requested Aider session key '{raw_key}' not found"
                        ))
                    })?
            } else {
                // キー未指定時は最新（末尾）セッションブロックを返す
                sessions.into_iter().last().expect("non-empty sessions")
            };

        let conversation = Self::build_session_conversation(&canonical, digest, selected);
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: None,
            model_hint: None,
            reasoning_effort_hint: None,
        })
    }
}

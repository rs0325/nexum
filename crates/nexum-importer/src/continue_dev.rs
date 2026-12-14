//! Continue (`~/.continue/sessions/*.json`) 読み取り専用セッションインポーター。
//!
//! `sessions.json` インデックスは候補ファイルから除外しつつ高速メタデータ索引として活用し、
//! 個別セッション JSON の `workspaceDirectory` → `cwd_hint` と `history[*].message` を復元する。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedRole, ImportedTurn, SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, MAX_TITLE_CHARS, PER_SOURCE_DISCOVER_CAP,
    build_conversation, build_discovered_file, dedup_paths, extract_non_empty_str,
    extract_text_from_value, file_metadata_summary, make_source_session_key,
    normalize_display_hint, parse_timestamp_ms, read_verified_file, sanitize_upstream_session_id,
    strip_utf8_bom, truncate_chars, value_to_preview, walk_regular_files,
};
use crate::vscode_workspace::decode_file_uri;

const MAX_SESSIONS_INDEX_BYTES: u64 = 4 * 1024 * 1024;

/// Continue 会話履歴用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct ContinueDevImporter;

#[derive(Debug, Clone)]
struct ContinueIndexEntry {
    session_id: String,
    title: Option<String>,
    workspace_directory: Option<String>,
    modified_at_ms: Option<u64>,
}

/// 環境変数参照を注入可能な Continue セッションディレクトリ解決（3OS テスト対応）。
pub fn resolve_default_roots_with_env<F>(get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut roots = Vec::new();
    if let Some(dir) = get_env("CONTINUE_GLOBAL_DIR").filter(|s| !s.trim().is_empty()) {
        roots.push(PathBuf::from(dir.trim()).join("sessions"));
    }
    let home = get_env("USERPROFILE")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| get_env("HOME").filter(|s| !s.trim().is_empty()))
        .map(|s| PathBuf::from(s.trim()));
    if let Some(h) = home {
        roots.push(h.join(".continue").join("sessions"));
    }
    dedup_paths(roots)
}

fn normalize_workspace_dir(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    decode_file_uri(trimmed)
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| Some(trimmed.to_owned()))
}

fn load_sessions_index(dir: &Path) -> HashMap<String, ContinueIndexEntry> {
    let index_path = dir.join("sessions.json");
    let Ok(meta) = fs::symlink_metadata(&index_path) else {
        return HashMap::new();
    };
    if !meta.file_type().is_file() || meta.len() > MAX_SESSIONS_INDEX_BYTES {
        return HashMap::new();
    }
    let Ok(text) = fs::read_to_string(&index_path) else {
        return HashMap::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(strip_utf8_bom(&text)) else {
        return HashMap::new();
    };

    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(sid) = extract_non_empty_str(obj, &["sessionId", "id"]) else {
            continue;
        };
        let title = extract_non_empty_str(obj, &["title"]);
        let workspace_directory = extract_non_empty_str(obj, &["workspaceDirectory"])
            .and_then(|w| normalize_workspace_dir(&w));
        let modified_at_ms = obj
            .get("dateCreated")
            .or_else(|| obj.get("updatedAt"))
            .and_then(parse_timestamp_ms);
        map.insert(
            sid.clone(),
            ContinueIndexEntry {
                session_id: sid,
                title,
                workspace_directory,
                modified_at_ms,
            },
        );
    }
    map
}

impl ContinueDevImporter {
    fn default_roots() -> Vec<PathBuf> {
        resolve_default_roots_with_env(|k| std::env::var(k).ok())
    }

    fn is_candidate_file(path: &Path) -> bool {
        let is_json = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json {
            return false;
        }
        // インデックスファイル sessions.json 自体は候補から除外
        !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("sessions.json"))
    }

    fn parse_role(raw: &str) -> Option<ImportedRole> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Some(ImportedRole::User),
            "assistant" | "model" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn has_continue_structure(obj: &serde_json::Map<String, Value>) -> bool {
        if !(obj.contains_key("sessionId") || obj.contains_key("workspaceDirectory")) {
            return false;
        }
        let Some(history) = obj.get("history").and_then(Value::as_array) else {
            return false;
        };
        history.iter().any(|item| {
            item.as_object()
                .is_some_and(|o| o.get("message").is_some_and(Value::is_object))
        })
    }
}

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
        let roots = if ctx.explicit_roots.is_empty() {
            Self::default_roots()
        } else {
            ctx.explicit_roots.clone()
        };

        let mut seen_keys = HashSet::new();
        let mut results = Vec::new();
        let mut index_cache: HashMap<PathBuf, HashMap<String, ContinueIndexEntry>> = HashMap::new();

        for root in roots {
            for path in walk_regular_files(&root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if results.len() >= limit {
                    return results;
                }
                if !Self::is_candidate_file(&path) {
                    continue;
                }

                // 親ディレクトリの sessions.json インデックスに一致すれば高速に候補化
                if let Some(parent) = path.parent()
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                {
                    let index = index_cache
                        .entry(parent.to_path_buf())
                        .or_insert_with(|| load_sessions_index(parent));
                    if let Some(entry) = index.get(stem)
                        && let Some(sanitized) =
                            sanitize_upstream_session_id(Some(entry.session_id.clone()))
                    {
                        let key = make_source_session_key(
                            ImportSourceKind::ContinueDev,
                            Some(&sanitized),
                            "",
                        );
                        if seen_keys.insert(key.clone()) {
                            let (file_size_bytes, file_mtime) = file_metadata_summary(&path);
                            results.push(DiscoveredSessionCandidate {
                                file: DiscoveredSourceFile {
                                    source_kind: ImportSourceKind::ContinueDev,
                                    source_display_hint: normalize_display_hint(&path),
                                    source_session_key: key,
                                    title: entry
                                        .title
                                        .as_deref()
                                        .map(|t| truncate_chars(t.trim(), MAX_TITLE_CHARS)),
                                    cwd_hint: entry.workspace_directory.clone(),
                                    path,
                                    file_size_bytes,
                                    modified_at_ms: file_mtime.or(entry.modified_at_ms),
                                },
                                worktree_path_hint: None,
                                source_provider_hint: None,
                                native_resume_driver_id: None,
                                native_resume_available: false,
                                estimated_turn_count: None,
                            });
                            continue;
                        }
                    }
                }

                if let Ok(conv) = self.parse_file(&path) {
                    let file = build_discovered_file(self.source_kind(), path, &conv);
                    if seen_keys.insert(file.source_session_key.clone()) {
                        results.push(DiscoveredSessionCandidate {
                            file,
                            worktree_path_hint: None,
                            source_provider_hint: None,
                            native_resume_driver_id: None,
                            native_resume_available: false,
                            estimated_turn_count: Some(conv.turns.len() as u32),
                        });
                    }
                }
            }
        }
        results
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("sessions.json"))
        {
            return Err(ImportError::UnsupportedFormat(
                "Continue sessions.json is an index file, not a session transcript".to_owned(),
            ));
        }

        let (canonical, content, digest) = read_verified_file(path)?;
        let root: Value = serde_json::from_str(strip_utf8_bom(&content))
            .map_err(|err| ImportError::ParseFailed(format!("invalid Continue JSON: {err}")))?;
        let obj = root.as_object().ok_or_else(|| {
            ImportError::UnsupportedFormat("Continue session JSON root must be object".to_owned())
        })?;

        if !Self::has_continue_structure(obj) {
            return Err(ImportError::UnsupportedFormat(
                "JSON document does not match Continue session structure".to_owned(),
            ));
        }

        let upstream_id = extract_non_empty_str(obj, &["sessionId", "id"]).or_else(|| {
            canonical
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let title = extract_non_empty_str(obj, &["title"]);
        let cwd_hint = extract_non_empty_str(obj, &["workspaceDirectory"])
            .and_then(|w| normalize_workspace_dir(&w));

        let history = obj
            .get("history")
            .and_then(Value::as_array)
            .ok_or_else(|| ImportError::UnsupportedFormat("missing 'history' array".to_owned()))?;

        let mut turns = Vec::new();
        for item in history {
            let Some(msg) = item.get("message").and_then(Value::as_object) else {
                continue;
            };
            let Some(role) = msg
                .get("role")
                .and_then(Value::as_str)
                .and_then(Self::parse_role)
            else {
                continue;
            };
            let text = msg
                .get("content")
                .map(extract_text_from_value)
                .unwrap_or_default();
            let reasoning = extract_non_empty_str(msg, &["thinking", "reasoning"]);
            let timestamp_ms = msg
                .get("timestamp")
                .or_else(|| item.get("timestamp"))
                .and_then(parse_timestamp_ms);

            let mut tool_calls: Vec<(Option<String>, Option<String>)> = Vec::new();
            if let Some(tcs) = msg.get("toolCalls").and_then(Value::as_array) {
                for tc in tcs {
                    if let Some(tco) = tc.as_object() {
                        let func = tco
                            .get("function")
                            .and_then(Value::as_object)
                            .unwrap_or(tco);
                        let name = extract_non_empty_str(func, &["name"]);
                        let args = func
                            .get("arguments")
                            .or_else(|| func.get("input"))
                            .and_then(value_to_preview);
                        if name.is_some() || args.is_some() {
                            tool_calls.push((name, args));
                        }
                    }
                }
            }

            if text.trim().is_empty() && reasoning.is_none() && tool_calls.is_empty() {
                continue;
            }

            let (tool_name, tool_input_preview) =
                tool_calls.first().cloned().unwrap_or((None, None));
            turns.push(ImportedTurn {
                turn_id: format!("continue-turn-{}", turns.len() + 1),
                role,
                text,
                reasoning,
                tool_name,
                tool_input_preview,
                tool_output_preview: None,
                timestamp_ms,
            });
            for (t_name, t_in) in tool_calls.into_iter().skip(1) {
                turns.push(ImportedTurn {
                    turn_id: format!("continue-turn-{}", turns.len() + 1),
                    role: ImportedRole::Tool,
                    text: String::new(),
                    reasoning: None,
                    tool_name: t_name,
                    tool_input_preview: t_in,
                    tool_output_preview: None,
                    timestamp_ms,
                });
            }
        }

        build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            title.as_deref(),
            cwd_hint,
            upstream_id,
            None,
            turns,
            0,
        )
    }
}

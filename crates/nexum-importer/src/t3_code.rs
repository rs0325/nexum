//! T3 Code エクスポート JSON / JSONL 読み取り専用セッションインポーター。
//!
//! 内部データベース（`.sqlite` / `.db`）には一切接続・参照・探索しない。
//! Layer 2 ネイティブ `--resume` は常に非対象（`native_resume_supported = false`）。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, ParsedDoc, build_conversation,
    build_discovered_file, extract_text_from_value, is_blocked_db_path, parse_jsonl_tolerant,
    parse_timestamp_ms, read_verified_file, strip_utf8_bom, value_to_preview, walk_regular_files,
};

/// T3 Code エクスポート JSON / JSONL の読み取り専用アダプター。
#[derive(Debug, Default, Clone, Copy)]
pub struct T3CodeImporter;

impl T3CodeImporter {
    fn is_candidate_file(path: &Path) -> bool {
        if is_blocked_db_path(path) {
            return false;
        }
        matches!(
            path.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("json" | "jsonl")
        )
    }

    fn parse_role(raw: &str) -> Option<ImportedRole> {
        match raw.to_ascii_lowercase().as_str() {
            "user" | "human" => Some(ImportedRole::User),
            "assistant" | "agent" | "model" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn push_turn_obj(obj: &serde_json::Map<String, Value>, turns: &mut Vec<ImportedTurn>) {
        let role_raw = obj
            .get("role")
            .or_else(|| obj.get("author"))
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(role) = Self::parse_role(role_raw) else {
            return;
        };

        let text = obj
            .get("text")
            .or_else(|| obj.get("content"))
            .or_else(|| obj.get("message"))
            .map(extract_text_from_value)
            .unwrap_or_default();
        let reasoning = obj
            .get("reasoning")
            .or_else(|| obj.get("thinking"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let tool_name = obj
            .get("tool_name")
            .or_else(|| obj.get("toolName"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let tool_input_preview = obj
            .get("tool_input")
            .or_else(|| obj.get("input"))
            .and_then(value_to_preview);
        let tool_output_preview = obj
            .get("tool_output")
            .or_else(|| obj.get("output"))
            .and_then(value_to_preview);
        let timestamp_ms = obj
            .get("timestamp")
            .or_else(|| obj.get("created_at"))
            .or_else(|| obj.get("createdAt"))
            .and_then(parse_timestamp_ms);

        if text.trim().is_empty()
            && reasoning.is_none()
            && tool_name.is_none()
            && tool_output_preview.is_none()
        {
            return;
        }

        turns.push(ImportedTurn {
            turn_id: format!("t3-turn-{}", turns.len() + 1),
            role,
            text,
            reasoning,
            tool_name,
            tool_input_preview,
            tool_output_preview,
            timestamp_ms,
        });
    }

    fn parse_json_doc(content: &str) -> Result<ParsedDoc, ImportError> {
        let root: Value = serde_json::from_str(strip_utf8_bom(content))
            .map_err(|err| ImportError::ParseFailed(format!("invalid T3 Code JSON: {err}")))?;
        let obj = root.as_object().ok_or_else(|| {
            ImportError::ParseFailed("T3 Code JSON root must be object".to_owned())
        })?;

        let has_thread = obj.get("thread").is_some_and(Value::is_object);
        if !has_thread {
            if obj.get("info").is_some_and(Value::is_object) {
                return Err(ImportError::UnsupportedFormat(
                    "JSON document uses OpenCode 'info' wrapper".to_owned(),
                ));
            }
            if obj.contains_key("sessionId") || obj.contains_key("projectHash") {
                return Err(ImportError::UnsupportedFormat(
                    "JSON document uses Gemini CLI session metadata".to_owned(),
                ));
            }
        }

        let thread = obj.get("thread").and_then(Value::as_object).unwrap_or(obj);
        let upstream_id = thread
            .get("id")
            .or_else(|| thread.get("thread_id"))
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = thread
            .get("title")
            .or_else(|| obj.get("title"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let cwd_hint = thread
            .get("cwd")
            .or_else(|| thread.get("working_dir"))
            .or_else(|| obj.get("cwd"))
            .or_else(|| obj.get("working_dir"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let items = obj
            .get("messages")
            .or_else(|| obj.get("turns"))
            .or_else(|| thread.get("messages"))
            .or_else(|| thread.get("turns"))
            .and_then(Value::as_array);

        let mut turns = Vec::new();
        if let Some(arr) = items {
            if !has_thread
                && arr.iter().any(|item| {
                    item.as_object().is_some_and(|m| {
                        m.get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.eq_ignore_ascii_case("gemini"))
                            || m.contains_key("parts")
                            || m.contains_key("toolCalls")
                            || m.contains_key("tool_calls")
                            || m.get("info").is_some_and(Value::is_object)
                    })
                })
            {
                return Err(ImportError::UnsupportedFormat(
                    "JSON document matches another agent session format".to_owned(),
                ));
            }
            for item in arr {
                if let Some(item_obj) = item.as_object() {
                    Self::push_turn_obj(item_obj, &mut turns);
                }
            }
        }

        Ok(ParsedDoc {
            upstream_id,
            cwd_hint,
            title,
            turns,
            skipped_lines: 0,
        })
    }

    fn parse_jsonl_doc(content: &str) -> ParsedDoc {
        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut turns = Vec::new();

        let skipped_lines = parse_jsonl_tolerant(content, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "thread_meta" | "meta" | "header") {
                if upstream_id.is_none() {
                    upstream_id = obj
                        .get("id")
                        .or_else(|| obj.get("thread_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                if title.is_none() {
                    title = obj.get("title").and_then(Value::as_str).map(str::to_owned);
                }
                if cwd_hint.is_none() {
                    cwd_hint = obj
                        .get("cwd")
                        .or_else(|| obj.get("working_dir"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                return;
            }
            if upstream_id.is_none() {
                upstream_id = obj
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            if cwd_hint.is_none() {
                cwd_hint = obj
                    .get("cwd")
                    .or_else(|| obj.get("working_dir"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            Self::push_turn_obj(obj, &mut turns);
        });

        ParsedDoc {
            upstream_id,
            cwd_hint,
            title,
            turns,
            skipped_lines,
        }
    }
}

impl SessionImporter for T3CodeImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::T3Code
    }

    fn display_name(&self) -> &'static str {
        "T3 Code (Export)"
    }

    /// T3 Code は層 2 ネイティブ再開に非対応（常に `None`）。
    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        if search_roots.is_empty() {
            // T3 Code は明示指定のエクスポート JSON/JSONL のみ対象（内部 SQLite 不干渉）。
            return Vec::new();
        }

        let mut discovered = Vec::new();
        for root in search_roots {
            for path in walk_regular_files(root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if discovered.len() >= MAX_DISCOVER_FILES {
                    return discovered;
                }
                if !Self::is_candidate_file(&path) {
                    continue;
                }
                if let Ok(conv) = self.parse_file(&path) {
                    discovered.push(build_discovered_file(self.source_kind(), path, &conv));
                }
            }
        }
        discovered
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        let (canonical, content, digest) = read_verified_file(path)?;
        let ext = canonical
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());

        let doc = if ext.as_deref() == Some("jsonl") {
            Self::parse_jsonl_doc(&content)
        } else {
            Self::parse_json_doc(&content)?
        };

        // T3 Code は常に native_resume_driver_id = None -> native_resume_supported = false。
        build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            doc.title.as_deref(),
            doc.cwd_hint,
            doc.upstream_id,
            None,
            doc.turns,
            doc.skipped_lines,
        )
    }
}

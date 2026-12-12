//! Gemini CLI (`~/.gemini/tmp/**/chats/session-*.{json,jsonl}`) 読み取り専用セッションインポーター。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, ParsedDoc, build_conversation,
    build_discovered_file, default_home_dir, extract_text_from_value, parse_jsonl_tolerant,
    parse_timestamp_ms, read_verified_file, strip_utf8_bom, value_to_preview, walk_regular_files,
};

/// Gemini CLI 用 Layer 2 ネイティブ再開ドライバー ID。
pub const GEMINI_CLI_NATIVE_DRIVER_ID: &str = "acp:gemini";

/// Gemini CLI 会話ログの読み取り専用アダプター（旧単一 JSON / 現行 JSONL 両対応）。
#[derive(Debug, Default, Clone, Copy)]
pub struct GeminiCliImporter;

impl GeminiCliImporter {
    fn default_roots() -> Vec<PathBuf> {
        default_home_dir()
            .map(|home| vec![home.join(".gemini").join("tmp")])
            .unwrap_or_default()
    }

    fn is_candidate_file(path: &Path, is_default_root: bool) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("json" | "jsonl")) {
            return false;
        }
        if !is_default_root {
            return true;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let in_chats_dir = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("chats"));
        in_chats_dir && file_name.starts_with("session-")
    }

    fn parse_role(raw: &str) -> Option<ImportedRole> {
        match raw.to_ascii_lowercase().as_str() {
            "user" => Some(ImportedRole::User),
            "gemini" | "model" | "assistant" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn extract_thoughts(obj: &serde_json::Map<String, Value>) -> Option<String> {
        let thoughts = obj.get("thoughts")?;
        match thoughts {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            Value::Array(items) => {
                let mut parts = Vec::new();
                for item in items {
                    if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                        parts.push(s.trim().to_owned());
                    } else if let Some(text) = item
                        .get("description")
                        .or_else(|| item.get("text"))
                        .or_else(|| item.get("subject"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        parts.push(text.trim().to_owned());
                    }
                }
                if parts.is_empty() {
                    None
                } else {
                    Some(parts.join("\n"))
                }
            }
            _ => None,
        }
    }

    fn is_sha256_hex(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
    }

    fn extract_tool_calls(
        obj: &serde_json::Map<String, Value>,
    ) -> Vec<(Option<String>, Option<String>, Option<String>)> {
        let Some(Value::Array(calls)) = obj.get("toolCalls").or_else(|| obj.get("tool_calls"))
        else {
            return Vec::new();
        };
        let mut results = Vec::new();
        for call in calls {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let name = call_obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let input = call_obj
                .get("args")
                .or_else(|| call_obj.get("arguments"))
                .or_else(|| call_obj.get("input"))
                .and_then(value_to_preview);
            let output = call_obj
                .get("result")
                .or_else(|| call_obj.get("output"))
                .and_then(value_to_preview);
            if name.is_some() || input.is_some() || output.is_some() {
                results.push((name, input, output));
            }
        }
        results
    }

    fn push_message_obj(obj: &serde_json::Map<String, Value>, turns: &mut Vec<ImportedTurn>) {
        let role = obj
            .get("type")
            .and_then(Value::as_str)
            .and_then(Self::parse_role)
            .or_else(|| {
                obj.get("role")
                    .and_then(Value::as_str)
                    .and_then(Self::parse_role)
            });
        let Some(role) = role else {
            return;
        };

        let text = obj
            .get("content")
            .or_else(|| obj.get("parts"))
            .or_else(|| obj.get("text"))
            .map(extract_text_from_value)
            .unwrap_or_default();
        let reasoning = Self::extract_thoughts(obj);
        let tool_calls = Self::extract_tool_calls(obj);
        let timestamp_ms = obj
            .get("timestamp")
            .or_else(|| obj.get("createdAt"))
            .and_then(parse_timestamp_ms);

        if text.trim().is_empty() && reasoning.is_none() && tool_calls.is_empty() {
            return;
        }

        let (tool_name, tool_input_preview, tool_output_preview) =
            tool_calls.first().cloned().unwrap_or((None, None, None));

        turns.push(ImportedTurn {
            turn_id: format!("gemini-turn-{}", turns.len() + 1),
            role,
            text,
            reasoning,
            tool_name,
            tool_input_preview,
            tool_output_preview,
            timestamp_ms,
        });

        for (t_name, t_input, t_output) in tool_calls.into_iter().skip(1) {
            turns.push(ImportedTurn {
                turn_id: format!("gemini-turn-{}", turns.len() + 1),
                role: ImportedRole::Tool,
                text: String::new(),
                reasoning: None,
                tool_name: t_name,
                tool_input_preview: t_input,
                tool_output_preview: t_output,
                timestamp_ms,
            });
        }
    }

    fn has_gemini_structure(obj: &serde_json::Map<String, Value>, messages: &[Value]) -> bool {
        if obj.contains_key("sessionId") || obj.contains_key("projectHash") {
            return true;
        }
        messages.iter().any(|msg| {
            let Some(m) = msg.as_object() else {
                return false;
            };
            m.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("gemini"))
                || m.contains_key("parts")
                || m.contains_key("thoughts")
                || m.contains_key("toolCalls")
                || m.contains_key("tool_calls")
        })
    }

    fn parse_json_doc(content: &str) -> Result<ParsedDoc, ImportError> {
        let root: Value = serde_json::from_str(strip_utf8_bom(content))
            .map_err(|err| ImportError::ParseFailed(format!("invalid Gemini JSON: {err}")))?;
        let obj = root.as_object().ok_or_else(|| {
            ImportError::ParseFailed("Gemini JSON root must be object".to_owned())
        })?;

        if obj.contains_key("thread") {
            return Err(ImportError::UnsupportedFormat(
                "JSON document uses T3 Code 'thread' wrapper".to_owned(),
            ));
        }
        if obj.get("info").is_some_and(Value::is_object) {
            return Err(ImportError::UnsupportedFormat(
                "JSON document uses OpenCode 'info' wrapper".to_owned(),
            ));
        }

        let messages = obj
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ImportError::ParseFailed("Gemini JSON missing 'messages' array".to_owned())
            })?;
        if !Self::has_gemini_structure(obj, messages) {
            return Err(ImportError::UnsupportedFormat(
                "JSON document does not match Gemini CLI session structure".to_owned(),
            ));
        }

        let upstream_id = obj
            .get("sessionId")
            .or_else(|| obj.get("session_id"))
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cwd_hint = obj
            .get("cwd")
            .or_else(|| obj.get("working_dir"))
            .or_else(|| obj.get("projectHash"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !Self::is_sha256_hex(s))
            .map(str::to_owned);
        let title = obj
            .get("title")
            .or_else(|| obj.get("summary"))
            .and_then(Value::as_str)
            .map(str::to_owned);

        let mut turns = Vec::new();
        for msg in messages {
            if let Some(msg_obj) = msg.as_object() {
                Self::push_message_obj(msg_obj, &mut turns);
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

    fn parse_jsonl_doc(content: &str) -> Result<ParsedDoc, ImportError> {
        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut turns = Vec::new();
        let mut is_t3_export = false;

        let skipped_lines = parse_jsonl_tolerant(content, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "thread_meta" {
                is_t3_export = true;
                return;
            }
            if upstream_id.is_none() {
                upstream_id = obj
                    .get("sessionId")
                    .or_else(|| obj.get("session_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            if cwd_hint.is_none() {
                cwd_hint = obj
                    .get("cwd")
                    .or_else(|| obj.get("projectHash"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !Self::is_sha256_hex(s))
                    .map(str::to_owned);
            }
            if title.is_none() {
                title = obj
                    .get("title")
                    .or_else(|| obj.get("summary"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            if kind == "meta" || kind == "session_meta" || kind == "header" {
                if upstream_id.is_none() {
                    upstream_id = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                return;
            }
            Self::push_message_obj(obj, &mut turns);
        });

        if is_t3_export {
            return Err(ImportError::UnsupportedFormat(
                "JSONL document uses T3 Code 'thread_meta' format".to_owned(),
            ));
        }

        Ok(ParsedDoc {
            upstream_id,
            cwd_hint,
            title,
            turns,
            skipped_lines,
        })
    }
}

impl SessionImporter for GeminiCliImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::GeminiCli
    }

    fn display_name(&self) -> &'static str {
        "Gemini CLI"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        Some(GEMINI_CLI_NATIVE_DRIVER_ID)
    }

    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        let is_default_root = search_roots.is_empty();
        let roots = if is_default_root {
            Self::default_roots()
        } else {
            search_roots.to_vec()
        };

        let mut discovered = Vec::new();
        for root in roots {
            for path in walk_regular_files(&root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if discovered.len() >= MAX_DISCOVER_FILES {
                    return discovered;
                }
                if !Self::is_candidate_file(&path, is_default_root) {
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
            Self::parse_jsonl_doc(&content)?
        } else {
            Self::parse_json_doc(&content)?
        };

        build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            doc.title.as_deref(),
            doc.cwd_hint,
            doc.upstream_id,
            self.default_native_driver_id(),
            doc.turns,
            doc.skipped_lines,
        )
    }
}

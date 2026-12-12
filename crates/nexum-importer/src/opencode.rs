//! OpenCode (`~/.local/share/opencode/**/session/**/*.json` および export JSON) 読み取り専用セッションインポーター。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, build_conversation, build_discovered_file,
    default_home_dir, extract_text_from_value, parse_timestamp_ms, read_verified_file,
    strip_utf8_bom, value_to_preview, walk_regular_files,
};

/// OpenCode 用 Layer 2 ネイティブ再開ドライバー ID。
pub const OPENCODE_NATIVE_DRIVER_ID: &str = "acp:opencode";

/// OpenCode 会話ログの読み取り専用アダプター。
#[derive(Debug, Default, Clone, Copy)]
pub struct OpenCodeImporter;

impl OpenCodeImporter {
    fn default_roots() -> Vec<PathBuf> {
        default_home_dir()
            .map(|home| vec![home.join(".local").join("share").join("opencode")])
            .unwrap_or_default()
    }

    fn is_candidate_file(path: &Path, is_default_root: bool) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        if ext.as_deref() != Some("json") {
            return false;
        }
        if !is_default_root {
            return true;
        }
        path.components().any(|c| {
            c.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case("session")
        })
    }

    fn parse_role(raw: &str) -> Option<ImportedRole> {
        match raw.to_ascii_lowercase().as_str() {
            "user" => Some(ImportedRole::User),
            "assistant" | "model" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }
}

impl SessionImporter for OpenCodeImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Opencode
    }

    fn display_name(&self) -> &'static str {
        "OpenCode"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        Some(OPENCODE_NATIVE_DRIVER_ID)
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
        let root: Value = serde_json::from_str(strip_utf8_bom(&content))
            .map_err(|err| ImportError::ParseFailed(format!("invalid OpenCode JSON: {err}")))?;
        let obj = root.as_object().ok_or_else(|| {
            ImportError::ParseFailed("OpenCode JSON root must be object".to_owned())
        })?;

        if obj.contains_key("thread") {
            return Err(ImportError::UnsupportedFormat(
                "JSON document uses T3 Code 'thread' wrapper".to_owned(),
            ));
        }
        if obj.contains_key("sessionId") || obj.contains_key("projectHash") {
            return Err(ImportError::UnsupportedFormat(
                "JSON document uses Gemini CLI session metadata".to_owned(),
            ));
        }

        let has_top_info = obj.get("info").is_some_and(Value::is_object);
        let info = obj.get("info").and_then(Value::as_object).unwrap_or(obj);
        let upstream_id = info
            .get("id")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cwd_hint = info
            .get("directory")
            .or_else(|| info.get("cwd"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = info.get("title").and_then(Value::as_str).map(str::to_owned);

        let messages = obj
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ImportError::ParseFailed("OpenCode JSON missing 'messages' array".to_owned())
            })?;

        let has_opencode_messages = messages.iter().any(|msg| {
            msg.as_object().is_some_and(|m| {
                m.get("info").is_some_and(Value::is_object)
                    || m.get("parts").is_some_and(Value::is_array)
            })
        });
        if !has_top_info && !has_opencode_messages {
            return Err(ImportError::UnsupportedFormat(
                "JSON document does not match OpenCode session structure".to_owned(),
            ));
        }

        let mut turns = Vec::new();
        for msg in messages {
            let Some(msg_obj) = msg.as_object() else {
                continue;
            };
            let msg_info = msg_obj
                .get("info")
                .and_then(Value::as_object)
                .unwrap_or(msg_obj);
            let Some(role_raw) = msg_info
                .get("role")
                .or_else(|| msg_obj.get("role"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(role) = Self::parse_role(role_raw) else {
                continue;
            };
            let timestamp_ms = msg_info
                .get("time_created")
                .or_else(|| msg_info.get("time").and_then(|t| t.get("created")))
                .or_else(|| msg_info.get("created_at"))
                .and_then(parse_timestamp_ms);

            let mut text_parts = Vec::new();
            let mut reasoning_parts = Vec::new();
            let mut tool_calls: Vec<(Option<String>, Option<String>, Option<String>)> = Vec::new();

            if let Some(parts) = msg_obj.get("parts").and_then(Value::as_array) {
                for part in parts {
                    let Some(p_obj) = part.as_object() else {
                        continue;
                    };
                    let p_type = p_obj.get("type").and_then(Value::as_str).unwrap_or("");
                    match p_type {
                        "text" => {
                            if let Some(t) = p_obj.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                text_parts.push(t.to_owned());
                            }
                        }
                        "reasoning" | "thinking" => {
                            if let Some(r) = p_obj
                                .get("text")
                                .or_else(|| p_obj.get("reasoning"))
                                .and_then(Value::as_str)
                                && !r.trim().is_empty()
                            {
                                reasoning_parts.push(r.trim().to_owned());
                            }
                        }
                        "tool" | "tool-invocation" => {
                            let name = p_obj
                                .get("tool")
                                .or_else(|| p_obj.get("name"))
                                .or_else(|| {
                                    p_obj
                                        .get("toolInvocation")
                                        .and_then(|ti| ti.get("toolName"))
                                })
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let state = p_obj.get("state").and_then(Value::as_object);
                            let input = state
                                .and_then(|s| s.get("input"))
                                .or_else(|| p_obj.get("input"))
                                .or_else(|| {
                                    p_obj.get("toolInvocation").and_then(|ti| ti.get("args"))
                                })
                                .and_then(value_to_preview);
                            let output = state
                                .and_then(|s| s.get("output"))
                                .or_else(|| p_obj.get("output"))
                                .or_else(|| {
                                    p_obj.get("toolInvocation").and_then(|ti| ti.get("result"))
                                })
                                .and_then(value_to_preview);
                            if name.is_some() || input.is_some() || output.is_some() {
                                tool_calls.push((name, input, output));
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some(content_val) = msg_obj.get("content") {
                let raw_text = extract_text_from_value(content_val);
                if !raw_text.is_empty() {
                    text_parts.push(raw_text);
                }
            }

            let text = text_parts.join("\n");
            let reasoning = if reasoning_parts.is_empty() {
                None
            } else {
                Some(reasoning_parts.join("\n"))
            };

            if text.trim().is_empty() && reasoning.is_none() && tool_calls.is_empty() {
                continue;
            }

            let (tool_name, tool_input_preview, tool_output_preview) =
                tool_calls.first().cloned().unwrap_or((None, None, None));

            turns.push(ImportedTurn {
                turn_id: format!("opencode-turn-{}", turns.len() + 1),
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
                    turn_id: format!("opencode-turn-{}", turns.len() + 1),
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

        build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            title.as_deref(),
            cwd_hint,
            upstream_id,
            self.default_native_driver_id(),
            turns,
            0,
        )
    }
}

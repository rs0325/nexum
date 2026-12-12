//! Codex (`~/.codex/sessions/**/*.jsonl`) 読み取り専用セッションインポーター。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, build_conversation, build_discovered_file,
    default_home_dir, extract_text_from_value, parse_jsonl_tolerant, parse_timestamp_ms,
    read_verified_file, value_to_preview, walk_regular_files,
};

/// Codex 用 Layer 2 ネイティブ再開ドライバー ID。
pub const CODEX_NATIVE_DRIVER_ID: &str = "acp:codex";

/// Codex 会話ログの読み取り専用アダプター。
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexImporter;

impl CodexImporter {
    fn default_roots() -> Vec<PathBuf> {
        default_home_dir()
            .map(|home| vec![home.join(".codex").join("sessions")])
            .unwrap_or_default()
    }

    fn is_candidate_file(path: &Path) -> bool {
        matches!(
            path.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("jsonl")
        )
    }

    fn parse_role(raw: &str) -> Option<ImportedRole> {
        match raw.to_ascii_lowercase().as_str() {
            "user" => Some(ImportedRole::User),
            "assistant" | "model" => Some(ImportedRole::Assistant),
            "system" | "developer" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn extract_summary_text(value: &Value) -> Option<String> {
        match value {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            Value::Array(items) => {
                let mut parts = Vec::new();
                for item in items {
                    if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                        parts.push(s.trim().to_owned());
                    } else if let Some(obj) = item.as_object() {
                        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                        if matches!(kind, "summary_text" | "text" | "")
                            && let Some(t) = obj
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        {
                            parts.push(t.trim().to_owned());
                        }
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

    fn extract_reasoning_from_content(value: &Value) -> Option<String> {
        let items = value.as_array()?;
        let mut parts = Vec::new();
        for item in items {
            if let Some(obj) = item.as_object() {
                let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "reasoning" | "thinking" | "summary_text")
                    && let Some(text) = obj
                        .get("text")
                        .or_else(|| obj.get("summary"))
                        .and_then(Self::extract_summary_text)
                {
                    parts.push(text);
                }
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }

    fn parse_value(
        val: &Value,
        upstream_id: &mut Option<String>,
        cwd_hint: &mut Option<String>,
        turns: &mut Vec<ImportedTurn>,
    ) {
        let obj = match val.as_object() {
            Some(o) => o,
            None => return,
        };
        let line_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let ts_ms = obj.get("timestamp").and_then(parse_timestamp_ms);
        let payload = obj.get("payload").and_then(Value::as_object);

        match line_type {
            "session_meta" => {
                if upstream_id.is_none() {
                    *upstream_id = payload
                        .and_then(|p| p.get("id"))
                        .or_else(|| obj.get("id"))
                        .or_else(|| obj.get("session_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                if cwd_hint.is_none() {
                    *cwd_hint = payload
                        .and_then(|p| p.get("cwd"))
                        .or_else(|| obj.get("cwd"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
            }
            "turn_context" => {
                if cwd_hint.is_none() {
                    *cwd_hint = payload
                        .and_then(|p| p.get("cwd"))
                        .or_else(|| obj.get("cwd"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
            }
            "response_item" | "event_msg" => {
                let target = payload.unwrap_or(obj);
                let inner_type = target.get("type").and_then(Value::as_str).unwrap_or("");

                if inner_type == "function_call" {
                    let tool_name = target
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let tool_input_preview = target
                        .get("arguments")
                        .or_else(|| target.get("input"))
                        .and_then(value_to_preview);
                    turns.push(ImportedTurn {
                        turn_id: format!("codex-turn-{}", turns.len() + 1),
                        role: ImportedRole::Tool,
                        text: String::new(),
                        reasoning: None,
                        tool_name,
                        tool_input_preview,
                        tool_output_preview: None,
                        timestamp_ms: ts_ms,
                    });
                    return;
                }

                if inner_type == "function_call_output" {
                    let tool_output_preview = target
                        .get("output")
                        .or_else(|| target.get("result"))
                        .and_then(value_to_preview);
                    turns.push(ImportedTurn {
                        turn_id: format!("codex-turn-{}", turns.len() + 1),
                        role: ImportedRole::Tool,
                        text: tool_output_preview.clone().unwrap_or_default(),
                        reasoning: None,
                        tool_name: target
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        tool_input_preview: None,
                        tool_output_preview,
                        timestamp_ms: ts_ms,
                    });
                    return;
                }

                if inner_type == "user_message" {
                    let text = target
                        .get("message")
                        .or_else(|| target.get("text"))
                        .or_else(|| target.get("content"))
                        .map(extract_text_from_value)
                        .unwrap_or_default();
                    if !text.trim().is_empty() {
                        turns.push(ImportedTurn {
                            turn_id: format!("codex-turn-{}", turns.len() + 1),
                            role: ImportedRole::User,
                            text,
                            reasoning: None,
                            tool_name: None,
                            tool_input_preview: None,
                            tool_output_preview: None,
                            timestamp_ms: ts_ms,
                        });
                    }
                    return;
                }

                if inner_type == "agent_message" {
                    let text = target
                        .get("message")
                        .or_else(|| target.get("text"))
                        .or_else(|| target.get("content"))
                        .map(extract_text_from_value)
                        .unwrap_or_default();
                    if !text.trim().is_empty() {
                        turns.push(ImportedTurn {
                            turn_id: format!("codex-turn-{}", turns.len() + 1),
                            role: ImportedRole::Assistant,
                            text,
                            reasoning: None,
                            tool_name: None,
                            tool_input_preview: None,
                            tool_output_preview: None,
                            timestamp_ms: ts_ms,
                        });
                    }
                    return;
                }

                if inner_type == "agent_reasoning" || inner_type == "reasoning" {
                    let reasoning = target
                        .get("text")
                        .or_else(|| target.get("summary"))
                        .or_else(|| target.get("reasoning"))
                        .and_then(Self::extract_summary_text);
                    if let Some(r) = reasoning {
                        turns.push(ImportedTurn {
                            turn_id: format!("codex-turn-{}", turns.len() + 1),
                            role: ImportedRole::Assistant,
                            text: String::new(),
                            reasoning: Some(r),
                            tool_name: None,
                            tool_input_preview: None,
                            tool_output_preview: None,
                            timestamp_ms: ts_ms,
                        });
                    }
                    return;
                }

                if let Some(role) = target
                    .get("role")
                    .and_then(Value::as_str)
                    .and_then(Self::parse_role)
                {
                    let content_val = target.get("content");
                    let text = content_val.map(extract_text_from_value).unwrap_or_default();
                    let reasoning = target
                        .get("reasoning")
                        .or_else(|| target.get("thinking"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| content_val.and_then(Self::extract_reasoning_from_content));
                    if !text.trim().is_empty() || reasoning.is_some() {
                        turns.push(ImportedTurn {
                            turn_id: format!("codex-turn-{}", turns.len() + 1),
                            role,
                            text,
                            reasoning,
                            tool_name: None,
                            tool_input_preview: None,
                            tool_output_preview: None,
                            timestamp_ms: ts_ms,
                        });
                    }
                }
            }
            "function_call" => {
                let tool_name = obj.get("name").and_then(Value::as_str).map(str::to_owned);
                let tool_input_preview = obj
                    .get("arguments")
                    .or_else(|| obj.get("input"))
                    .and_then(value_to_preview);
                turns.push(ImportedTurn {
                    turn_id: format!("codex-turn-{}", turns.len() + 1),
                    role: ImportedRole::Tool,
                    text: String::new(),
                    reasoning: None,
                    tool_name,
                    tool_input_preview,
                    tool_output_preview: None,
                    timestamp_ms: ts_ms,
                });
            }
            "function_call_output" => {
                let tool_output_preview = obj
                    .get("output")
                    .or_else(|| obj.get("result"))
                    .and_then(value_to_preview);
                turns.push(ImportedTurn {
                    turn_id: format!("codex-turn-{}", turns.len() + 1),
                    role: ImportedRole::Tool,
                    text: tool_output_preview.clone().unwrap_or_default(),
                    reasoning: None,
                    tool_name: obj.get("name").and_then(Value::as_str).map(str::to_owned),
                    tool_input_preview: None,
                    tool_output_preview,
                    timestamp_ms: ts_ms,
                });
            }
            _ => {
                if let Some(role) = obj
                    .get("role")
                    .and_then(Value::as_str)
                    .and_then(Self::parse_role)
                {
                    let content_val = obj.get("content");
                    let text = content_val.map(extract_text_from_value).unwrap_or_default();
                    let reasoning = obj
                        .get("reasoning")
                        .or_else(|| obj.get("thinking"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| content_val.and_then(Self::extract_reasoning_from_content));
                    if !text.trim().is_empty() || reasoning.is_some() {
                        turns.push(ImportedTurn {
                            turn_id: format!("codex-turn-{}", turns.len() + 1),
                            role,
                            text,
                            reasoning,
                            tool_name: None,
                            tool_input_preview: None,
                            tool_output_preview: None,
                            timestamp_ms: ts_ms,
                        });
                    }
                }
            }
        }
    }
}

impl SessionImporter for CodexImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Codex
    }

    fn display_name(&self) -> &'static str {
        "Codex CLI"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        Some(CODEX_NATIVE_DRIVER_ID)
    }

    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        let roots = if search_roots.is_empty() {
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
        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut turns: Vec<ImportedTurn> = Vec::new();

        let skipped_lines = parse_jsonl_tolerant(&content, |_, val| {
            Self::parse_value(&val, &mut upstream_id, &mut cwd_hint, &mut turns);
        });

        build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            None,
            cwd_hint,
            upstream_id,
            self.default_native_driver_id(),
            turns,
            skipped_lines,
        )
    }
}

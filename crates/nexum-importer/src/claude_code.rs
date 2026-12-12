//! Claude Code (`~/.claude/projects/**/*.jsonl`) 読み取り専用セッションインポーター。

use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, MAX_TOOL_PREVIEW_CHARS, build_conversation,
    build_discovered_file, default_home_dir, extract_text_from_value, parse_jsonl_tolerant,
    parse_timestamp_ms, read_verified_file, truncate_chars, value_to_preview, walk_regular_files,
};

/// Claude Code 用 Layer 2 ネイティブ再開ドライバー ID。
pub const CLAUDE_CODE_NATIVE_DRIVER_ID: &str = "claude-cli";

/// Claude Code 会話ログの読み取り専用アダプター。
#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeCodeImporter;

type ToolUseEntry = (Option<String>, Option<String>);

struct ParsedClaudeContent {
    text: String,
    reasoning: Option<String>,
    tool_uses: Vec<ToolUseEntry>,
    tool_results: Vec<String>,
}

impl ClaudeCodeImporter {
    fn default_roots() -> Vec<PathBuf> {
        default_home_dir()
            .map(|home| vec![home.join(".claude").join("projects")])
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
            "assistant" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn parse_message_content(content: &Value) -> ParsedClaudeContent {
        if let Some(s) = content.as_str() {
            return ParsedClaudeContent {
                text: s.to_owned(),
                reasoning: None,
                tool_uses: Vec::new(),
                tool_results: Vec::new(),
            };
        }
        let Some(items) = content.as_array() else {
            return ParsedClaudeContent {
                text: String::new(),
                reasoning: None,
                tool_uses: Vec::new(),
                tool_results: Vec::new(),
            };
        };

        let mut text_parts = Vec::new();
        let mut thinking_parts = Vec::new();
        let mut tool_uses: Vec<ToolUseEntry> = Vec::new();
        let mut tool_results: Vec<String> = Vec::new();

        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(t) = obj.get("text").and_then(Value::as_str)
                        && !t.is_empty()
                    {
                        text_parts.push(t.to_owned());
                    }
                }
                "thinking" => {
                    if let Some(t) = obj.get("thinking").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        thinking_parts.push(t.trim().to_owned());
                    }
                }
                "tool_use" => {
                    let name = obj.get("name").and_then(Value::as_str).map(str::to_owned);
                    let input = obj.get("input").and_then(value_to_preview);
                    if name.is_some() || input.is_some() {
                        tool_uses.push((name, input));
                    }
                }
                "tool_result" => {
                    if let Some(out) = obj.get("content").and_then(|c| {
                        let txt = extract_text_from_value(c);
                        let trimmed = txt.trim();
                        if trimmed.is_empty() {
                            value_to_preview(c)
                        } else {
                            Some(truncate_chars(trimmed, MAX_TOOL_PREVIEW_CHARS))
                        }
                    }) {
                        tool_results.push(out);
                    }
                }
                _ => {}
            }
        }

        let reasoning = if thinking_parts.is_empty() {
            None
        } else {
            Some(thinking_parts.join("\n"))
        };
        ParsedClaudeContent {
            text: text_parts.join("\n"),
            reasoning,
            tool_uses,
            tool_results,
        }
    }
}

impl SessionImporter for ClaudeCodeImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::ClaudeCode
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        Some(CLAUDE_CODE_NATIVE_DRIVER_ID)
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
            let Some(obj) = val.as_object() else {
                return;
            };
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
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }

            let line_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            let Some(role) = Self::parse_role(line_type) else {
                return;
            };
            let Some(message) = obj.get("message").and_then(Value::as_object) else {
                return;
            };
            let Some(msg_content) = message.get("content") else {
                return;
            };

            let parsed = Self::parse_message_content(msg_content);
            let ParsedClaudeContent {
                text,
                reasoning,
                tool_uses,
                tool_results,
            } = parsed;
            let timestamp_ms = obj.get("timestamp").and_then(parse_timestamp_ms);

            if text.trim().is_empty()
                && reasoning.is_none()
                && tool_uses.is_empty()
                && tool_results.is_empty()
            {
                return;
            }

            let first_tool = tool_uses.first().cloned().unwrap_or((None, None));
            let first_output = tool_results.first().cloned();
            let effective_role = if role == ImportedRole::User
                && text.trim().is_empty()
                && reasoning.is_none()
                && first_output.is_some()
            {
                ImportedRole::Tool
            } else {
                role
            };

            turns.push(ImportedTurn {
                turn_id: format!("claude-turn-{}", turns.len() + 1),
                role: effective_role,
                text,
                reasoning,
                tool_name: first_tool.0,
                tool_input_preview: first_tool.1,
                tool_output_preview: first_output,
                timestamp_ms,
            });

            let extra_count = tool_uses.len().max(tool_results.len());
            for i in 1..extra_count {
                let (t_name, t_input) = tool_uses.get(i).cloned().unwrap_or((None, None));
                let t_output = tool_results.get(i).cloned();
                turns.push(ImportedTurn {
                    turn_id: format!("claude-turn-{}", turns.len() + 1),
                    role: ImportedRole::Tool,
                    text: String::new(),
                    reasoning: None,
                    tool_name: t_name,
                    tool_input_preview: t_input,
                    tool_output_preview: t_output,
                    timestamp_ms,
                });
            }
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

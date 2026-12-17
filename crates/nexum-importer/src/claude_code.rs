//! Claude Code (`~/.claude/projects/**/*.jsonl`) 読み取り専用セッションインポーター。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedRole, ImportedSessionBundle, ImportedTurn, SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, FAST_SCAN_BYTES, MAX_DISCOVER_FILES, MAX_TITLE_CHARS,
    MAX_TOOL_PREVIEW_CHARS, PER_SOURCE_DISCOVER_CAP, build_conversation, dedup_paths,
    extract_non_empty_str, extract_normalized_effort, extract_sanitized_model,
    extract_text_from_value, make_source_session_key, normalize_display_hint, parse_jsonl_tolerant,
    parse_timestamp_ms, read_file_head_and_tail, read_verified_file, sanitize_upstream_session_id,
    truncate_chars, value_to_preview, walk_regular_files,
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

/// 環境変数参照を注入可能な Claude Code 既定探索ルート解決（3OS 決定論的テスト対応）。
pub fn resolve_default_roots_with_env<F>(get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut roots = Vec::new();
    if let Some(cfg) = get_env("CLAUDE_CONFIG_DIR").filter(|s| !s.trim().is_empty()) {
        roots.push(PathBuf::from(cfg.trim()).join("projects"));
    }
    let home = get_env("USERPROFILE")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| get_env("HOME").filter(|s| !s.trim().is_empty()))
        .map(|s| PathBuf::from(s.trim()));
    if let Some(h) = home {
        roots.push(h.join(".claude").join("projects"));
        roots.push(h.join(".config").join("claude").join("projects"));
    }
    dedup_paths(roots)
}

impl ClaudeCodeImporter {
    fn default_roots() -> Vec<PathBuf> {
        resolve_default_roots_with_env(|k| std::env::var(k).ok())
    }

    fn is_other_tool_line(obj: &serde_json::Map<String, Value>) -> bool {
        obj.contains_key("step_index")
            || obj.contains_key("conversation_id")
            || obj.contains_key("conversationId")
            || obj.get("kind").is_some_and(Value::is_number)
    }

    fn fast_scan_candidate(&self, path: &Path) -> Option<DiscoveredSessionCandidate> {
        let (canonical, head_text, _tail, file_size, modified_at_ms) =
            read_file_head_and_tail(path, FAST_SCAN_BYTES, 0).ok()?;

        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut first_user_line: Option<String> = None;
        let mut has_claude_message = false;
        let mut saw_other = false;

        parse_jsonl_tolerant(&head_text, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            if Self::is_other_tool_line(obj) {
                saw_other = true;
                return;
            }
            if upstream_id.is_none() {
                upstream_id = extract_non_empty_str(obj, &["sessionId", "session_id"]);
            }
            if cwd_hint.is_none() {
                cwd_hint = extract_non_empty_str(obj, &["cwd"]);
            }
            if title.is_none() && obj.get("type").and_then(Value::as_str) == Some("summary") {
                title = extract_non_empty_str(obj, &["summary", "title"]);
            }
            let line_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if let Some(role) = Self::parse_role(line_type)
                && let Some(message) = obj.get("message").and_then(Value::as_object)
                && let Some(msg_content) = message.get("content")
            {
                let parsed = Self::parse_message_content(msg_content);
                if !parsed.text.trim().is_empty()
                    || parsed.reasoning.is_some()
                    || !parsed.tool_uses.is_empty()
                    || !parsed.tool_results.is_empty()
                {
                    has_claude_message = true;
                    if first_user_line.is_none()
                        && role == ImportedRole::User
                        && let Some(line) = parsed
                            .text
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .map(str::trim)
                    {
                        first_user_line = Some(truncate_chars(line, MAX_TITLE_CHARS));
                    }
                }
            }
        });

        if saw_other {
            return None;
        }
        if !has_claude_message {
            // 1 行目にメタデータがあり 2 行目の巨大ターン (> 64 KiB) で先頭チャンクのターン数が 0 になった場合はフルパースへフォールバック
            if file_size > FAST_SCAN_BYTES as u64 && (upstream_id.is_some() || title.is_some()) {
                let conv = self.parse_file(&canonical).ok()?;
                return Some(DiscoveredSessionCandidate {
                    file: DiscoveredSourceFile {
                        source_kind: ImportSourceKind::ClaudeCode,
                        path: canonical,
                        source_display_hint: conv.source_display_hint,
                        source_session_key: conv.source_session_key,
                        title: Some(conv.title),
                        cwd_hint: conv.cwd_hint,
                        file_size_bytes: file_size,
                        modified_at_ms,
                    },
                    worktree_path_hint: None,
                    source_provider_hint: Some(CLAUDE_CODE_NATIVE_DRIVER_ID.to_owned()),
                    native_resume_driver_id: conv.native_resume_driver_id,
                    native_resume_available: conv.native_resume_supported,
                    estimated_turn_count: Some(conv.turns.len() as u32),
                });
            }
            return None;
        }

        let sanitized_id = sanitize_upstream_session_id(upstream_id);
        let Some(id) = sanitized_id else {
            let conv = self.parse_file(&canonical).ok()?;
            return Some(DiscoveredSessionCandidate {
                file: DiscoveredSourceFile {
                    source_kind: ImportSourceKind::ClaudeCode,
                    path: canonical,
                    source_display_hint: conv.source_display_hint,
                    source_session_key: conv.source_session_key,
                    title: Some(conv.title),
                    cwd_hint: conv.cwd_hint,
                    file_size_bytes: file_size,
                    modified_at_ms,
                },
                worktree_path_hint: None,
                source_provider_hint: Some(CLAUDE_CODE_NATIVE_DRIVER_ID.to_owned()),
                native_resume_driver_id: conv.native_resume_driver_id,
                native_resume_available: conv.native_resume_supported,
                estimated_turn_count: Some(conv.turns.len() as u32),
            });
        };

        let display_hint = normalize_display_hint(&canonical);
        let resolved_title = title
            .map(|t| truncate_chars(t.trim(), MAX_TITLE_CHARS))
            .or(first_user_line)
            .or_else(|| Some(display_hint.clone()));

        Some(DiscoveredSessionCandidate {
            file: DiscoveredSourceFile {
                source_kind: ImportSourceKind::ClaudeCode,
                path: canonical,
                source_display_hint: display_hint,
                source_session_key: make_source_session_key(
                    ImportSourceKind::ClaudeCode,
                    Some(&id),
                    "",
                ),
                title: resolved_title,
                cwd_hint,
                file_size_bytes: file_size,
                modified_at_ms,
            },
            worktree_path_hint: None,
            source_provider_hint: Some(CLAUDE_CODE_NATIVE_DRIVER_ID.to_owned()),
            native_resume_driver_id: Some(CLAUDE_CODE_NATIVE_DRIVER_ID.to_owned()),
            native_resume_available: true,
            estimated_turn_count: None,
        })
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
    fn is_synthetic_model(model: &str) -> bool {
        let lower = model.trim().to_ascii_lowercase();
        lower == "<synthetic>" || (lower.starts_with('<') && lower.ends_with('>'))
    }

    fn extract_model_and_effort_from_record(
        obj: &serde_json::Map<String, Value>,
        model_hint: &mut Option<String>,
        reasoning_effort_hint: &mut Option<String>,
    ) {
        let message_obj = obj.get("message").and_then(Value::as_object);
        let candidate_model = message_obj
            .and_then(|m| extract_sanitized_model(m, &["model"]))
            .or_else(|| extract_sanitized_model(obj, &["model"]));
        if let Some(m) = candidate_model
            && !Self::is_synthetic_model(&m)
        {
            *model_hint = Some(m);
        }

        const EFFORT_KEYS: &[&str] = &[
            "effort",
            "reasoning_effort",
            "reasoningEffort",
            "thinkingEffort",
            "thinking_effort",
            "thinkingLevel",
            "thinking_level",
        ];
        let candidate_effort = extract_normalized_effort(obj, EFFORT_KEYS)
            .or_else(|| {
                obj.get("thinking")
                    .and_then(Value::as_object)
                    .and_then(|t| extract_normalized_effort(t, &["level", "effort"]))
            })
            .or_else(|| {
                message_obj.and_then(|m| {
                    extract_normalized_effort(m, EFFORT_KEYS).or_else(|| {
                        m.get("thinking")
                            .and_then(Value::as_object)
                            .and_then(|t| extract_normalized_effort(t, &["level", "effort"]))
                    })
                })
            });
        if let Some(e) = candidate_effort {
            *reasoning_effort_hint = Some(e);
        }
    }

    fn parse_bundle_internal(&self, path: &Path) -> Result<ImportedSessionBundle, ImportError> {
        let (canonical, content, digest) = read_verified_file(path)?;
        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut model_hint: Option<String> = None;
        let mut reasoning_effort_hint: Option<String> = None;
        let mut turns: Vec<ImportedTurn> = Vec::new();
        let mut saw_other = false;

        let skipped_lines = parse_jsonl_tolerant(&content, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            if Self::is_other_tool_line(obj) {
                saw_other = true;
                return;
            }
            Self::extract_model_and_effort_from_record(
                obj,
                &mut model_hint,
                &mut reasoning_effort_hint,
            );
            if title.is_none() && obj.get("type").and_then(Value::as_str) == Some("summary") {
                title = extract_non_empty_str(obj, &["summary", "title"]);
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

        if saw_other {
            return Err(ImportError::UnsupportedFormat(
                "JSONL document matches another tool format".to_owned(),
            ));
        }

        let conversation = build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            title.as_deref(),
            cwd_hint,
            upstream_id,
            self.default_native_driver_id(),
            turns,
            skipped_lines,
        )?;
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: Some(CLAUDE_CODE_NATIVE_DRIVER_ID.to_owned()),
            model_hint,
            reasoning_effort_hint,
        })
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
        let mut discovered = Vec::new();
        for root in roots {
            for path in walk_regular_files(&root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if discovered.len() >= limit {
                    return discovered;
                }
                if !Self::is_candidate_file(&path) {
                    continue;
                }
                if let Some(cand) = self.fast_scan_candidate(&path)
                    && seen_keys.insert(cand.file.source_session_key.clone())
                {
                    discovered.push(cand);
                }
            }
        }
        discovered
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        Ok(self.parse_bundle_internal(path)?.conversation)
    }

    fn parse_session(
        &self,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let bundle = self.parse_bundle_internal(path)?;
        if let Some(expected_key) = source_session_key.map(str::trim).filter(|s| !s.is_empty())
            && bundle.conversation.source_session_key != expected_key
        {
            return Err(ImportError::ParseFailed(format!(
                "requested source_session_key '{expected_key}' did not match '{}'",
                bundle.conversation.source_session_key
            )));
        }
        Ok(bundle)
    }
}

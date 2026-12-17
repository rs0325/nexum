//! Codex (`~/.codex/sessions/**/*.jsonl`) 読み取り専用セッションインポーター。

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
    PER_SOURCE_DISCOVER_CAP, build_conversation, dedup_paths, extract_normalized_effort,
    extract_sanitized_model, extract_text_from_value, make_source_session_key,
    normalize_display_hint, parse_jsonl_tolerant, parse_timestamp_ms, read_file_head_and_tail,
    read_verified_file, sanitize_upstream_session_id, truncate_chars, value_to_preview,
    walk_regular_files,
};

/// Codex 用 Layer 2 ネイティブ再開ドライバー ID。
pub const CODEX_NATIVE_DRIVER_ID: &str = "acp:codex";

/// Codex 会話ログの読み取り専用アダプター。
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexImporter;

/// 環境変数参照を注入可能な Codex 既定探索ルート解決（3OS 決定論的テスト対応）。
pub fn resolve_default_roots_with_env<F>(get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut roots = Vec::new();
    if let Some(base) = get_env("CODEX_HOME").filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(base.trim());
        roots.push(p.join("sessions"));
        roots.push(p.join("archived_sessions"));
    }
    let home = get_env("USERPROFILE")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| get_env("HOME").filter(|s| !s.trim().is_empty()))
        .map(|s| PathBuf::from(s.trim()));
    if let Some(h) = home {
        let codex_dir = h.join(".codex");
        roots.push(codex_dir.join("sessions"));
        roots.push(codex_dir.join("archived_sessions"));
    }
    dedup_paths(roots)
}

impl CodexImporter {
    fn default_roots() -> Vec<PathBuf> {
        resolve_default_roots_with_env(|k| std::env::var(k).ok())
    }

    fn is_other_tool_line(obj: &serde_json::Map<String, Value>) -> bool {
        if obj.contains_key("step_index")
            || obj.contains_key("conversation_id")
            || obj.contains_key("conversationId")
            || obj.get("kind").is_some_and(Value::is_number)
            || obj.contains_key("projectHash")
        {
            return true;
        }
        let line_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        matches!(line_type, "thread_meta")
    }

    fn fast_scan_candidate(&self, path: &Path) -> Option<DiscoveredSessionCandidate> {
        let (canonical, head_text, _tail, file_size, modified_at_ms) =
            read_file_head_and_tail(path, FAST_SCAN_BYTES, 0).ok()?;

        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut turns: Vec<ImportedTurn> = Vec::new();
        let mut saw_other = false;
        let mut saw_codex_meta = false;

        parse_jsonl_tolerant(&head_text, |_, val| {
            if let Some(obj) = val.as_object() {
                if Self::is_other_tool_line(obj) {
                    saw_other = true;
                    return;
                }
                if matches!(
                    obj.get("type").and_then(Value::as_str),
                    Some("session_meta" | "turn_context")
                ) {
                    saw_codex_meta = true;
                }
            }
            Self::parse_value(
                &val,
                &mut upstream_id,
                &mut cwd_hint,
                &mut None,
                &mut None,
                &mut turns,
            );
        });

        if saw_other {
            return None;
        }
        if turns.is_empty() {
            // 1 行目に session_meta 等があり 2 行目の巨大ターン (> 64 KiB) で先頭チャンクのターン数が 0 になった場合はフルパースへフォールバック
            if file_size > FAST_SCAN_BYTES as u64 && (saw_codex_meta || upstream_id.is_some()) {
                let conv = self.parse_file(&canonical).ok()?;
                return Some(DiscoveredSessionCandidate {
                    file: DiscoveredSourceFile {
                        source_kind: ImportSourceKind::Codex,
                        path: canonical,
                        source_display_hint: conv.source_display_hint,
                        source_session_key: conv.source_session_key,
                        title: Some(conv.title),
                        cwd_hint: conv.cwd_hint,
                        file_size_bytes: file_size,
                        modified_at_ms,
                    },
                    worktree_path_hint: None,
                    source_provider_hint: Some(CODEX_NATIVE_DRIVER_ID.to_owned()),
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
                    source_kind: ImportSourceKind::Codex,
                    path: canonical,
                    source_display_hint: conv.source_display_hint,
                    source_session_key: conv.source_session_key,
                    title: Some(conv.title),
                    cwd_hint: conv.cwd_hint,
                    file_size_bytes: file_size,
                    modified_at_ms,
                },
                worktree_path_hint: None,
                source_provider_hint: Some(CODEX_NATIVE_DRIVER_ID.to_owned()),
                native_resume_driver_id: conv.native_resume_driver_id,
                native_resume_available: conv.native_resume_supported,
                estimated_turn_count: Some(conv.turns.len() as u32),
            });
        };

        let display_hint = normalize_display_hint(&canonical);
        let title = turns
            .iter()
            .find(|t| t.role == ImportedRole::User && !t.text.trim().is_empty())
            .or_else(|| turns.iter().find(|t| !t.text.trim().is_empty()))
            .and_then(|t| t.text.lines().find(|l| !l.trim().is_empty()))
            .map(|l| truncate_chars(l.trim(), MAX_TITLE_CHARS))
            .or_else(|| Some(display_hint.clone()));

        Some(DiscoveredSessionCandidate {
            file: DiscoveredSourceFile {
                source_kind: ImportSourceKind::Codex,
                path: canonical,
                source_display_hint: display_hint,
                source_session_key: make_source_session_key(ImportSourceKind::Codex, Some(&id), ""),
                title,
                cwd_hint,
                file_size_bytes: file_size,
                modified_at_ms,
            },
            worktree_path_hint: None,
            source_provider_hint: Some(CODEX_NATIVE_DRIVER_ID.to_owned()),
            native_resume_driver_id: Some(CODEX_NATIVE_DRIVER_ID.to_owned()),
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

    fn extract_model_and_effort_from_codex_obj(
        obj: &serde_json::Map<String, Value>,
        model_hint: &mut Option<String>,
        reasoning_effort_hint: &mut Option<String>,
    ) {
        if let Some(m) = extract_sanitized_model(obj, &["model", "model_id", "modelId"]) {
            *model_hint = Some(m);
        } else if let Some(m) = obj
            .get("collaboration_mode")
            .and_then(|cm| cm.get("settings"))
            .and_then(Value::as_object)
            .and_then(|s| extract_sanitized_model(s, &["model", "model_id"]))
        {
            *model_hint = Some(m);
        }

        if let Some(e) =
            extract_normalized_effort(obj, &["effort", "reasoning_effort", "reasoningEffort"])
                .or_else(|| {
                    obj.get("collaboration_mode")
                        .and_then(|cm| cm.get("settings"))
                        .and_then(Value::as_object)
                        .and_then(|s| {
                            extract_normalized_effort(
                                s,
                                &["reasoning_effort", "effort", "reasoningEffort"],
                            )
                        })
                })
                .or_else(|| {
                    obj.get("reasoning")
                        .and_then(Value::as_object)
                        .and_then(|r| extract_normalized_effort(r, &["effort", "level"]))
                })
        {
            *reasoning_effort_hint = Some(e);
        }
    }

    fn parse_value(
        val: &Value,
        upstream_id: &mut Option<String>,
        cwd_hint: &mut Option<String>,
        model_hint: &mut Option<String>,
        reasoning_effort_hint: &mut Option<String>,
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
                Self::extract_model_and_effort_from_codex_obj(
                    obj,
                    model_hint,
                    reasoning_effort_hint,
                );
                if let Some(p) = payload {
                    Self::extract_model_and_effort_from_codex_obj(
                        p,
                        model_hint,
                        reasoning_effort_hint,
                    );
                }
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
                Self::extract_model_and_effort_from_codex_obj(
                    obj,
                    model_hint,
                    reasoning_effort_hint,
                );
                if let Some(p) = payload {
                    Self::extract_model_and_effort_from_codex_obj(
                        p,
                        model_hint,
                        reasoning_effort_hint,
                    );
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
            "response_item" | "event_msg" => {
                let target = payload.unwrap_or(obj);
                if line_type == "event_msg" {
                    Self::extract_model_and_effort_from_codex_obj(
                        target,
                        model_hint,
                        reasoning_effort_hint,
                    );
                }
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
    fn parse_bundle_internal(&self, path: &Path) -> Result<ImportedSessionBundle, ImportError> {
        let (canonical, content, digest) = read_verified_file(path)?;
        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut model_hint: Option<String> = None;
        let mut reasoning_effort_hint: Option<String> = None;
        let mut turns: Vec<ImportedTurn> = Vec::new();
        let mut saw_other = false;

        let skipped_lines = parse_jsonl_tolerant(&content, |_, val| {
            if let Some(obj) = val.as_object()
                && Self::is_other_tool_line(obj)
            {
                saw_other = true;
                return;
            }
            Self::parse_value(
                &val,
                &mut upstream_id,
                &mut cwd_hint,
                &mut model_hint,
                &mut reasoning_effort_hint,
                &mut turns,
            );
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
            None,
            cwd_hint,
            upstream_id,
            self.default_native_driver_id(),
            turns,
            skipped_lines,
        )?;
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: Some(CODEX_NATIVE_DRIVER_ID.to_owned()),
            model_hint,
            reasoning_effort_hint,
        })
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

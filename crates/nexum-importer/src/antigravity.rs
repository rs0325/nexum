//! Antigravity (AGY) 読み取り専用セッションインポーター。
//!
//! 3 系統パス（`~/.gemini/antigravity/brain`, `~/.gemini/antigravity-cli/brain`,
//! `~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain`）の
//! `transcript.jsonl` / `transcript_full.jsonl` を自動検出し、`acp:agy` ネイティブ再開へ紐付ける。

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
    PER_SOURCE_DISCOVER_CAP, build_conversation, dedup_paths, extract_effort_from_options_value,
    extract_non_empty_str, extract_normalized_effort, extract_sanitized_model,
    extract_text_from_value, make_source_session_key, normalize_display_hint, parse_jsonl_tolerant,
    parse_timestamp_ms, read_file_head_and_tail, read_verified_file, sanitize_upstream_session_id,
    truncate_chars, value_to_preview, walk_regular_files,
};

/// Antigravity ネイティブ再開ドライバー ID。
pub const ANTIGRAVITY_NATIVE_DRIVER_ID: &str = "acp:agy";

/// Antigravity (AGY) 会話ログ用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct AntigravityImporter;

/// 環境変数参照を注入可能な Antigravity 3 系統探索ルート解決（3OS 決定論的テスト対応）。
pub fn resolve_default_roots_with_env<F>(get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut roots = Vec::new();
    let home = get_env("USERPROFILE")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| get_env("HOME").filter(|s| !s.trim().is_empty()))
        .map(|s| PathBuf::from(s.trim()));

    if let Some(h) = &home {
        roots.push(h.join(".gemini").join("antigravity").join("brain"));
        roots.push(h.join(".gemini").join("antigravity-cli").join("brain"));
        roots.push(
            h.join(".t3")
                .join("userdata")
                .join("providers")
                .join("antigravity"),
        );
    }

    for env_key in ["T3CODE_HOME", "T3_HOME"] {
        if let Some(base) = get_env(env_key).filter(|s| !s.trim().is_empty()) {
            roots.push(
                PathBuf::from(base.trim())
                    .join("userdata")
                    .join("providers")
                    .join("antigravity"),
            );
        }
    }

    dedup_paths(roots)
}

/// `<TAG>...</TAG>` ブロックをテキストからすべて除去する。
fn strip_xml_block(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = input.to_owned();
    while let Some(start) = out.find(&open) {
        if let Some(rel_end) = out[start + open.len()..].find(&close) {
            let end = start + open.len() + rel_end + close.len();
            out.replace_range(start..end, "");
        } else {
            out.truncate(start);
            break;
        }
    }
    out
}

/// ユーザー発話から `<USER_REQUEST>` ラッパーや `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` を除去する。
pub fn clean_user_request_text(raw: &str) -> String {
    let mut text = strip_xml_block(raw, "ADDITIONAL_METADATA");
    text = strip_xml_block(&text, "USER_SETTINGS_CHANGE");

    if let Some(start) = text.find("<USER_REQUEST>") {
        let after_open = &text[start + "<USER_REQUEST>".len()..];
        let inner = match after_open.find("</USER_REQUEST>") {
            Some(end) => &after_open[..end],
            None => after_open,
        };
        return inner.trim().to_owned();
    }
    text.trim().to_owned()
}

/// テキスト中の `Active Workspaces:` ブロックから最初のワークスペースパスを抽出する。
fn extract_workspace_from_text(text: &str) -> Option<String> {
    let idx = text.find("Active Workspaces:")?;
    let after = &text[idx + "Active Workspaces:".len()..];
    for line in after.lines().skip(1).take(5) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(path) = trimmed.strip_prefix("- ") {
            let p = path.trim();
            if !p.is_empty() {
                return Some(p.to_owned());
            }
        } else {
            break;
        }
    }
    None
}

/// `.../brain/<conversation-id>/.system_generated/logs/transcript*.jsonl` から `<conversation-id>` を抽出する。
fn extract_conversation_id_from_path(path: &Path) -> Option<String> {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    for (idx, comp) in components.iter().enumerate() {
        if comp.eq_ignore_ascii_case("brain")
            && let Some(conv_id) = components.get(idx + 1)
            && !conv_id.starts_with('.')
        {
            return sanitize_upstream_session_id(Some(conv_id.clone()));
        }
    }
    None
}

impl AntigravityImporter {
    fn default_roots() -> Vec<PathBuf> {
        resolve_default_roots_with_env(|k| std::env::var(k).ok())
    }

    fn is_transcript_filename(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("transcript.jsonl")
                    || name.eq_ignore_ascii_case("transcript_full.jsonl")
            })
    }

    fn is_jsonl_file(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
    }

    fn has_agy_signature(obj: &serde_json::Map<String, Value>) -> bool {
        obj.contains_key("step_index")
            || obj.contains_key("conversation_id")
            || obj.contains_key("conversationId")
            || obj.contains_key("trajectory_id")
            || obj.contains_key("cascade_id")
            || (obj.contains_key("author")
                && (obj.contains_key("parts")
                    || obj.contains_key("tool_call")
                    || obj.contains_key("thought")))
    }

    fn is_other_tool_signature(obj: &serde_json::Map<String, Value>) -> bool {
        if obj.get("kind").is_some_and(Value::is_number) {
            return true;
        }
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        matches!(
            kind,
            "session_meta" | "response_item" | "event_msg" | "turn_context" | "thread_meta"
        ) || (obj.contains_key("sessionId") && !Self::has_agy_signature(obj))
            || obj.contains_key("projectHash")
    }

    fn parse_role(raw: &str) -> Option<ImportedRole> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" | "human" => Some(ImportedRole::User),
            "assistant" | "model" | "agent" | "antigravity" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" | "function" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn extract_cwd_from_obj(obj: &serde_json::Map<String, Value>) -> Option<String> {
        if let Some(direct) = extract_non_empty_str(
            obj,
            &["cwd", "workspace_root", "workspaceRoot", "working_dir"],
        ) {
            return Some(direct);
        }
        for key in ["active_workspaces", "activeWorkspaces"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array)
                && let Some(first) = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .find(|s| !s.is_empty())
            {
                return Some(first.to_owned());
            }
        }
        if let Some(meta) = obj.get("metadata").and_then(Value::as_object)
            && let Some(found) = Self::extract_cwd_from_obj(meta)
        {
            return Some(found);
        }
        None
    }

    /// `parts` 配列中の `{"thought": true, "text": "..."}`（`type` なし含む）を除外して通常本文のみ抽出する。
    fn extract_non_thought_text(value: &Value) -> String {
        match value {
            Value::Array(items) => {
                let filtered: Vec<Value> = items
                    .iter()
                    .filter(|item| {
                        !item
                            .as_object()
                            .and_then(|o| o.get("thought"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    })
                    .cloned()
                    .collect();
                extract_text_from_value(&Value::Array(filtered))
            }
            other => extract_text_from_value(other),
        }
    }

    fn update_model_and_effort(
        obj: &serde_json::Map<String, Value>,
        model_hint: &mut Option<String>,
        reasoning_effort_hint: &mut Option<String>,
    ) {
        if let Some(m) = extract_sanitized_model(
            obj,
            &["model", "modelName", "model_name", "modelId", "model_id"],
        ) {
            *model_hint = Some(m);
        }
        const EFFORT_KEYS: &[&str] = &[
            "thought_level",
            "thoughtLevel",
            "effort",
            "reasoningEffort",
            "reasoning_effort",
            "thinkingLevel",
            "thinking_level",
        ];
        if let Some(e) = extract_normalized_effort(obj, EFFORT_KEYS).or_else(|| {
            obj.get("options")
                .and_then(extract_effort_from_options_value)
        }) {
            *reasoning_effort_hint = Some(e);
        }
        if let Some(meta) = obj.get("metadata").and_then(Value::as_object) {
            Self::update_model_and_effort(meta, model_hint, reasoning_effort_hint);
        }
    }

    fn push_entry(
        obj: &serde_json::Map<String, Value>,
        upstream_id: &mut Option<String>,
        cwd_hint: &mut Option<String>,
        title: &mut Option<String>,
        model_hint: &mut Option<String>,
        reasoning_effort_hint: &mut Option<String>,
        turns: &mut Vec<ImportedTurn>,
    ) {
        Self::update_model_and_effort(obj, model_hint, reasoning_effort_hint);
        if upstream_id.is_none() {
            *upstream_id =
                extract_non_empty_str(obj, &["conversation_id", "conversationId", "cascade_id"]);
        }
        if cwd_hint.is_none() {
            *cwd_hint = Self::extract_cwd_from_obj(obj);
        }
        if title.is_none() {
            *title = extract_non_empty_str(obj, &["title", "summary"]);
        }

        let role_raw = obj
            .get("role")
            .or_else(|| obj.get("author"))
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(role) = Self::parse_role(role_raw) else {
            return;
        };

        let timestamp_ms = obj
            .get("timestamp")
            .or_else(|| obj.get("created_at"))
            .or_else(|| obj.get("createdAt"))
            .and_then(parse_timestamp_ms);

        let raw_text = obj
            .get("text")
            .or_else(|| obj.get("content"))
            .or_else(|| obj.get("parts"))
            .or_else(|| obj.get("message"))
            .map(Self::extract_non_thought_text)
            .unwrap_or_default();

        if cwd_hint.is_none()
            && let Some(ws) = extract_workspace_from_text(&raw_text)
        {
            *cwd_hint = Some(ws);
        }

        let text = if role == ImportedRole::User {
            clean_user_request_text(&raw_text)
        } else {
            raw_text
        };

        let mut reasoning = extract_non_empty_str(obj, &["thought", "thinking", "reasoning"]);
        if reasoning.is_none()
            && let Some(parts) = obj.get("parts").and_then(Value::as_array)
        {
            let thoughts: Vec<String> = parts
                .iter()
                .filter_map(|p| {
                    let po = p.as_object()?;
                    let is_thought = po.get("thought").and_then(Value::as_bool).unwrap_or(false)
                        || matches!(
                            po.get("type").and_then(Value::as_str),
                            Some("thought" | "thinking" | "reasoning")
                        );
                    if is_thought {
                        extract_non_empty_str(po, &["text", "thought", "thinking"])
                    } else {
                        None
                    }
                })
                .collect();
            if !thoughts.is_empty() {
                reasoning = Some(thoughts.join("\n"));
            }
        }

        let mut tool_name = extract_non_empty_str(obj, &["tool_name", "toolName", "name"]);
        let mut tool_input_preview = obj
            .get("tool_input")
            .or_else(|| obj.get("arguments"))
            .or_else(|| obj.get("args"))
            .and_then(value_to_preview);
        let mut tool_output_preview = obj
            .get("tool_output")
            .or_else(|| obj.get("tool_response"))
            .or_else(|| obj.get("result"))
            .and_then(value_to_preview);

        if let Some(tc) = obj.get("tool_call").and_then(Value::as_object) {
            if tool_name.is_none() {
                tool_name = extract_non_empty_str(tc, &["name", "tool_name"]);
            }
            if tool_input_preview.is_none() {
                tool_input_preview = tc
                    .get("arguments")
                    .or_else(|| tc.get("args"))
                    .or_else(|| tc.get("input"))
                    .and_then(value_to_preview);
            }
        }
        if let Some(tr) = obj.get("tool_response").and_then(Value::as_object) {
            if tool_name.is_none() {
                tool_name = extract_non_empty_str(tr, &["name", "tool_name"]);
            }
            if tool_output_preview.is_none() {
                tool_output_preview = tr
                    .get("output")
                    .or_else(|| tr.get("result"))
                    .or_else(|| tr.get("content"))
                    .and_then(value_to_preview);
            }
        }

        if text.trim().is_empty()
            && reasoning.is_none()
            && tool_name.is_none()
            && tool_output_preview.is_none()
        {
            return;
        }

        turns.push(ImportedTurn {
            turn_id: format!("agy-turn-{}", turns.len() + 1),
            role,
            text,
            reasoning,
            tool_name,
            tool_input_preview,
            tool_output_preview,
            timestamp_ms,
        });
    }

    fn fast_scan_candidate(&self, path: &Path) -> Option<DiscoveredSessionCandidate> {
        let is_named_transcript = Self::is_transcript_filename(path);
        let (canonical, head_text, _tail, file_size, modified_at_ms) =
            read_file_head_and_tail(path, FAST_SCAN_BYTES, 0).ok()?;

        let mut saw_agy_sig = is_named_transcript;
        let mut saw_other_sig = false;
        let mut upstream_id = extract_conversation_id_from_path(&canonical);
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut first_user_line: Option<String> = None;
        let mut valid_lines: usize = 0;

        parse_jsonl_tolerant(&head_text, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            valid_lines += 1;
            if Self::has_agy_signature(obj) {
                saw_agy_sig = true;
            }
            if Self::is_other_tool_signature(obj) {
                saw_other_sig = true;
            }
            if upstream_id.is_none() {
                upstream_id = extract_non_empty_str(
                    obj,
                    &["conversation_id", "conversationId", "cascade_id"],
                );
            }
            if cwd_hint.is_none() {
                cwd_hint = Self::extract_cwd_from_obj(obj);
            }
            if title.is_none() {
                title = extract_non_empty_str(obj, &["title", "summary"]);
            }
            let role_raw = obj
                .get("role")
                .or_else(|| obj.get("author"))
                .or_else(|| obj.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_text = obj
                .get("text")
                .or_else(|| obj.get("content"))
                .or_else(|| obj.get("parts"))
                .map(Self::extract_non_thought_text)
                .unwrap_or_default();
            if cwd_hint.is_none()
                && let Some(ws) = extract_workspace_from_text(&raw_text)
            {
                cwd_hint = Some(ws);
            }
            if first_user_line.is_none() && Self::parse_role(role_raw) == Some(ImportedRole::User) {
                let cleaned = clean_user_request_text(&raw_text);
                if let Some(line) = cleaned
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .map(str::trim)
                {
                    first_user_line = Some(truncate_chars(line, MAX_TITLE_CHARS));
                }
            }
        });

        if valid_lines == 0 || !saw_agy_sig || saw_other_sig {
            return None;
        }

        let sanitized_id = sanitize_upstream_session_id(upstream_id);
        let source_session_key = if let Some(ref id) = sanitized_id {
            make_source_session_key(ImportSourceKind::Antigravity, Some(id), "")
        } else {
            // upstream_id が先頭 64 KiB に無い場合のみフルパースへフォールバックしてキー一致を保証
            let conv = self.parse_file(&canonical).ok()?;
            return Some(DiscoveredSessionCandidate {
                file: DiscoveredSourceFile {
                    source_kind: ImportSourceKind::Antigravity,
                    path: canonical,
                    source_display_hint: conv.source_display_hint,
                    source_session_key: conv.source_session_key,
                    title: Some(conv.title),
                    cwd_hint: conv.cwd_hint,
                    file_size_bytes: file_size,
                    modified_at_ms,
                },
                worktree_path_hint: None,
                source_provider_hint: Some(ANTIGRAVITY_NATIVE_DRIVER_ID.to_owned()),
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
                source_kind: ImportSourceKind::Antigravity,
                path: canonical,
                source_display_hint: display_hint,
                source_session_key,
                title: resolved_title,
                cwd_hint,
                file_size_bytes: file_size,
                modified_at_ms,
            },
            worktree_path_hint: None,
            source_provider_hint: Some(ANTIGRAVITY_NATIVE_DRIVER_ID.to_owned()),
            native_resume_driver_id: Some(ANTIGRAVITY_NATIVE_DRIVER_ID.to_owned()),
            native_resume_available: true,
            estimated_turn_count: None,
        })
    }
    fn parse_bundle_internal(&self, path: &Path) -> Result<ImportedSessionBundle, ImportError> {
        let (canonical, content, digest) = read_verified_file(path)?;
        let is_named_transcript = Self::is_transcript_filename(&canonical);

        let mut upstream_id = extract_conversation_id_from_path(&canonical);
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut model_hint: Option<String> = None;
        let mut reasoning_effort_hint: Option<String> = None;
        let mut turns = Vec::new();
        let mut saw_agy_sig = is_named_transcript;
        let mut saw_other_sig = false;

        let skipped_lines = parse_jsonl_tolerant(&content, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            if Self::has_agy_signature(obj) {
                saw_agy_sig = true;
            }
            if Self::is_other_tool_signature(obj) {
                saw_other_sig = true;
            }
            Self::push_entry(
                obj,
                &mut upstream_id,
                &mut cwd_hint,
                &mut title,
                &mut model_hint,
                &mut reasoning_effort_hint,
                &mut turns,
            );
        });

        if !saw_agy_sig || saw_other_sig {
            return Err(ImportError::UnsupportedFormat(
                "JSONL document does not match Antigravity transcript format".to_owned(),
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
            source_provider_hint: Some(ANTIGRAVITY_NATIVE_DRIVER_ID.to_owned()),
            model_hint,
            reasoning_effort_hint,
        })
    }
}

impl SessionImporter for AntigravityImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Antigravity
    }

    fn display_name(&self) -> &'static str {
        "Antigravity (AGY)"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        Some(ANTIGRAVITY_NATIVE_DRIVER_ID)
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
        let is_default_root = ctx.explicit_roots.is_empty();
        let roots = if is_default_root {
            Self::default_roots()
        } else {
            ctx.explicit_roots.clone()
        };

        let mut all_files = Vec::new();
        for root in roots {
            for path in walk_regular_files(&root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if is_default_root {
                    if Self::is_transcript_filename(&path) {
                        all_files.push(path);
                    }
                } else if Self::is_jsonl_file(&path) {
                    all_files.push(path);
                }
            }
        }

        // 同一ディレクトリに transcript.jsonl と transcript_full.jsonl が両方ある場合は transcript.jsonl を優先
        let dirs_with_compact: HashSet<PathBuf> = all_files
            .iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("transcript.jsonl"))
            })
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();

        let mut seen_keys = HashSet::new();
        let mut candidates = Vec::new();
        for path in all_files {
            if candidates.len() >= limit {
                break;
            }
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("transcript_full.jsonl"))
                && path.parent().is_some_and(|d| dirs_with_compact.contains(d))
            {
                continue;
            }
            if let Some(cand) = self.fast_scan_candidate(&path)
                && seen_keys.insert(cand.file.source_session_key.clone())
            {
                candidates.push(cand);
            }
        }
        candidates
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

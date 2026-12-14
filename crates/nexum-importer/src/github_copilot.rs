//! GitHub Copilot Chat（VS Code / Code - Insiders `chatSessions/*.{json,jsonl}`）
//! 読み取り専用セッションインポーター。
//!
//! 単一 JSON および増分 JSONL（`kind: 0/1/2` パッチストリーム）の両方に対応し、
//! 隣接 `../workspace.json` からプロジェクト `cwd_hint` を復元する。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedRole, ImportedTurn, SessionImporter,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, PER_SOURCE_DISCOVER_CAP, build_conversation,
    build_discovered_file, dedup_paths, extract_non_empty_str, extract_text_from_value,
    parse_jsonl_tolerant, parse_timestamp_ms, read_verified_file, strip_utf8_bom, value_to_preview,
    walk_regular_files,
};
use crate::vscode_workspace::{
    default_editor_user_dirs, resolve_editor_user_dirs_with_env, resolve_workspace_folder_hint,
};

/// GitHub Copilot Chat 会話履歴用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct GithubCopilotImporter;

/// 対象 OS と環境変数参照を注入可能な Copilot Chat 探索ルート解決（3OS テスト対応）。
pub fn resolve_default_roots_with_env<F>(os: &str, get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let user_dirs = resolve_editor_user_dirs_with_env(os, &["Code", "Code - Insiders"], get_env);
    let mut roots = Vec::new();
    for user_dir in user_dirs {
        roots.push(user_dir.join("workspaceStorage"));
        roots.push(
            user_dir
                .join("globalStorage")
                .join("emptyWindowChatSessions"),
        );
    }
    dedup_paths(roots)
}

const MAX_PATCH_ARRAY_INDEX: usize = 100_000;
const MAX_PATCH_DEPTH: usize = 32;

/// 増分 JSONL パッチ (`kind: 1` set / `kind: 2` append) を JSON 値へ適用する。
fn apply_json_patch(root: &mut Value, key_path: &[Value], kind: i64, new_val: Value) {
    if key_path.len() > MAX_PATCH_DEPTH {
        return;
    }
    if key_path.is_empty() {
        if kind == 1 {
            *root = new_val;
        }
        return;
    }

    let mut cursor = root;
    for seg in &key_path[..key_path.len() - 1] {
        if let Some(key) = seg.as_str() {
            if !cursor.is_object() {
                *cursor = Value::Object(serde_json::Map::new());
            }
            let obj = cursor.as_object_mut().expect("object guaranteed");
            cursor = obj
                .entry(key.to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
        } else if let Some(idx) = seg.as_u64().and_then(|n| usize::try_from(n).ok()) {
            if idx > MAX_PATCH_ARRAY_INDEX {
                return;
            }
            let Some(required_len) = idx.checked_add(1) else {
                return;
            };
            if !cursor.is_array() {
                *cursor = Value::Array(Vec::new());
            }
            let arr = cursor.as_array_mut().expect("array guaranteed");
            if arr.len() < required_len {
                arr.resize_with(required_len, || Value::Object(serde_json::Map::new()));
            }
            cursor = &mut arr[idx];
        } else {
            return;
        }
    }

    let last = &key_path[key_path.len() - 1];
    if let Some(key) = last.as_str() {
        if !cursor.is_object() {
            *cursor = Value::Object(serde_json::Map::new());
        }
        let obj = cursor.as_object_mut().expect("object guaranteed");
        if kind == 2 {
            let entry = obj
                .entry(key.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = entry.as_array_mut() {
                match new_val {
                    Value::Array(items) => arr.extend(items),
                    other => arr.push(other),
                }
            }
        } else {
            obj.insert(key.to_owned(), new_val);
        }
    } else if let Some(idx) = last.as_u64().and_then(|n| usize::try_from(n).ok()) {
        if idx > MAX_PATCH_ARRAY_INDEX {
            return;
        }
        let Some(required_len) = idx.checked_add(1) else {
            return;
        };
        if !cursor.is_array() {
            *cursor = Value::Array(Vec::new());
        }
        let arr = cursor.as_array_mut().expect("array guaranteed");
        if arr.len() < required_len {
            arr.resize_with(required_len, || Value::Null);
        }
        if kind == 2 {
            if let Some(target) = arr[idx].as_array_mut() {
                match new_val {
                    Value::Array(items) => target.extend(items),
                    other => target.push(other),
                }
            }
        } else {
            arr[idx] = new_val;
        }
    }
}

impl GithubCopilotImporter {
    fn default_roots() -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for user_dir in default_editor_user_dirs(&["Code", "Code - Insiders"]) {
            roots.push(user_dir.join("workspaceStorage"));
            roots.push(
                user_dir
                    .join("globalStorage")
                    .join("emptyWindowChatSessions"),
            );
        }
        dedup_paths(roots)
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
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|dir| {
                dir.eq_ignore_ascii_case("chatSessions")
                    || dir.eq_ignore_ascii_case("emptyWindowChatSessions")
            })
    }

    fn resolve_adjacent_workspace_cwd(path: &Path) -> Option<String> {
        // workspaceStorage/<hash>/chatSessions/<id>.json -> ../workspace.json
        let parent = path.parent()?;
        if parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("chatSessions"))
            && let Some(ws_dir) = parent.parent()
            && let Some(hint) = resolve_workspace_folder_hint(ws_dir)
        {
            return Some(hint);
        }
        resolve_workspace_folder_hint(parent)
    }

    fn is_copilot_session_object(obj: &serde_json::Map<String, Value>) -> bool {
        let Some(requests) = obj.get("requests").and_then(Value::as_array) else {
            return false;
        };
        let has_meta = obj.contains_key("responderUsername")
            || obj.contains_key("requesterUsername")
            || obj.get("version").is_some_and(Value::is_number);
        let has_req_shape = requests.iter().any(|r| {
            r.as_object()
                .is_some_and(|ro| ro.contains_key("message") && ro.contains_key("response"))
        });
        has_meta || has_req_shape
    }

    fn extract_request_message_text(msg: &Value) -> String {
        match msg {
            Value::String(s) => s.clone(),
            Value::Object(o) => {
                if let Some(t) = o.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    return t.to_owned();
                }
                if let Some(parts) = o.get("parts") {
                    return extract_text_from_value(parts);
                }
                String::new()
            }
            other => extract_text_from_value(other),
        }
    }

    fn parse_session_value(
        root: &Value,
        canonical: &Path,
        digest: String,
        skipped_lines: u32,
    ) -> Result<ImportedConversation, ImportError> {
        let obj = root.as_object().ok_or_else(|| {
            ImportError::UnsupportedFormat("Copilot Chat root must be JSON object".to_owned())
        })?;
        if !Self::is_copilot_session_object(obj) {
            return Err(ImportError::UnsupportedFormat(
                "JSON document does not match GitHub Copilot Chat structure".to_owned(),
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
        let title = extract_non_empty_str(obj, &["customTitle", "title"]);
        let cwd_hint = Self::resolve_adjacent_workspace_cwd(canonical)
            .or_else(|| extract_non_empty_str(obj, &["cwd", "workspacePath"]));

        let requests = obj
            .get("requests")
            .and_then(Value::as_array)
            .ok_or_else(|| ImportError::UnsupportedFormat("missing 'requests' array".to_owned()))?;

        let mut turns = Vec::new();
        for req in requests {
            let Some(req_obj) = req.as_object() else {
                continue;
            };
            let timestamp_ms = req_obj
                .get("timestamp")
                .or_else(|| req_obj.get("createdAt"))
                .and_then(parse_timestamp_ms);

            if let Some(msg) = req_obj.get("message") {
                let user_text = Self::extract_request_message_text(msg);
                if !user_text.trim().is_empty() {
                    turns.push(ImportedTurn {
                        turn_id: format!("copilot-turn-{}", turns.len() + 1),
                        role: ImportedRole::User,
                        text: user_text,
                        reasoning: None,
                        tool_name: None,
                        tool_input_preview: None,
                        tool_output_preview: None,
                        timestamp_ms,
                    });
                }
            }

            if let Some(resp_items) = req_obj.get("response").and_then(Value::as_array) {
                let mut text_parts = Vec::new();
                let mut reasoning_parts = Vec::new();
                let mut tool_calls: Vec<(Option<String>, Option<String>, Option<String>)> =
                    Vec::new();

                for part in resp_items {
                    if let Some(s) = part.as_str() {
                        if !s.trim().is_empty() {
                            text_parts.push(s.to_owned());
                        }
                        continue;
                    }
                    let Some(p_obj) = part.as_object() else {
                        continue;
                    };
                    let kind = p_obj.get("kind").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "thinking" | "reasoning" => {
                            if let Some(v) = p_obj
                                .get("value")
                                .or_else(|| p_obj.get("text"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                reasoning_parts.push(v.to_owned());
                            }
                        }
                        "toolInvocationSerialized" | "toolInvocation" | "prepareToolInvocation" => {
                            let name =
                                extract_non_empty_str(p_obj, &["toolId", "toolName", "name"]);
                            let input = p_obj
                                .get("invocationMessage")
                                .or_else(|| p_obj.get("toolSpecificData"))
                                .and_then(value_to_preview);
                            let output = p_obj
                                .get("resultDetails")
                                .or_else(|| p_obj.get("pastTenseMessage"))
                                .and_then(value_to_preview);
                            if name.is_some() || input.is_some() || output.is_some() {
                                tool_calls.push((name, input, output));
                            }
                        }
                        _ => {
                            if let Some(v) = p_obj.get("value").and_then(Value::as_str)
                                && !v.trim().is_empty()
                            {
                                text_parts.push(v.to_owned());
                            } else if let Some(v_obj) =
                                p_obj.get("value").and_then(Value::as_object)
                                && let Some(inner) = v_obj.get("value").and_then(Value::as_str)
                                && !inner.trim().is_empty()
                            {
                                text_parts.push(inner.to_owned());
                            }
                        }
                    }
                }

                let text = text_parts.join("\n");
                let reasoning = if reasoning_parts.is_empty() {
                    None
                } else {
                    Some(reasoning_parts.join("\n"))
                };

                if !text.trim().is_empty() || reasoning.is_some() || !tool_calls.is_empty() {
                    let (tool_name, tool_input_preview, tool_output_preview) =
                        tool_calls.first().cloned().unwrap_or((None, None, None));
                    turns.push(ImportedTurn {
                        turn_id: format!("copilot-turn-{}", turns.len() + 1),
                        role: ImportedRole::Assistant,
                        text,
                        reasoning,
                        tool_name,
                        tool_input_preview,
                        tool_output_preview,
                        timestamp_ms,
                    });
                    for (t_name, t_in, t_out) in tool_calls.into_iter().skip(1) {
                        turns.push(ImportedTurn {
                            turn_id: format!("copilot-turn-{}", turns.len() + 1),
                            role: ImportedRole::Tool,
                            text: String::new(),
                            reasoning: None,
                            tool_name: t_name,
                            tool_input_preview: t_in,
                            tool_output_preview: t_out,
                            timestamp_ms,
                        });
                    }
                }
            }
        }

        build_conversation(
            ImportSourceKind::GithubCopilot,
            canonical,
            digest,
            title.as_deref(),
            cwd_hint,
            upstream_id,
            None,
            turns,
            skipped_lines,
        )
    }

    fn parse_jsonl_patches(content: &str) -> Result<(Value, u32), ImportError> {
        let mut state: Option<Value> = None;
        let mut saw_patch_kind = false;

        let skipped_lines = parse_jsonl_tolerant(content, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            let Some(kind) = obj.get("kind").and_then(Value::as_i64) else {
                return;
            };
            if !(0..=2).contains(&kind) {
                return;
            }
            saw_patch_kind = true;
            match kind {
                0 => {
                    if let Some(v) = obj.get("v").cloned() {
                        state = Some(v);
                    }
                }
                1 | 2 => {
                    if let (Some(root), Some(k), Some(v)) = (
                        state.as_mut(),
                        obj.get("k").and_then(Value::as_array),
                        obj.get("v").cloned(),
                    ) {
                        apply_json_patch(root, k, kind, v);
                    }
                }
                _ => {}
            }
        });

        if !saw_patch_kind {
            return Err(ImportError::UnsupportedFormat(
                "JSONL document does not use GitHub Copilot Chat incremental patch format"
                    .to_owned(),
            ));
        }

        let root = state.ok_or_else(|| {
            ImportError::ParseFailed("Copilot Chat JSONL missing initial kind:0 snapshot".into())
        })?;
        Ok((root, skipped_lines))
    }
}

impl SessionImporter for GithubCopilotImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::GithubCopilot
    }

    fn display_name(&self) -> &'static str {
        "GitHub Copilot Chat"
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
        let is_default_root = ctx.explicit_roots.is_empty();
        let roots = if is_default_root {
            Self::default_roots()
        } else {
            ctx.explicit_roots.clone()
        };

        let mut seen_keys = HashSet::new();
        let mut results = Vec::new();
        for root in roots {
            for path in walk_regular_files(&root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if results.len() >= limit {
                    return results;
                }
                if !Self::is_candidate_file(&path, is_default_root) {
                    continue;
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
        let (canonical, content, digest) = read_verified_file(path)?;
        let ext = canonical
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());

        if ext.as_deref() == Some("jsonl") {
            let (root, skipped_lines) = Self::parse_jsonl_patches(&content)?;
            Self::parse_session_value(&root, &canonical, digest, skipped_lines)
        } else {
            let root: Value = serde_json::from_str(strip_utf8_bom(&content))
                .map_err(|err| ImportError::ParseFailed(format!("invalid Copilot JSON: {err}")))?;
            Self::parse_session_value(&root, &canonical, digest, 0)
        }
    }
}

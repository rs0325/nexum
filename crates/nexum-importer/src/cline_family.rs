//! Cline (`saoudrizwan.claude-dev`) / Roo Code (`rooveterinaryinc.roo-cline`)
//! 共通タスク履歴パーサ。
//!
//! 1 タスクディレクトリ（`tasks/<task_id>/`）内の `api_conversation_history.json` と
//! `ui_messages.json` を 1 件の候補に統合し、Cline と Roo Code 間の誤認を構造的に防止する。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedRole, ImportedTurn,
};
use serde_json::Value;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, MAX_TOOL_PREVIEW_CHARS,
    PER_SOURCE_DISCOVER_CAP, build_conversation, build_discovered_file, dedup_paths,
    default_home_dir, extract_non_empty_str, extract_text_from_value, parse_timestamp_ms,
    read_verified_file, strip_utf8_bom, truncate_chars, value_to_preview, walk_regular_files,
};
use crate::vscode_workspace::{
    decode_file_uri, default_editor_user_dirs, resolve_editor_user_dirs_with_env,
};

const CLINE_EXTENSION_ID: &str = "saoudrizwan.claude-dev";
const ROO_CODE_EXTENSION_ID: &str = "rooveterinaryinc.roo-cline";
const MAX_META_JSON_BYTES: u64 = 2 * 1024 * 1024;

/// 対象 OS・種別・環境変数参照を注入可能な Cline / Roo Code タスクルート解決（3OS テスト対応）。
pub fn resolve_default_task_roots_with_env<F>(
    os: &str,
    source_kind: ImportSourceKind,
    get_env: F,
) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let ext_id = match source_kind {
        ImportSourceKind::RooCode => ROO_CODE_EXTENSION_ID,
        _ => CLINE_EXTENSION_ID,
    };

    let mut roots = Vec::new();
    let user_dirs =
        resolve_editor_user_dirs_with_env(os, &["Code", "Code - Insiders", "Cursor"], &get_env);
    for user_dir in user_dirs {
        roots.push(user_dir.join("globalStorage").join(ext_id).join("tasks"));
    }

    if source_kind == ImportSourceKind::Cline {
        let home = if os == "windows" {
            get_env("USERPROFILE")
                .or_else(|| get_env("HOME"))
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        } else {
            get_env("HOME")
                .or_else(|| get_env("USERPROFILE"))
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        };
        if let Some(h) = home {
            roots.push(h.join(".cline").join("data").join("tasks"));
            roots.push(h.join(".cline").join("data").join("sessions"));
        }
    }

    dedup_paths(roots)
}

fn default_task_roots(source_kind: ImportSourceKind) -> Vec<PathBuf> {
    let ext_id = match source_kind {
        ImportSourceKind::RooCode => ROO_CODE_EXTENSION_ID,
        _ => CLINE_EXTENSION_ID,
    };
    let mut roots = Vec::new();
    for user_dir in default_editor_user_dirs(&["Code", "Code - Insiders", "Cursor"]) {
        roots.push(user_dir.join("globalStorage").join(ext_id).join("tasks"));
    }
    if source_kind == ImportSourceKind::Cline
        && let Some(h) = default_home_dir()
    {
        roots.push(h.join(".cline").join("data").join("tasks"));
        roots.push(h.join(".cline").join("data").join("sessions"));
    }
    dedup_paths(roots)
}

fn read_small_json(path: &Path) -> Option<Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_META_JSON_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(strip_utf8_bom(&text)).ok()
}

/// パスおよび隣接 `history_item.json` から Roo Code タスクかどうかを判定する。
pub fn is_roo_code_task_path(path: &Path) -> bool {
    let path_has_roo = path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        s.contains("roo-cline")
            || s.contains("rooveterinaryinc")
            || s == "roo_code"
            || s == "roocode"
    });
    if path_has_roo {
        return true;
    }
    if let Some(task_dir) = path.parent()
        && let Some(val) = read_small_json(&task_dir.join("history_item.json"))
        && let Some(obj) = val.as_object()
        && (obj.contains_key("mode")
            || obj.contains_key("rootTaskId")
            || obj.contains_key("parentTaskId"))
    {
        return true;
    }
    false
}

fn is_cline_family_history_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("api_conversation_history.json")
                || name.eq_ignore_ascii_case("ui_messages.json")
        })
}

fn matches_source_boundary(source_kind: ImportSourceKind, path: &Path) -> bool {
    let is_roo = is_roo_code_task_path(path);
    match source_kind {
        ImportSourceKind::RooCode => is_roo,
        ImportSourceKind::Cline => !is_roo,
        _ => false,
    }
}

fn extract_task_id(path: &Path) -> Option<String> {
    let task_dir = path.parent()?;
    let name = task_dir.file_name()?.to_str()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// `<environment_details>` ブロック内の `# Current Working Directory (<path>)` を抽出する。
fn extract_cwd_from_environment_details(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# Current Working Directory (")
            && let Some(end) = rest.find(')')
        {
            let dir = rest[..end].trim();
            if !dir.is_empty() {
                return Some(dir.to_owned());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("Current Working Directory:") {
            let dir = rest.trim();
            if !dir.is_empty() {
                return Some(dir.to_owned());
            }
        }
    }
    None
}

fn strip_tag_block(input: &str, tag: &str) -> String {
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

fn clean_cline_user_text(raw: &str) -> String {
    let mut text = strip_tag_block(raw, "environment_details");
    if let Some(start) = text.find("<task>") {
        let after = &text[start + "<task>".len()..];
        let inner = match after.find("</task>") {
            Some(end) => &after[..end],
            None => after,
        };
        text = inner.to_owned();
    }
    text.trim().to_owned()
}

fn extract_task_meta_hints(
    task_dir: &Path,
    task_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let mut cwd_hint: Option<String> = None;
    let mut title: Option<String> = None;

    for meta_name in ["task_metadata.json", "history_item.json"] {
        if let Some(val) = read_small_json(&task_dir.join(meta_name))
            && let Some(obj) = val.as_object()
        {
            if cwd_hint.is_none() {
                cwd_hint = extract_non_empty_str(
                    obj,
                    &[
                        "cwd",
                        "workspace",
                        "workspacePath",
                        "workspace_root",
                        "directory",
                    ],
                )
                .map(|raw| {
                    decode_file_uri(&raw)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or(raw)
                });
            }
            if title.is_none() {
                title = extract_non_empty_str(obj, &["task", "title", "name"]);
            }
        }
    }

    // ../../state/taskHistory.json からのフォールバック
    if (cwd_hint.is_none() || title.is_none())
        && let Some(tid) = task_id
        && let Some(tasks_dir) = task_dir.parent()
        && let Some(ext_dir) = tasks_dir.parent()
        && let Some(val) = read_small_json(&ext_dir.join("state").join("taskHistory.json"))
        && let Some(arr) = val.as_array()
    {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if extract_non_empty_str(obj, &["id"]).as_deref() != Some(tid) {
                continue;
            }
            if cwd_hint.is_none() {
                cwd_hint = extract_non_empty_str(obj, &["cwd", "workspace", "workspacePath"]);
            }
            if title.is_none() {
                title = extract_non_empty_str(obj, &["task", "title"]);
            }
            break;
        }
    }

    (cwd_hint, title)
}

fn parse_api_conversation_history(
    arr: &[Value],
    cwd_hint: &mut Option<String>,
) -> Vec<ImportedTurn> {
    let mut turns = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(role_raw) = obj.get("role").and_then(Value::as_str) else {
            continue;
        };
        let role = match role_raw.trim().to_ascii_lowercase().as_str() {
            "user" => ImportedRole::User,
            "assistant" | "model" => ImportedRole::Assistant,
            "system" => ImportedRole::System,
            _ => continue,
        };
        let timestamp_ms = obj
            .get("ts")
            .or_else(|| obj.get("timestamp"))
            .and_then(parse_timestamp_ms);

        let mut text_parts = Vec::new();
        let mut thinking_parts = Vec::new();
        let mut tool_uses: Vec<(Option<String>, Option<String>)> = Vec::new();
        let mut tool_results: Vec<String> = Vec::new();

        if let Some(content) = obj.get("content") {
            match content {
                Value::String(s) => {
                    if cwd_hint.is_none() {
                        *cwd_hint = extract_cwd_from_environment_details(s);
                    }
                    let cleaned = if role == ImportedRole::User {
                        clean_cline_user_text(s)
                    } else {
                        s.clone()
                    };
                    if !cleaned.trim().is_empty() {
                        text_parts.push(cleaned);
                    }
                }
                Value::Array(blocks) => {
                    for blk in blocks {
                        let Some(bo) = blk.as_object() else {
                            continue;
                        };
                        let btype = bo.get("type").and_then(Value::as_str).unwrap_or("");
                        match btype {
                            "text" => {
                                if let Some(t) = bo.get("text").and_then(Value::as_str) {
                                    if cwd_hint.is_none() {
                                        *cwd_hint = extract_cwd_from_environment_details(t);
                                    }
                                    let cleaned = if role == ImportedRole::User {
                                        clean_cline_user_text(t)
                                    } else {
                                        t.to_owned()
                                    };
                                    if !cleaned.trim().is_empty() {
                                        text_parts.push(cleaned);
                                    }
                                }
                            }
                            "thinking" | "reasoning" => {
                                if let Some(t) = bo
                                    .get("thinking")
                                    .or_else(|| bo.get("text"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    thinking_parts.push(t.to_owned());
                                }
                            }
                            "tool_use" => {
                                let name = extract_non_empty_str(bo, &["name"]);
                                let input = bo.get("input").and_then(value_to_preview);
                                if name.is_some() || input.is_some() {
                                    tool_uses.push((name, input));
                                }
                            }
                            "tool_result" => {
                                if let Some(c) = bo.get("content") {
                                    let raw = extract_text_from_value(c);
                                    if cwd_hint.is_none() {
                                        *cwd_hint = extract_cwd_from_environment_details(&raw);
                                    }
                                    let trimmed = raw.trim();
                                    if !trimmed.is_empty() {
                                        tool_results
                                            .push(truncate_chars(trimmed, MAX_TOOL_PREVIEW_CHARS));
                                    } else if let Some(prev) = value_to_preview(c) {
                                        tool_results.push(prev);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        let text = text_parts.join("\n");
        let reasoning = if thinking_parts.is_empty() {
            None
        } else {
            Some(thinking_parts.join("\n"))
        };
        if text.trim().is_empty()
            && reasoning.is_none()
            && tool_uses.is_empty()
            && tool_results.is_empty()
        {
            continue;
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
            turn_id: format!("cline-turn-{}", turns.len() + 1),
            role: effective_role,
            text,
            reasoning,
            tool_name: first_tool.0,
            tool_input_preview: first_tool.1,
            tool_output_preview: first_output,
            timestamp_ms,
        });

        let extra = tool_uses.len().max(tool_results.len());
        for i in 1..extra {
            let (t_name, t_in) = tool_uses.get(i).cloned().unwrap_or((None, None));
            let t_out = tool_results.get(i).cloned();
            turns.push(ImportedTurn {
                turn_id: format!("cline-turn-{}", turns.len() + 1),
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
    turns
}

fn parse_ui_messages(arr: &[Value], cwd_hint: &mut Option<String>) -> Vec<ImportedTurn> {
    let mut turns = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let say = obj.get("say").and_then(Value::as_str).unwrap_or("");
        let ask = obj.get("ask").and_then(Value::as_str).unwrap_or("");
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        if cwd_hint.is_none() {
            *cwd_hint = extract_cwd_from_environment_details(text);
        }
        let timestamp_ms = obj.get("ts").and_then(parse_timestamp_ms);
        let role = match (say, ask) {
            ("task" | "user_feedback", _) => ImportedRole::User,
            ("text" | "completion_result", _) => ImportedRole::Assistant,
            ("reasoning", _) => {
                turns.push(ImportedTurn {
                    turn_id: format!("cline-turn-{}", turns.len() + 1),
                    role: ImportedRole::Assistant,
                    text: String::new(),
                    reasoning: Some(text.to_owned()),
                    tool_name: None,
                    tool_input_preview: None,
                    tool_output_preview: None,
                    timestamp_ms,
                });
                continue;
            }
            (_, "followup") => ImportedRole::Assistant,
            _ => continue,
        };
        turns.push(ImportedTurn {
            turn_id: format!("cline-turn-{}", turns.len() + 1),
            role,
            text: text.to_owned(),
            reasoning: None,
            tool_name: None,
            tool_input_preview: None,
            tool_output_preview: None,
            timestamp_ms,
        });
    }
    turns
}

/// Cline 系拡張機能タスクディレクトリ探索の共通補助（拡張候補版）。
pub fn discover_cline_family_candidates(
    source_kind: ImportSourceKind,
    ctx: &DiscoverContext,
) -> Vec<DiscoveredSessionCandidate> {
    let limit = if ctx.per_source_limit == 0 {
        PER_SOURCE_DISCOVER_CAP
    } else {
        ctx.per_source_limit.min(MAX_DISCOVER_FILES)
    };
    let roots = if ctx.explicit_roots.is_empty() {
        default_task_roots(source_kind)
    } else {
        ctx.explicit_roots.clone()
    };

    let mut all_files = Vec::new();
    for root in roots {
        for path in walk_regular_files(&root, DEFAULT_MAX_DISCOVER_DEPTH) {
            if is_cline_family_history_file(&path) && matches_source_boundary(source_kind, &path) {
                all_files.push(path);
            }
        }
    }

    // 同一タスクフォルダに api_conversation_history.json と ui_messages.json の両方がある場合は
    // api_conversation_history.json のみを採用して 1 タスク = 1 候補を保証する
    let dirs_with_api: HashSet<PathBuf> = all_files
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("api_conversation_history.json"))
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
            .is_some_and(|n| n.eq_ignore_ascii_case("ui_messages.json"))
            && path.parent().is_some_and(|d| dirs_with_api.contains(d))
        {
            continue;
        }
        if let Ok(conv) = parse_cline_family_task(source_kind, &path) {
            let file = build_discovered_file(source_kind, path, &conv);
            if seen_keys.insert(file.source_session_key.clone()) {
                candidates.push(DiscoveredSessionCandidate {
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

    candidates
}

/// Cline 系拡張機能タスクディレクトリ探索の共通補助（後方互換版）。
pub fn discover_cline_family_tasks(
    source_kind: ImportSourceKind,
    search_roots: &[PathBuf],
) -> Vec<DiscoveredSourceFile> {
    let ctx = DiscoverContext {
        explicit_roots: search_roots.to_vec(),
        registered_workspace_roots: Vec::new(),
        per_source_limit: MAX_DISCOVER_FILES,
    };
    discover_cline_family_candidates(source_kind, &ctx)
        .into_iter()
        .map(|c| c.file)
        .collect()
}

/// Cline 系拡張機能タスクファイル解析の共通補助。
pub fn parse_cline_family_task(
    source_kind: ImportSourceKind,
    path: &Path,
) -> Result<ImportedConversation, ImportError> {
    if !is_cline_family_history_file(path) {
        return Err(ImportError::UnsupportedFormat(format!(
            "{} importer expects api_conversation_history.json or ui_messages.json",
            source_kind.as_str()
        )));
    }
    if !matches_source_boundary(source_kind, path) {
        return Err(ImportError::UnsupportedFormat(format!(
            "file does not belong to {} extension boundary",
            source_kind.as_str()
        )));
    }

    let (canonical, content, digest) = read_verified_file(path)?;
    let root: Value = serde_json::from_str(strip_utf8_bom(&content))
        .map_err(|err| ImportError::ParseFailed(format!("invalid Cline/Roo JSON: {err}")))?;
    let arr = root.as_array().ok_or_else(|| {
        ImportError::UnsupportedFormat("Cline/Roo history file must be a JSON array".to_owned())
    })?;

    let task_id = extract_task_id(&canonical);
    let (mut cwd_hint, title) = canonical
        .parent()
        .map(|d| extract_task_meta_hints(d, task_id.as_deref()))
        .unwrap_or((None, None));

    let is_ui = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("ui_messages.json"));

    let mut turns = if is_ui {
        parse_ui_messages(arr, &mut cwd_hint)
    } else {
        parse_api_conversation_history(arr, &mut cwd_hint)
    };

    // api_conversation_history.json が空の場合のみ隣接 ui_messages.json へフォールバック
    if turns.is_empty()
        && !is_ui
        && let Some(parent) = canonical.parent()
        && let Some(ui_val) = read_small_json(&parent.join("ui_messages.json"))
        && let Some(ui_arr) = ui_val.as_array()
    {
        turns = parse_ui_messages(ui_arr, &mut cwd_hint);
    }

    build_conversation(
        source_kind,
        &canonical,
        digest,
        title.as_deref(),
        cwd_hint,
        task_id,
        None,
        turns,
        0,
    )
}

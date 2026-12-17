//! T3 Code（SQLite V2/V1 `statev2.sqlite` / `state.sqlite` およびエクスポート JSON/JSONL）
//! 読み取り専用セッションインポーター。
//!
//! `sqlite_snapshot::with_sqlite_snapshot` のハイブリッド読み取り基盤
//! （`> 64 MiB` の大容量 DB はロックフリー・ゼロコピー直接読み取り専用 WAL MVCC、
//! `<= 64 MiB` および `-shm` 不在／破損時の `<= 512 MiB` フォールバックは
//! `TempDir` 上の読み取り専用スナップショット複製）経由で、
//! 稼働中 T3 Code へ一切書き込まず動的スキーマ検出で安全に読み取る。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{
    DiscoverContext, DiscoveredSessionCandidate, DiscoveredSourceFile, ImportError,
    ImportedConversation, ImportedRole, ImportedSessionBundle, ImportedTurn, SessionImporter,
};
use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::SqlitePool;

use crate::common::{
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, MAX_TOOL_PREVIEW_CHARS,
    PER_SOURCE_DISCOVER_CAP, ParsedDoc, build_conversation, build_discovered_file, dedup_paths,
    derive_title, extract_effort_from_options_value, extract_non_empty_str,
    extract_sanitized_model, extract_text_from_value, is_blocked_db_path, is_sqlite_extension,
    normalize_display_hint, parse_jsonl_tolerant, parse_timestamp_ms, read_verified_file,
    sanitize_upstream_session_id, strip_source_key_prefix, strip_utf8_bom, truncate_chars,
    turns_to_normalized_events, value_to_preview, walk_regular_files, walk_sqlite_files,
};
use crate::sqlite_snapshot::{list_tables, table_columns, with_sqlite_snapshot};

const T3_SQLITE_FILE_NAMES: &[&str] = &["statev2.sqlite", "state.sqlite"];

/// T3 Code の SQLite V2/V1 およびエクスポート JSON/JSONL の読み取り専用アダプター。
#[derive(Debug, Default, Clone, Copy)]
pub struct T3CodeImporter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum T3SchemaVersion {
    V2,
    V1,
}

#[derive(Debug, Clone)]
struct T3ThreadMeta {
    thread_id: String,
    title: Option<String>,
    cwd_hint: Option<String>,
    worktree_path_hint: Option<String>,
    provider_raw: Option<String>,
    provider_thread_id: Option<String>,
    model_hint: Option<String>,
    reasoning_effort_hint: Option<String>,
    updated_at_ms: Option<u64>,
}

/// T3 Code プロバイダ識別子を Nexum ネイティブドライバー ID へ写像する。
pub fn map_t3_provider_to_driver(raw: &str) -> Option<&'static str> {
    fn map_token(token: &str) -> Option<&'static str> {
        match token {
            "codex" | "codex-acp" | "codex_acp" | "codex-cli" | "codex_cli" | "openai-codex"
            | "acp:codex" => Some("acp:codex"),
            "claudeagent" | "claude-agent" | "claude_agent" | "claude" | "claude-code"
            | "claude_code" | "claude-cli" => Some("claude-cli"),
            "antigravity" | "agy" | "antigravity-acp" | "antigravity_acp"
            | "google-antigravity" | "google_antigravity" | "acp:agy" => Some("acp:agy"),
            "gemini" | "gemini-cli" | "gemini_cli" | "gemini-acp" | "gemini_acp" | "acp:gemini" => {
                Some("acp:gemini")
            }
            "opencode" | "opencode-acp" | "opencode_acp" | "acp:opencode" => Some("acp:opencode"),
            _ => None,
        }
    }

    let normalized = raw.trim().to_ascii_lowercase();
    if let Some(driver) = map_token(&normalized) {
        return Some(driver);
    }
    if let Some((prefix, _)) = normalized.split_once(':') {
        return map_token(prefix);
    }
    None
}

/// 環境変数参照を注入可能な T3 Code SQLite 既定パス解決（3OS 決定論的テスト対応）。
pub fn resolve_default_db_paths_with_env<F>(get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut bases = Vec::new();
    for env_key in ["T3CODE_HOME", "T3_HOME"] {
        if let Some(val) = get_env(env_key).filter(|s| !s.trim().is_empty()) {
            bases.push(PathBuf::from(val.trim()));
        }
    }
    let home = get_env("USERPROFILE")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| get_env("HOME").filter(|s| !s.trim().is_empty()))
        .map(|s| PathBuf::from(s.trim()));
    if let Some(h) = home {
        bases.push(h.join(".t3"));
    }

    // statev2.sqlite を常に state.sqlite より先に並べて優先する
    let mut paths = Vec::new();
    for base in &bases {
        paths.push(base.join("userdata").join("statev2.sqlite"));
    }
    for base in &bases {
        paths.push(base.join("userdata").join("state.sqlite"));
    }
    dedup_paths(paths)
}

fn first_col<'a>(cols: &HashSet<String>, candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|c| cols.contains(*c))
}

fn read_opt_string(row: &sqlx::sqlite::SqliteRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col)
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_opt_timestamp_ms(row: &sqlx::sqlite::SqliteRow, col: &str) -> Option<u64> {
    if let Ok(Some(i)) = row.try_get::<Option<i64>, _>(col)
        && i >= 0
    {
        let u = i as u64;
        return Some(if u > 0 && u < 100_000_000_000 {
            u.saturating_mul(1000)
        } else {
            u
        });
    }
    if let Ok(Some(s)) = row.try_get::<Option<String>, _>(col) {
        return parse_timestamp_ms(&Value::String(s));
    }
    None
}

#[derive(Debug, Default)]
struct V2ThreadPayloadMeta {
    parent_thread_id: Option<String>,
    worktree_path: Option<String>,
    workspace_root: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    provider: Option<String>,
    provider_instance_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct V2ProviderThreadInfo {
    driver: Option<String>,
    provider_instance_id: Option<String>,
    native_session_id: Option<String>,
}

fn extract_model_and_effort_from_obj(
    obj: &serde_json::Map<String, Value>,
) -> (Option<String>, Option<String>) {
    let model_sel = obj
        .get("modelSelection")
        .or_else(|| obj.get("model_selection"))
        .and_then(Value::as_object);

    let model = model_sel
        .and_then(|ms| extract_sanitized_model(ms, &["model", "modelId", "model_id"]))
        .or_else(|| extract_sanitized_model(obj, &["model", "modelId", "model_id"]));

    let effort = model_sel
        .and_then(|ms| {
            ms.get("options")
                .and_then(extract_effort_from_options_value)
                .or_else(|| extract_effort_from_options_value(&Value::Object(ms.clone())))
        })
        .or_else(|| {
            obj.get("options")
                .and_then(extract_effort_from_options_value)
        })
        .or_else(|| extract_effort_from_options_value(&Value::Object(obj.clone())));

    (model, effort)
}

fn extract_provider_and_model_from_json(
    raw_json: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return (None, None, None);
    };
    let Some(obj) = val.as_object() else {
        return (None, None, None);
    };
    let provider = extract_non_empty_str(obj, &["provider", "driverKind", "driver_kind", "agent"]);
    let (model, effort) = extract_model_and_effort_from_obj(obj);
    (provider, model, effort)
}

fn parse_v2_thread_payload(raw_json: &str) -> V2ThreadPayloadMeta {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return V2ThreadPayloadMeta::default();
    };
    let Some(obj) = val.as_object() else {
        return V2ThreadPayloadMeta::default();
    };

    let parent_thread_id = obj
        .get("lineage")
        .and_then(Value::as_object)
        .and_then(|lin| extract_non_empty_str(lin, &["parentThreadId", "parent_thread_id"]))
        .or_else(|| extract_non_empty_str(obj, &["parentThreadId", "parent_thread_id"]));

    let worktree_path = extract_non_empty_str(obj, &["worktreePath", "worktree_path"]);
    let workspace_root = extract_non_empty_str(
        obj,
        &["workspaceRoot", "workspace_root", "cwd", "workingDir"],
    );

    let model_sel = obj
        .get("modelSelection")
        .or_else(|| obj.get("model_selection"))
        .and_then(Value::as_object);

    let (model, reasoning_effort) = extract_model_and_effort_from_obj(obj);

    let provider = model_sel
        .and_then(|ms| {
            extract_non_empty_str(
                ms,
                &["provider", "driver", "driverKind", "driver_kind", "agent"],
            )
        })
        .or_else(|| {
            extract_non_empty_str(
                obj,
                &[
                    "defaultProvider",
                    "default_provider",
                    "provider",
                    "driver",
                    "driverKind",
                ],
            )
        });

    let provider_instance_id =
        extract_non_empty_str(obj, &["providerInstanceId", "provider_instance_id"]).or_else(|| {
            model_sel.and_then(|ms| {
                extract_non_empty_str(ms, &["providerInstanceId", "provider_instance_id"])
            })
        });

    V2ThreadPayloadMeta {
        parent_thread_id,
        worktree_path,
        workspace_root,
        model,
        reasoning_effort,
        provider,
        provider_instance_id,
    }
}

fn extract_attachment_summary(attachments: &[Value]) -> Option<String> {
    let mut labels = Vec::new();
    for item in attachments {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_name = extract_non_empty_str(
            obj,
            &["name", "fileName", "filename", "path", "filePath", "uri"],
        );
        let safe_label = raw_name
            .as_deref()
            .and_then(|raw| {
                let normalized = raw.replace('\\', "/");
                let base = normalized.rsplit('/').next().unwrap_or("").trim();
                (!base.is_empty()).then(|| base.to_owned())
            })
            .or_else(|| extract_non_empty_str(obj, &["mimeType", "mime_type", "mediaType", "type"]))
            .unwrap_or_else(|| "file".to_owned());
        labels.push(format!("[attachment: {safe_label}]"));
    }
    if labels.is_empty() {
        None
    } else {
        Some(labels.join("\n"))
    }
}

fn extract_text_from_parts_array(parts: &[Value]) -> String {
    let mut chunks = Vec::new();
    for item in parts {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                chunks.push(trimmed.to_owned());
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let p_type = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            p_type.as_str(),
            "" | "text" | "markdown" | "input_text" | "output_text"
        ) {
            let t = ["text", "content"]
                .iter()
                .find_map(|k| {
                    obj.get(*k)
                        .map(extract_text_from_value)
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_default();
            if !t.trim().is_empty() {
                chunks.push(t);
            }
        }
    }
    chunks.join("\n")
}

fn extract_metadata_from_parts_array(
    parts: &[Value],
    reasoning: &mut Option<String>,
    tool_name: &mut Option<String>,
    tool_input_preview: &mut Option<String>,
    tool_output_preview: &mut Option<String>,
) {
    for item in parts {
        let Some(p_obj) = item.as_object() else {
            continue;
        };
        let p_type = p_obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(p_type.as_str(), "reasoning" | "thinking" | "thought") && reasoning.is_none() {
            *reasoning =
                extract_non_empty_str(p_obj, &["text", "thinking", "reasoning", "content"]);
        } else if matches!(
            p_type.as_str(),
            "tool" | "tool_use" | "tool-invocation" | "tool_call" | "tool-call"
        ) && tool_name.is_none()
        {
            *tool_name = extract_non_empty_str(p_obj, &["name", "tool", "toolName", "tool_name"]);
            if tool_input_preview.is_none() {
                *tool_input_preview = p_obj
                    .get("input")
                    .or_else(|| p_obj.get("arguments"))
                    .or_else(|| p_obj.get("toolInput"))
                    .or_else(|| p_obj.get("tool_input"))
                    .and_then(value_to_preview);
            }
            if tool_output_preview.is_none() {
                *tool_output_preview = p_obj
                    .get("output")
                    .or_else(|| p_obj.get("result"))
                    .or_else(|| p_obj.get("toolOutput"))
                    .or_else(|| p_obj.get("tool_output"))
                    .and_then(value_to_preview);
            }
        }
    }
}

impl T3CodeImporter {
    fn default_db_paths() -> Vec<PathBuf> {
        resolve_default_db_paths_with_env(|key| std::env::var(key).ok())
            .into_iter()
            .filter(|p| p.is_file())
            .collect()
    }

    fn is_text_candidate_file(path: &Path) -> bool {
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
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" | "human" => Some(ImportedRole::User),
            "assistant" | "agent" | "model" => Some(ImportedRole::Assistant),
            "system" | "developer" => Some(ImportedRole::System),
            "tool" | "tool_result" | "toolresult" => Some(ImportedRole::Tool),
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

        let text = ["text", "content", "message"]
            .iter()
            .find_map(|k| {
                obj.get(*k)
                    .map(extract_text_from_value)
                    .filter(|s| !s.trim().is_empty())
            })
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
            if obj.contains_key("sessionId")
                || obj.contains_key("projectHash")
                || obj.contains_key("requests")
                || obj.contains_key("history")
                || obj.contains_key("workspaceDirectory")
            {
                return Err(ImportError::UnsupportedFormat(
                    "JSON document uses another tool's session metadata".to_owned(),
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

        let (mut model_hint, mut reasoning_effort_hint) = extract_model_and_effort_from_obj(obj);
        let (thread_model, thread_effort) = extract_model_and_effort_from_obj(thread);
        if thread_model.is_some() {
            model_hint = thread_model;
        }
        if thread_effort.is_some() {
            reasoning_effort_hint = thread_effort;
        }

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
                    let (m, e) = extract_model_and_effort_from_obj(item_obj);
                    if m.is_some() {
                        model_hint = m;
                    }
                    if e.is_some() {
                        reasoning_effort_hint = e;
                    }
                    Self::push_turn_obj(item_obj, &mut turns);
                }
            }
        }

        Ok(ParsedDoc {
            upstream_id,
            cwd_hint,
            title,
            model_hint,
            reasoning_effort_hint,
            turns,
            skipped_lines: 0,
        })
    }

    fn parse_jsonl_doc(content: &str) -> Result<ParsedDoc, ImportError> {
        let mut upstream_id: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut title: Option<String> = None;
        let mut model_hint: Option<String> = None;
        let mut reasoning_effort_hint: Option<String> = None;
        let mut turns = Vec::new();
        let mut is_other_tool = false;

        let skipped_lines = parse_jsonl_tolerant(content, |_, val| {
            let Some(obj) = val.as_object() else {
                return;
            };
            // 他ツール JSONL 誤認防止（Antigravity / Claude / Gemini / Copilot 等）
            if obj.contains_key("step_index")
                || obj.contains_key("conversation_id")
                || obj.contains_key("conversationId")
                || obj.contains_key("cascade_id")
                || obj.contains_key("trajectory_id")
                || obj.contains_key("sessionId")
                || obj.contains_key("projectHash")
                || obj.get("kind").is_some_and(Value::is_number)
            {
                is_other_tool = true;
                return;
            }
            let (m, e) = extract_model_and_effort_from_obj(obj);
            if m.is_some() {
                model_hint = m;
            }
            if e.is_some() {
                reasoning_effort_hint = e;
            }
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

        if is_other_tool {
            return Err(ImportError::UnsupportedFormat(
                "JSONL document matches another tool format".to_owned(),
            ));
        }

        Ok(ParsedDoc {
            upstream_id,
            cwd_hint,
            title,
            model_hint,
            reasoning_effort_hint,
            turns,
            skipped_lines,
        })
    }

    fn detect_schema(tables: &HashSet<String>) -> Option<T3SchemaVersion> {
        if tables.contains("orchestration_v2_projection_threads") {
            Some(T3SchemaVersion::V2)
        } else if tables.contains("projection_threads") {
            Some(T3SchemaVersion::V1)
        } else {
            None
        }
    }

    async fn load_project_roots(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        schema: T3SchemaVersion,
    ) -> HashMap<String, String> {
        let project_table = match schema {
            T3SchemaVersion::V2 => {
                if tables.contains("orchestration_v2_projection_projects") {
                    Some("orchestration_v2_projection_projects")
                } else if tables.contains("projection_projects") {
                    Some("projection_projects")
                } else {
                    None
                }
            }
            T3SchemaVersion::V1 => {
                if tables.contains("projection_projects") {
                    Some("projection_projects")
                } else {
                    None
                }
            }
        };

        let Some(table) = project_table else {
            return HashMap::new();
        };
        let Ok(cols) = table_columns(pool, table).await else {
            return HashMap::new();
        };
        let Some(id_col) = first_col(&cols, &["project_id", "id"]) else {
            return HashMap::new();
        };
        let root_col = first_col(
            &cols,
            &["workspace_root", "project_root", "root_path", "cwd"],
        );
        let payload_col = first_col(&cols, &["payload_json", "payload"]);
        if root_col.is_none() && payload_col.is_none() {
            return HashMap::new();
        }

        let root_expr = root_col
            .map(|c| format!("\"{c}\""))
            .unwrap_or_else(|| "NULL".to_owned());
        let payload_expr = payload_col
            .map(|c| format!("\"{c}\""))
            .unwrap_or_else(|| "NULL".to_owned());

        let sql = format!(
            "SELECT \"{id_col}\" AS pid, {root_expr} AS proot, {payload_expr} AS pjson FROM \"{table}\""
        );
        let Ok(rows) = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await else {
            return HashMap::new();
        };
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            if let Some(pid) = read_opt_string(&row, "pid") {
                let proot = read_opt_string(&row, "proot").or_else(|| {
                    read_opt_string(&row, "pjson").and_then(|raw| {
                        serde_json::from_str::<Value>(&raw).ok().and_then(|v| {
                            v.as_object().and_then(|obj| {
                                extract_non_empty_str(
                                    obj,
                                    &["workspaceRoot", "workspace_root", "projectRoot", "cwd"],
                                )
                            })
                        })
                    })
                });
                if let Some(root) = proot {
                    map.insert(pid, root);
                }
            }
        }
        map
    }

    async fn load_v2_provider_threads(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        target_thread_id: Option<&str>,
    ) -> Option<(
        HashMap<String, V2ProviderThreadInfo>,
        HashMap<String, V2ProviderThreadInfo>,
    )> {
        if !tables.contains("orchestration_v2_projection_provider_threads") {
            return None;
        }
        let Ok(cols) = table_columns(pool, "orchestration_v2_projection_provider_threads").await
        else {
            return Some((HashMap::new(), HashMap::new()));
        };

        let pt_id_col = first_col(&cols, &["provider_thread_id", "id"]);
        let tid_col = first_col(&cols, &["thread_id"]);
        let driver_col = first_col(
            &cols,
            &["driver", "driver_kind", "provider", "provider_name"],
        );
        let prov_inst_col = first_col(&cols, &["provider_instance_id"]);
        let prov_sess_col = first_col(
            &cols,
            &[
                "provider_session_id",
                "native_session_id",
                "external_session_id",
            ],
        );
        let payload_col = first_col(&cols, &["payload_json", "payload", "data"]);
        let updated_col = first_col(
            &cols,
            &["updated_at", "updated_at_ms", "created_at", "created_at_ms"],
        );

        let opt_col = |c: Option<&str>, alias: &str| match c {
            Some(name) => format!("\"{name}\" AS {alias}"),
            None => format!("NULL AS {alias}"),
        };
        let order_sql = match updated_col {
            Some(c) => format!("ORDER BY \"{c}\" ASC, rowid ASC"),
            None => "ORDER BY rowid ASC".to_owned(),
        };

        let filter_tid = match (target_thread_id, tid_col) {
            (Some(tid), Some(tcol)) => Some((tid, tcol)),
            _ => None,
        };
        let where_sql = match filter_tid {
            Some((_, tcol)) => format!("WHERE \"{tcol}\" = ?1 "),
            None => String::new(),
        };

        let sql = format!(
            "SELECT {}, {}, {}, {}, {}, {} FROM \"orchestration_v2_projection_provider_threads\" {where_sql}{order_sql}",
            opt_col(pt_id_col, "ptid"),
            opt_col(tid_col, "tid"),
            opt_col(driver_col, "drv"),
            opt_col(prov_inst_col, "pinst"),
            opt_col(prov_sess_col, "psess"),
            opt_col(payload_col, "pjson"),
        );

        let rows_res = if let Some((tid, _)) = filter_tid {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(tid)
                .fetch_all(pool)
                .await
        } else {
            sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await
        };
        let Ok(rows) = rows_res else {
            return Some((HashMap::new(), HashMap::new()));
        };

        let mut by_pt_id = HashMap::with_capacity(rows.len());
        let mut latest_by_tid = HashMap::with_capacity(rows.len());

        for row in rows {
            let pt_id = read_opt_string(&row, "ptid");
            let tid = read_opt_string(&row, "tid");
            let payload_val = read_opt_string(&row, "pjson")
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            let payload_obj = payload_val.as_ref().and_then(Value::as_object);

            let driver = read_opt_string(&row, "drv").or_else(|| {
                payload_obj.and_then(|o| {
                    extract_non_empty_str(o, &["driver", "driverKind", "driver_kind", "provider"])
                })
            });
            let provider_instance_id = read_opt_string(&row, "pinst").or_else(|| {
                payload_obj.and_then(|o| {
                    extract_non_empty_str(o, &["providerInstanceId", "provider_instance_id"])
                })
            });

            let native_ref_obj = payload_obj.and_then(|o| {
                o.get("nativeThreadRef")
                    .or_else(|| o.get("native_thread_ref"))
                    .and_then(Value::as_object)
            });

            let native_session_id = if let Some(ref_obj) = native_ref_obj {
                let strength = extract_non_empty_str(ref_obj, &["strength"]);
                if strength
                    .as_deref()
                    .is_none_or(|s| s.eq_ignore_ascii_case("strong"))
                {
                    extract_non_empty_str(ref_obj, &["nativeId", "native_id", "id"])
                } else {
                    // weak / none 等の非強参照は誤った --resume を防ぐため不採用（DirectHandover へ誘導）
                    None
                }
            } else {
                payload_obj
                    .and_then(|o| {
                        extract_non_empty_str(
                            o,
                            &[
                                "providerSessionId",
                                "provider_session_id",
                                "nativeSessionId",
                                "native_session_id",
                            ],
                        )
                    })
                    .or_else(|| read_opt_string(&row, "psess"))
                    .filter(|cand| pt_id.as_deref() != Some(cand.as_str()))
            };

            let info = V2ProviderThreadInfo {
                driver,
                provider_instance_id,
                native_session_id,
            };

            if let Some(id) = pt_id {
                by_pt_id.insert(id, info.clone());
            }
            if let Some(thread_id) = tid {
                latest_by_tid.insert(thread_id, info);
            }
        }

        Some((by_pt_id, latest_by_tid))
    }

    async fn load_v1_thread_sessions(
        pool: &SqlitePool,
        tables: &HashSet<String>,
    ) -> HashMap<String, (Option<String>, Option<String>)> {
        if !tables.contains("projection_thread_sessions") {
            return HashMap::new();
        }
        let Ok(cols) = table_columns(pool, "projection_thread_sessions").await else {
            return HashMap::new();
        };
        let Some(tid_col) = first_col(&cols, &["thread_id", "id"]) else {
            return HashMap::new();
        };
        let provider_col = first_col(&cols, &["provider_name", "provider", "default_provider"]);
        let ext_col = first_col(
            &cols,
            &[
                "provider_session_id",
                "provider_thread_id",
                "active_provider_thread_id",
                "external_session_id",
            ],
        );

        let prov_expr = provider_col
            .map(|c| format!("\"{c}\""))
            .unwrap_or_else(|| "NULL".to_owned());
        let ext_expr = ext_col
            .map(|c| format!("\"{c}\""))
            .unwrap_or_else(|| "NULL".to_owned());

        let sql = format!(
            "SELECT \"{tid_col}\" AS tid, {prov_expr} AS prov, {ext_expr} AS ext \
             FROM \"projection_thread_sessions\" ORDER BY rowid ASC"
        );
        let Ok(rows) = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await else {
            return HashMap::new();
        };
        let mut map = HashMap::new();
        for row in rows {
            if let Some(tid) = read_opt_string(&row, "tid") {
                let prov = read_opt_string(&row, "prov");
                let ext = read_opt_string(&row, "ext");
                map.insert(tid, (prov, ext));
            }
        }
        map
    }

    async fn query_threads(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        schema: T3SchemaVersion,
        target_thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<T3ThreadMeta>, ImportError> {
        let table = match schema {
            T3SchemaVersion::V2 => "orchestration_v2_projection_threads",
            T3SchemaVersion::V1 => "projection_threads",
        };
        let cols = table_columns(pool, table).await?;
        let id_col = first_col(&cols, &["thread_id", "id"]).ok_or_else(|| {
            ImportError::UnsupportedFormat(format!("T3 table '{table}' missing thread id column"))
        })?;
        let project_id_col = first_col(&cols, &["project_id"]);
        let title_col = first_col(&cols, &["title", "name"]);
        let ws_col = first_col(
            &cols,
            &["workspace_root", "project_root", "cwd", "working_dir"],
        );
        let wt_col = first_col(&cols, &["worktree_path"]);
        let prov_col = first_col(&cols, &["default_provider", "provider", "provider_name"]);
        let prov_inst_col = first_col(&cols, &["provider_instance_id"]);
        let ext_col = first_col(
            &cols,
            &[
                "active_provider_thread_id",
                "provider_thread_id",
                "provider_session_id",
            ],
        );
        let model_json_col = first_col(&cols, &["model_selection_json"]);
        let payload_col = first_col(&cols, &["payload_json", "payload"]);
        let updated_col = first_col(&cols, &["updated_at", "updated_at_ms"]);
        let created_col = first_col(&cols, &["created_at", "created_at_ms"]);
        let deleted_col = first_col(&cols, &["deleted_at", "archived_at"]);

        let opt_col = |c: Option<&str>, alias: &str| match c {
            Some(name) => format!("\"{name}\" AS {alias}"),
            None => format!("NULL AS {alias}"),
        };

        let mut where_clauses = Vec::new();
        if let Some(del) = deleted_col {
            where_clauses.push(format!("\"{del}\" IS NULL"));
        }
        if target_thread_id.is_some() {
            where_clauses.push(format!("\"{id_col}\" = ?1"));
        } else {
            // 1. delegated-task 内部子スレッド除外
            where_clauses.push(format!("\"{id_col}\" NOT LIKE 'thread:delegated-task:%'"));

            // 2. orchestration_v2_projection_subagents に登録された子スレッド除外
            if schema == T3SchemaVersion::V2
                && tables.contains("orchestration_v2_projection_subagents")
                && let Ok(sub_cols) =
                    table_columns(pool, "orchestration_v2_projection_subagents").await
                && sub_cols.contains("child_thread_id")
            {
                where_clauses.push(format!(
                    "\"{id_col}\" NOT IN (SELECT \"child_thread_id\" FROM \"orchestration_v2_projection_subagents\" WHERE \"child_thread_id\" IS NOT NULL)"
                ));
            }

            // 3. payload_json 内 lineage.parentThreadId が非空の子スレッド除外（空文字・空白は親スレッド扱い）
            if let Some(pcol) = payload_col {
                where_clauses.push(format!(
                    "CASE WHEN json_valid(\"{pcol}\") THEN NULLIF(TRIM(COALESCE(json_extract(\"{pcol}\", '$.lineage.parentThreadId'), json_extract(\"{pcol}\", '$.lineage.parent_thread_id'), json_extract(\"{pcol}\", '$.parentThreadId'), json_extract(\"{pcol}\", '$.parent_thread_id'))), '') ELSE NULL END IS NULL"
                ));
            }

            // 4. V2 でメッセージテーブルが存在する場合、メッセージ 0 件の空ドラフトスレッドを除外
            if schema == T3SchemaVersion::V2
                && tables.contains("orchestration_v2_projection_messages")
                && let Ok(msg_cols) =
                    table_columns(pool, "orchestration_v2_projection_messages").await
                && msg_cols.contains("thread_id")
            {
                let has_events = if tables.contains("orchestration_v2_events")
                    && let Ok(ev_cols) = table_columns(pool, "orchestration_v2_events").await
                {
                    first_col(&ev_cols, &["thread_id", "stream_id", "aggregate_id"])
                } else {
                    None
                };

                if let Some(ev_tid) = has_events {
                    where_clauses.push(format!(
                        "(EXISTS (SELECT 1 FROM \"orchestration_v2_projection_messages\" m WHERE m.\"thread_id\" = \"{table}\".\"{id_col}\") OR EXISTS (SELECT 1 FROM \"orchestration_v2_events\" e WHERE e.\"{ev_tid}\" = \"{table}\".\"{id_col}\"))"
                    ));
                } else {
                    where_clauses.push(format!(
                        "EXISTS (SELECT 1 FROM \"orchestration_v2_projection_messages\" m WHERE m.\"thread_id\" = \"{table}\".\"{id_col}\")"
                    ));
                }
            }
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_clauses.join(" AND "))
        };

        let order_sql = match updated_col.or(created_col) {
            Some(c) => format!(" ORDER BY \"{c}\" DESC, rowid DESC"),
            None => " ORDER BY rowid DESC".to_owned(),
        };

        let sql = format!(
            "SELECT \"{id_col}\" AS tid, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
             FROM \"{table}\"{where_sql}{order_sql} LIMIT {}",
            opt_col(project_id_col, "pid"),
            opt_col(title_col, "title"),
            opt_col(ws_col, "ws"),
            opt_col(wt_col, "wt"),
            opt_col(prov_col, "prov"),
            opt_col(prov_inst_col, "pinst"),
            opt_col(ext_col, "ext"),
            opt_col(model_json_col, "mjson"),
            opt_col(payload_col, "pjson"),
            opt_col(updated_col, "upd"),
            opt_col(created_col, "crt"),
            limit.max(1)
        );

        let rows = if let Some(tid) = target_thread_id {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(tid)
                .fetch_all(pool)
                .await
        } else {
            sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await
        }
        .map_err(|err| ImportError::ParseFailed(format!("failed to query T3 threads: {err}")))?;

        let projects = Self::load_project_roots(pool, tables, schema).await;
        let v1_sessions = if schema == T3SchemaVersion::V1 {
            Self::load_v1_thread_sessions(pool, tables).await
        } else {
            HashMap::new()
        };
        let v2_provider_threads = if schema == T3SchemaVersion::V2 {
            Self::load_v2_provider_threads(pool, tables, target_thread_id).await
        } else {
            None
        };

        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(thread_id) = read_opt_string(&row, "tid") else {
                continue;
            };

            let payload_meta = read_opt_string(&row, "pjson")
                .map(|raw| parse_v2_thread_payload(&raw))
                .unwrap_or_default();

            // Rust 側二重検査: 一覧探索時は lineage.parentThreadId 非空の子スレッドを除外
            if target_thread_id.is_none() && payload_meta.parent_thread_id.is_some() {
                continue;
            }

            let project_id = read_opt_string(&row, "pid");
            let title = read_opt_string(&row, "title");
            let ws_direct = read_opt_string(&row, "ws");
            let worktree_path_hint = read_opt_string(&row, "wt").or(payload_meta.worktree_path);
            let cwd_hint = ws_direct
                .or_else(|| project_id.as_deref().and_then(|p| projects.get(p).cloned()))
                .or(payload_meta.workspace_root)
                .or_else(|| worktree_path_hint.clone());

            let (json_prov, json_model, json_effort) = read_opt_string(&row, "mjson")
                .map(|raw| extract_provider_and_model_from_json(&raw))
                .unwrap_or((None, None, None));
            let model_hint = json_model.or(payload_meta.model);
            let reasoning_effort_hint = json_effort.or(payload_meta.reasoning_effort);

            let active_pt_id = read_opt_string(&row, "ext");
            let v1_sess = v1_sessions.get(&thread_id);
            let v2_pt_info = v2_provider_threads.as_ref().and_then(|(by_pt, by_tid)| {
                active_pt_id
                    .as_deref()
                    .and_then(|id| by_pt.get(id))
                    .or_else(|| by_tid.get(&thread_id))
            });

            let provider_raw = v2_pt_info
                .and_then(|info| info.driver.clone())
                .or_else(|| read_opt_string(&row, "prov"))
                .or(json_prov)
                .or(payload_meta.provider)
                .or_else(|| v2_pt_info.and_then(|info| info.provider_instance_id.clone()))
                .or_else(|| read_opt_string(&row, "pinst"))
                .or(payload_meta.provider_instance_id)
                .or_else(|| v1_sess.and_then(|(p, _)| p.clone()));

            // orchestration_v2_projection_provider_threads テーブルが存在する実 V2 DB では
            // 内部キー active_provider_thread_id をそのまま流用せず、真の nativeId のみを採用する
            let provider_thread_id = if v2_provider_threads.is_some() {
                v2_pt_info.and_then(|info| info.native_session_id.clone())
            } else {
                active_pt_id.or_else(|| v1_sess.and_then(|(_, e)| e.clone()))
            };

            let updated_at_ms =
                read_opt_timestamp_ms(&row, "upd").or_else(|| read_opt_timestamp_ms(&row, "crt"));

            results.push(T3ThreadMeta {
                thread_id,
                title,
                cwd_hint,
                worktree_path_hint,
                provider_raw,
                provider_thread_id,
                model_hint,
                reasoning_effort_hint,
                updated_at_ms,
            });
        }
        Ok(results)
    }

    async fn query_thread_messages(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        schema: T3SchemaVersion,
        thread_id: &str,
    ) -> Result<
        (
            Vec<ImportedTurn>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
        ImportError,
    > {
        let msg_table = match schema {
            T3SchemaVersion::V2 => "orchestration_v2_projection_messages",
            T3SchemaVersion::V1 => "projection_thread_messages",
        };

        if tables.contains(msg_table) {
            let cols = table_columns(pool, msg_table).await?;
            if let Some(tid_col) = first_col(&cols, &["thread_id"]) {
                let role_col = first_col(&cols, &["role", "author", "sender"]);
                let text_col = first_col(&cols, &["content", "text", "body", "message"]);
                let parts_col = first_col(&cols, &["parts_json", "parts"]);
                let payload_col = first_col(&cols, &["payload_json", "payload", "data"]);
                let search_text_col = first_col(&cols, &["search_text"]);
                let reasoning_col = first_col(&cols, &["reasoning", "thinking"]);
                let tool_name_col = first_col(&cols, &["tool_name", "toolName"]);
                let tool_in_col = first_col(&cols, &["tool_input_json", "tool_input", "input"]);
                let tool_out_col = first_col(&cols, &["tool_output_json", "tool_output", "output"]);
                let ts_col = first_col(&cols, &["created_at", "created_at_ms", "timestamp"]);
                let seq_col = first_col(&cols, &["seq", "sequence", "message_index"]);

                let opt_col = |c: Option<&str>, alias: &str| match c {
                    Some(name) => format!("\"{name}\" AS {alias}"),
                    None => format!("NULL AS {alias}"),
                };

                let order_sql = match (seq_col, ts_col) {
                    (Some(s), Some(t)) => format!("ORDER BY \"{s}\" ASC, \"{t}\" ASC, rowid ASC"),
                    (Some(s), None) => format!("ORDER BY \"{s}\" ASC, rowid ASC"),
                    (None, Some(t)) => format!("ORDER BY \"{t}\" ASC, rowid ASC"),
                    (None, None) => "ORDER BY rowid ASC".to_owned(),
                };

                let sql = format!(
                    "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM \"{msg_table}\" \
                     WHERE \"{tid_col}\" = ?1 {order_sql}",
                    opt_col(role_col, "role"),
                    opt_col(text_col, "text"),
                    opt_col(parts_col, "parts"),
                    opt_col(payload_col, "pjson"),
                    opt_col(search_text_col, "stext"),
                    opt_col(reasoning_col, "reasoning"),
                    opt_col(tool_name_col, "tname"),
                    opt_col(tool_in_col, "tin"),
                    opt_col(tool_out_col, "tout"),
                    opt_col(ts_col, "ts"),
                );

                let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(thread_id)
                    .fetch_all(pool)
                    .await
                    .map_err(|err| {
                        ImportError::ParseFailed(format!("failed to query T3 messages: {err}"))
                    })?;

                let mut turns = Vec::new();
                let mut latest_model: Option<String> = None;
                let mut latest_effort: Option<String> = None;
                for row in rows {
                    let payload_val = read_opt_string(&row, "pjson")
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                    let payload_obj = payload_val.as_ref().and_then(Value::as_object);
                    if let Some(o) = payload_obj {
                        let (m, e) = extract_model_and_effort_from_obj(o);
                        if m.is_some() {
                            latest_model = m;
                        }
                        if e.is_some() {
                            latest_effort = e;
                        }
                    }

                    let Some(role_raw) = read_opt_string(&row, "role").or_else(|| {
                        payload_obj.and_then(|o| extract_non_empty_str(o, &["role", "author"]))
                    }) else {
                        continue;
                    };
                    let Some(role) = Self::parse_role(&role_raw) else {
                        continue;
                    };

                    // 第 1 優先: payload_json ($.text -> $.content -> $.message -> $.parts)
                    let mut text = payload_obj
                        .map(|o| {
                            ["text", "content", "message"]
                                .iter()
                                .find_map(|k| {
                                    o.get(*k)
                                        .map(extract_text_from_value)
                                        .filter(|s| !s.trim().is_empty())
                                })
                                .or_else(|| {
                                    o.get("parts")
                                        .and_then(Value::as_array)
                                        .map(|parts| extract_text_from_parts_array(parts))
                                })
                                .unwrap_or_default()
                        })
                        .unwrap_or_default();

                    let mut reasoning = payload_obj.and_then(|o| {
                        extract_non_empty_str(o, &["reasoning", "reasoningText", "thinking"])
                    });
                    let mut tool_name = payload_obj
                        .and_then(|o| extract_non_empty_str(o, &["toolName", "tool_name"]));
                    let mut tool_input_preview = payload_obj.and_then(|o| {
                        o.get("toolInput")
                            .or_else(|| o.get("tool_input"))
                            .or_else(|| o.get("input"))
                            .or_else(|| o.get("arguments"))
                            .and_then(value_to_preview)
                    });
                    let mut tool_output_preview = payload_obj.and_then(|o| {
                        o.get("toolOutput")
                            .or_else(|| o.get("tool_output"))
                            .or_else(|| o.get("output"))
                            .or_else(|| o.get("result"))
                            .and_then(value_to_preview)
                    });

                    if let Some(o) = payload_obj {
                        for arr_key in ["parts", "content"] {
                            if let Some(arr) = o.get(arr_key).and_then(Value::as_array) {
                                extract_metadata_from_parts_array(
                                    arr,
                                    &mut reasoning,
                                    &mut tool_name,
                                    &mut tool_input_preview,
                                    &mut tool_output_preview,
                                );
                            }
                        }
                        for tc_key in ["toolCalls", "tool_calls"] {
                            if let Some(arr) = o.get(tc_key).and_then(Value::as_array) {
                                for tc in arr {
                                    let Some(tc_obj) = tc.as_object() else {
                                        continue;
                                    };
                                    if tool_name.is_none() {
                                        tool_name = extract_non_empty_str(
                                            tc_obj,
                                            &["toolName", "tool_name", "name", "tool"],
                                        );
                                    }
                                    if tool_input_preview.is_none() {
                                        tool_input_preview = tc_obj
                                            .get("toolInput")
                                            .or_else(|| tc_obj.get("tool_input"))
                                            .or_else(|| tc_obj.get("input"))
                                            .or_else(|| tc_obj.get("arguments"))
                                            .and_then(value_to_preview);
                                    }
                                    if tool_output_preview.is_none() {
                                        tool_output_preview = tc_obj
                                            .get("toolOutput")
                                            .or_else(|| tc_obj.get("tool_output"))
                                            .or_else(|| tc_obj.get("output"))
                                            .or_else(|| tc_obj.get("result"))
                                            .and_then(value_to_preview);
                                    }
                                }
                            }
                        }
                    }

                    // 第 2 優先: 既存 SQL カラム (content/text, reasoning, tool_*)
                    if text.trim().is_empty()
                        && let Some(sql_text) = read_opt_string(&row, "text")
                    {
                        text = sql_text;
                    }
                    if reasoning.is_none() {
                        reasoning = read_opt_string(&row, "reasoning");
                    }
                    if tool_name.is_none() {
                        tool_name = read_opt_string(&row, "tname");
                    }
                    if tool_input_preview.is_none() {
                        tool_input_preview = read_opt_string(&row, "tin").map(|s| {
                            serde_json::from_str::<Value>(&s)
                                .ok()
                                .and_then(|v| value_to_preview(&v))
                                .unwrap_or_else(|| truncate_chars(&s, MAX_TOOL_PREVIEW_CHARS))
                        });
                    }
                    if tool_output_preview.is_none() {
                        tool_output_preview = read_opt_string(&row, "tout").map(|s| {
                            serde_json::from_str::<Value>(&s)
                                .ok()
                                .and_then(|v| value_to_preview(&v))
                                .unwrap_or_else(|| truncate_chars(&s, MAX_TOOL_PREVIEW_CHARS))
                        });
                    }

                    // 第 3 優先: 既存 SQL parts_json / parts カラム
                    if let Some(parts_raw) = read_opt_string(&row, "parts")
                        && let Ok(parts_val) = serde_json::from_str::<Value>(&parts_raw)
                    {
                        if text.trim().is_empty() {
                            text = extract_text_from_value(&parts_val);
                        }
                        if let Some(arr) = parts_val.as_array() {
                            extract_metadata_from_parts_array(
                                arr,
                                &mut reasoning,
                                &mut tool_name,
                                &mut tool_input_preview,
                                &mut tool_output_preview,
                            );
                        }
                    }

                    // 第 4 優先: SQL search_text カラム
                    if text.trim().is_empty()
                        && let Some(search_text) = read_opt_string(&row, "stext")
                    {
                        text = search_text;
                    }

                    // 添付ファイル補完: 個人絶対パスを含まないベース名/MIME のみ記録
                    if text.trim().is_empty()
                        && let Some(attachments) = payload_obj
                            .and_then(|o| o.get("attachments"))
                            .and_then(Value::as_array)
                        && let Some(summary) = extract_attachment_summary(attachments)
                    {
                        text = summary;
                    }

                    let timestamp_ms = read_opt_timestamp_ms(&row, "ts").or_else(|| {
                        payload_obj.and_then(|o| {
                            o.get("createdAt")
                                .or_else(|| o.get("created_at"))
                                .or_else(|| o.get("timestamp"))
                                .and_then(parse_timestamp_ms)
                        })
                    });

                    if text.trim().is_empty()
                        && reasoning.is_none()
                        && tool_name.is_none()
                        && tool_output_preview.is_none()
                    {
                        continue;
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

                if !turns.is_empty() {
                    return Ok((turns, None, latest_model, latest_effort));
                }
            }
        }

        // フォールバック: V2 イベントログ (orchestration_v2_events) から復元
        if schema == T3SchemaVersion::V2 && tables.contains("orchestration_v2_events") {
            return Self::query_v2_events_fallback(pool, thread_id).await;
        }

        Ok((Vec::new(), None, None, None))
    }

    async fn query_v2_events_fallback(
        pool: &SqlitePool,
        thread_id: &str,
    ) -> Result<
        (
            Vec<ImportedTurn>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
        ImportError,
    > {
        let cols = table_columns(pool, "orchestration_v2_events").await?;
        let Some(tid_col) = first_col(&cols, &["thread_id", "stream_id", "aggregate_id"]) else {
            return Ok((Vec::new(), None, None, None));
        };
        let payload_col = first_col(&cols, &["payload_json", "payload", "data"]);
        let type_col = first_col(&cols, &["event_type", "type", "kind"]);
        let ts_col = first_col(&cols, &["created_at", "occurred_at", "timestamp"]);
        let seq_col = first_col(&cols, &["seq", "sequence"]);

        let Some(payload_col) = payload_col else {
            return Ok((Vec::new(), None, None, None));
        };

        let type_expr = type_col
            .map(|c| format!("\"{c}\" AS etype"))
            .unwrap_or_else(|| "NULL AS etype".to_owned());
        let ts_expr = ts_col
            .map(|c| format!("\"{c}\" AS ts"))
            .unwrap_or_else(|| "NULL AS ts".to_owned());
        let order_sql = seq_col
            .map(|s| format!("ORDER BY \"{s}\" ASC, rowid ASC"))
            .unwrap_or_else(|| "ORDER BY rowid ASC".to_owned());

        let sql = format!(
            "SELECT {type_expr}, \"{payload_col}\" AS payload, {ts_expr} \
             FROM \"orchestration_v2_events\" WHERE \"{tid_col}\" = ?1 {order_sql}"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(thread_id)
            .fetch_all(pool)
            .await
            .map_err(|err| {
                ImportError::ParseFailed(format!("failed to query T3 v2 events: {err}"))
            })?;

        let mut turns = Vec::new();
        let mut discovered_ext_id: Option<String> = None;
        let mut latest_model: Option<String> = None;
        let mut latest_effort: Option<String> = None;

        for row in rows {
            let etype = read_opt_string(&row, "etype").unwrap_or_default();
            let Some(payload_raw) = read_opt_string(&row, "payload") else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&payload_raw) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };

            let (m, e) = extract_model_and_effort_from_obj(obj);
            if m.is_some() {
                latest_model = m;
            }
            if e.is_some() {
                latest_effort = e;
            }

            if discovered_ext_id.is_none() {
                discovered_ext_id = extract_non_empty_str(
                    obj,
                    &[
                        "providerThreadId",
                        "provider_thread_id",
                        "providerSessionId",
                        "external_session_id",
                    ],
                );
            }

            let ts = read_opt_timestamp_ms(&row, "ts");
            if let Some(msg) = obj.get("message").and_then(Value::as_object) {
                let (msg_m, msg_e) = extract_model_and_effort_from_obj(msg);
                if msg_m.is_some() {
                    latest_model = msg_m;
                }
                if msg_e.is_some() {
                    latest_effort = msg_e;
                }
                Self::push_turn_obj(msg, &mut turns);
                if let Some(last) = turns.last_mut()
                    && last.timestamp_ms.is_none()
                {
                    last.timestamp_ms = ts;
                }
                continue;
            }

            let etype_lower = etype.to_ascii_lowercase();
            if etype_lower.contains("user") || etype_lower.contains("prompt") {
                let text = ["text", "content", "prompt"]
                    .iter()
                    .find_map(|k| {
                        obj.get(*k)
                            .map(extract_text_from_value)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    turns.push(ImportedTurn {
                        turn_id: format!("t3-turn-{}", turns.len() + 1),
                        role: ImportedRole::User,
                        text,
                        reasoning: None,
                        tool_name: None,
                        tool_input_preview: None,
                        tool_output_preview: None,
                        timestamp_ms: ts,
                    });
                }
            } else if etype_lower.contains("assistant") || etype_lower.contains("response") {
                let text = ["text", "content"]
                    .iter()
                    .find_map(|k| {
                        obj.get(*k)
                            .map(extract_text_from_value)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or_default();
                let reasoning = extract_non_empty_str(obj, &["reasoning", "thinking"]);
                let tool_name = extract_non_empty_str(obj, &["toolName", "tool_name"]);
                let tool_input_preview = obj
                    .get("toolInput")
                    .or_else(|| obj.get("tool_input"))
                    .and_then(value_to_preview);
                let tool_output_preview = obj
                    .get("toolOutput")
                    .or_else(|| obj.get("tool_output"))
                    .and_then(value_to_preview);
                if !text.trim().is_empty()
                    || reasoning.is_some()
                    || tool_name.is_some()
                    || tool_output_preview.is_some()
                {
                    turns.push(ImportedTurn {
                        turn_id: format!("t3-turn-{}", turns.len() + 1),
                        role: ImportedRole::Assistant,
                        text,
                        reasoning,
                        tool_name,
                        tool_input_preview,
                        tool_output_preview,
                        timestamp_ms: ts,
                    });
                }
            } else {
                Self::push_turn_obj(obj, &mut turns);
            }
        }

        Ok((turns, discovered_ext_id, latest_model, latest_effort))
    }

    fn discover_sqlite_db(
        db_path: &Path,
        per_db_limit: usize,
    ) -> Result<Vec<DiscoveredSessionCandidate>, ImportError> {
        with_sqlite_snapshot(db_path, move |pool, meta| async move {
            let tables = list_tables(&pool).await?;
            let Some(schema) = Self::detect_schema(&tables) else {
                return Err(ImportError::UnsupportedFormat(
                    "SQLite database does not contain T3 Code tables".to_owned(),
                ));
            };

            let threads = Self::query_threads(&pool, &tables, schema, None, per_db_limit).await?;
            let display_hint = normalize_display_hint(&meta.canonical_source_path);
            let mut candidates = Vec::with_capacity(threads.len());

            for thread in threads {
                let mapped_driver = thread
                    .provider_raw
                    .as_deref()
                    .and_then(map_t3_provider_to_driver);
                let sanitized_ext = sanitize_upstream_session_id(thread.provider_thread_id);
                let native_avail = mapped_driver.is_some() && sanitized_ext.is_some();
                let source_provider_hint = mapped_driver
                    .map(str::to_owned)
                    .or_else(|| thread.provider_raw.clone());
                let title = thread
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, 120));

                candidates.push(DiscoveredSessionCandidate {
                    file: DiscoveredSourceFile {
                        source_kind: ImportSourceKind::T3Code,
                        path: meta.canonical_source_path.clone(),
                        source_display_hint: display_hint.clone(),
                        source_session_key: format!("t3_code:{}", thread.thread_id),
                        title,
                        cwd_hint: thread.cwd_hint,
                        file_size_bytes: meta.total_bytes,
                        modified_at_ms: thread.updated_at_ms.or(meta.modified_at_ms),
                    },
                    worktree_path_hint: thread.worktree_path_hint,
                    source_provider_hint,
                    native_resume_driver_id: if native_avail {
                        mapped_driver.map(str::to_owned)
                    } else {
                        None
                    },
                    native_resume_available: native_avail,
                    estimated_turn_count: None,
                });
            }

            Ok(candidates)
        })
    }

    fn parse_sqlite_session(
        db_path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let target_tid = source_session_key
            .map(|k| strip_source_key_prefix(k, ImportSourceKind::T3Code))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        with_sqlite_snapshot(db_path, move |pool, meta| async move {
            let tables = list_tables(&pool).await?;
            let Some(schema) = Self::detect_schema(&tables) else {
                return Err(ImportError::UnsupportedFormat(
                    "SQLite database does not contain T3 Code tables".to_owned(),
                ));
            };

            let threads =
                Self::query_threads(&pool, &tables, schema, target_tid.as_deref(), 1).await?;
            let Some(thread) = threads.into_iter().next() else {
                return Err(ImportError::ParseFailed(match target_tid {
                    Some(tid) => format!("T3 Code thread '{tid}' not found in database"),
                    None => "no T3 Code threads found in database".to_owned(),
                }));
            };

            let (turns, fallback_ext_id, msg_model, msg_effort) =
                Self::query_thread_messages(&pool, &tables, schema, &thread.thread_id).await?;
            if turns.is_empty() {
                return Err(ImportError::ParseFailed(format!(
                    "no valid conversation turns found in T3 Code thread '{}'",
                    thread.thread_id
                )));
            }

            let mapped_driver = thread
                .provider_raw
                .as_deref()
                .and_then(map_t3_provider_to_driver);
            let upstream_session_id =
                sanitize_upstream_session_id(thread.provider_thread_id.or(fallback_ext_id));
            let native_resume_supported = mapped_driver.is_some() && upstream_session_id.is_some();
            let native_resume_driver_id = if native_resume_supported {
                mapped_driver.map(str::to_owned)
            } else {
                None
            };
            let source_provider_hint = mapped_driver
                .map(str::to_owned)
                .or_else(|| thread.provider_raw.clone());

            let source_display_hint = normalize_display_hint(&meta.canonical_source_path);
            let title = derive_title(thread.title.as_deref(), &turns, &source_display_hint);
            let bound_ext = if native_resume_supported {
                upstream_session_id.as_deref()
            } else {
                None
            };
            let normalized_events = turns_to_normalized_events(&turns, bound_ext);

            let conversation = ImportedConversation {
                source_kind: ImportSourceKind::T3Code,
                source_session_key: format!("t3_code:{}", thread.thread_id),
                source_file_sha256: meta.db_family_sha256,
                source_display_hint,
                title,
                cwd_hint: thread.cwd_hint,
                upstream_session_id,
                native_resume_supported,
                native_resume_driver_id,
                turns,
                normalized_events,
                skipped_lines: 0,
            };

            // スレッド単位の model_selection_json（現在選択中のモデル・Effort 正本）を優先し、
            // スレッド側に未設定の項目のみメッセージ／イベント履歴の最新値で補完する。
            Ok(ImportedSessionBundle {
                conversation,
                worktree_path_hint: thread.worktree_path_hint,
                source_provider_hint,
                model_hint: thread.model_hint.or(msg_model),
                reasoning_effort_hint: thread.reasoning_effort_hint.or(msg_effort),
            })
        })
    }

    fn parse_text_export_bundle(&self, path: &Path) -> Result<ImportedSessionBundle, ImportError> {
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

        // エクスポート JSON/JSONL は常に native_resume_driver_id = None -> native_resume_supported = false
        let conversation = build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            doc.title.as_deref(),
            doc.cwd_hint,
            doc.upstream_id,
            None,
            doc.turns,
            doc.skipped_lines,
        )?;
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: None,
            model_hint: doc.model_hint,
            reasoning_effort_hint: doc.reasoning_effort_hint,
        })
    }

    fn parse_text_export(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        Ok(self.parse_text_export_bundle(path)?.conversation)
    }
}

impl SessionImporter for T3CodeImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::T3Code
    }

    fn display_name(&self) -> &'static str {
        "T3 Code"
    }

    /// T3 Code はスレッド毎のプロバイダに応じて動的解決するため既定固定値は `None`。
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

        let mut seen_keys = HashSet::new();
        let mut results = Vec::new();

        // 1. SQLite DB の探索（statev2.sqlite を state.sqlite より優先し重複除外）
        let mut db_paths = if ctx.explicit_roots.is_empty() {
            Self::default_db_paths()
        } else {
            let mut found = Vec::new();
            for root in &ctx.explicit_roots {
                found.extend(walk_sqlite_files(
                    root,
                    DEFAULT_MAX_DISCOVER_DEPTH,
                    T3_SQLITE_FILE_NAMES,
                ));
            }
            // statev2.sqlite を先頭へ並べる
            found.sort_by_key(|p| {
                let is_v2 = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("statev2.sqlite"));
                (!is_v2, p.clone())
            });
            dedup_paths(found)
        };
        db_paths.truncate(16);

        for db_path in db_paths {
            if results.len() >= limit {
                break;
            }
            if let Ok(candidates) = Self::discover_sqlite_db(&db_path, limit) {
                for cand in candidates {
                    if results.len() >= limit {
                        break;
                    }
                    if seen_keys.insert(cand.file.source_session_key.clone()) {
                        results.push(cand);
                    }
                }
            }
        }

        // 2. 明示パス指定時は従来のエクスポート JSON/JSONL も探索（100% 後方互換）
        if !ctx.explicit_roots.is_empty() && results.len() < limit {
            for root in &ctx.explicit_roots {
                for path in walk_regular_files(root, DEFAULT_MAX_DISCOVER_DEPTH) {
                    if results.len() >= limit {
                        break;
                    }
                    if !Self::is_text_candidate_file(&path) {
                        continue;
                    }
                    if let Ok(conv) = self.parse_text_export(&path) {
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
        }

        results
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        if is_sqlite_extension(path) {
            return Ok(Self::parse_sqlite_session(path, None)?.conversation);
        }
        self.parse_text_export(path)
    }

    fn parse_session(
        &self,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        if is_sqlite_extension(path) {
            return Self::parse_sqlite_session(path, source_session_key);
        }
        let bundle = self.parse_text_export_bundle(path)?;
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

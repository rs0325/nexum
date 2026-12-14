//! T3 Code（SQLite V2/V1 `statev2.sqlite` / `state.sqlite` およびエクスポート JSON/JSONL）
//! 読み取り専用セッションインポーター。
//!
//! 稼働中 T3 Code の SQLite DB 本体には直接接続せず、`sqlite_snapshot::with_sqlite_snapshot`
//! 経由で一時ディレクトリ上の読み取り専用スナップショットから動的スキーマ検出で安全に読み取る。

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
    derive_title, extract_non_empty_str, extract_text_from_value, is_blocked_db_path,
    is_sqlite_extension, normalize_display_hint, parse_jsonl_tolerant, parse_timestamp_ms,
    read_verified_file, sanitize_upstream_session_id, strip_source_key_prefix, strip_utf8_bom,
    truncate_chars, turns_to_normalized_events, value_to_preview, walk_regular_files,
    walk_sqlite_files,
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
    updated_at_ms: Option<u64>,
}

/// T3 Code プロバイダ識別子を Nexum ネイティブドライバー ID へ写像する。
pub fn map_t3_provider_to_driver(raw: &str) -> Option<&'static str> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "codex" | "codex-acp" | "codex_acp" | "openai-codex" => Some("acp:codex"),
        "claudeagent" | "claude" | "claude-code" | "claude_code" | "claude-cli" => {
            Some("claude-cli")
        }
        "antigravity" | "agy" | "antigravity-acp" | "antigravity_acp" => Some("acp:agy"),
        "gemini" | "gemini-cli" | "gemini_cli" | "gemini-acp" => Some("acp:gemini"),
        "opencode" | "opencode-acp" | "opencode_acp" => Some("acp:opencode"),
        _ => None,
    }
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

fn extract_provider_and_model_from_json(raw_json: &str) -> (Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return (None, None);
    };
    let Some(obj) = val.as_object() else {
        return (None, None);
    };
    let provider = extract_non_empty_str(obj, &["provider", "driverKind", "driver_kind", "agent"]);
    let model = extract_non_empty_str(obj, &["model", "modelId", "model_id"]);
    (provider, model)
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
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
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

        let text = obj
            .get("text")
            .or_else(|| obj.get("content"))
            .or_else(|| obj.get("message"))
            .map(extract_text_from_value)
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
                    Self::push_turn_obj(item_obj, &mut turns);
                }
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
        let Some(root_col) = first_col(
            &cols,
            &["workspace_root", "project_root", "root_path", "cwd"],
        ) else {
            return HashMap::new();
        };

        let sql = format!("SELECT \"{id_col}\" AS pid, \"{root_col}\" AS proot FROM \"{table}\"");
        let Ok(rows) = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await else {
            return HashMap::new();
        };
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            if let (Some(pid), Some(proot)) =
                (read_opt_string(&row, "pid"), read_opt_string(&row, "proot"))
            {
                map.insert(pid, proot);
            }
        }
        map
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
        let ext_col = first_col(
            &cols,
            &[
                "active_provider_thread_id",
                "provider_thread_id",
                "provider_session_id",
            ],
        );
        let model_json_col = first_col(&cols, &["model_selection_json"]);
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
            "SELECT \"{id_col}\" AS tid, {}, {}, {}, {}, {}, {}, {}, {}, {} \
             FROM \"{table}\"{where_sql}{order_sql} LIMIT {}",
            opt_col(project_id_col, "pid"),
            opt_col(title_col, "title"),
            opt_col(ws_col, "ws"),
            opt_col(wt_col, "wt"),
            opt_col(prov_col, "prov"),
            opt_col(ext_col, "ext"),
            opt_col(model_json_col, "mjson"),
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

        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(thread_id) = read_opt_string(&row, "tid") else {
                continue;
            };
            let project_id = read_opt_string(&row, "pid");
            let title = read_opt_string(&row, "title");
            let ws_direct = read_opt_string(&row, "ws");
            let worktree_path_hint = read_opt_string(&row, "wt");
            let cwd_hint = ws_direct
                .or_else(|| project_id.as_deref().and_then(|p| projects.get(p).cloned()))
                .or_else(|| worktree_path_hint.clone());

            let (json_prov, model_hint) = read_opt_string(&row, "mjson")
                .map(|raw| extract_provider_and_model_from_json(&raw))
                .unwrap_or((None, None));
            let v1_sess = v1_sessions.get(&thread_id);
            let provider_raw = read_opt_string(&row, "prov")
                .or(json_prov)
                .or_else(|| v1_sess.and_then(|(p, _)| p.clone()));
            let provider_thread_id =
                read_opt_string(&row, "ext").or_else(|| v1_sess.and_then(|(_, e)| e.clone()));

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
    ) -> Result<(Vec<ImportedTurn>, Option<String>), ImportError> {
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
                    "SELECT {}, {}, {}, {}, {}, {}, {}, {} FROM \"{msg_table}\" \
                     WHERE \"{tid_col}\" = ?1 {order_sql}",
                    opt_col(role_col, "role"),
                    opt_col(text_col, "text"),
                    opt_col(parts_col, "parts"),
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
                for row in rows {
                    let Some(role_raw) = read_opt_string(&row, "role") else {
                        continue;
                    };
                    let Some(role) = Self::parse_role(&role_raw) else {
                        continue;
                    };
                    let mut text = read_opt_string(&row, "text").unwrap_or_default();
                    let mut reasoning = read_opt_string(&row, "reasoning");
                    let mut tool_name = read_opt_string(&row, "tname");
                    let mut tool_input_preview = read_opt_string(&row, "tin").map(|s| {
                        serde_json::from_str::<Value>(&s)
                            .ok()
                            .and_then(|v| value_to_preview(&v))
                            .unwrap_or_else(|| truncate_chars(&s, MAX_TOOL_PREVIEW_CHARS))
                    });
                    let mut tool_output_preview = read_opt_string(&row, "tout").map(|s| {
                        serde_json::from_str::<Value>(&s)
                            .ok()
                            .and_then(|v| value_to_preview(&v))
                            .unwrap_or_else(|| truncate_chars(&s, MAX_TOOL_PREVIEW_CHARS))
                    });

                    if let Some(parts_raw) = read_opt_string(&row, "parts")
                        && let Ok(parts_val) = serde_json::from_str::<Value>(&parts_raw)
                    {
                        if text.is_empty() {
                            text = extract_text_from_value(&parts_val);
                        }
                        if let Some(arr) = parts_val.as_array() {
                            for item in arr {
                                let Some(p_obj) = item.as_object() else {
                                    continue;
                                };
                                let p_type =
                                    p_obj.get("type").and_then(Value::as_str).unwrap_or("");
                                if matches!(p_type, "reasoning" | "thinking") && reasoning.is_none()
                                {
                                    reasoning = extract_non_empty_str(
                                        p_obj,
                                        &["text", "thinking", "reasoning"],
                                    );
                                } else if matches!(p_type, "tool" | "tool_use" | "tool-invocation")
                                    && tool_name.is_none()
                                {
                                    tool_name = extract_non_empty_str(p_obj, &["name", "tool"]);
                                    if tool_input_preview.is_none() {
                                        tool_input_preview =
                                            p_obj.get("input").and_then(value_to_preview);
                                    }
                                    if tool_output_preview.is_none() {
                                        tool_output_preview =
                                            p_obj.get("output").and_then(value_to_preview);
                                    }
                                }
                            }
                        }
                    }

                    let timestamp_ms = read_opt_timestamp_ms(&row, "ts");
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
                    return Ok((turns, None));
                }
            }
        }

        // フォールバック: V2 イベントログ (orchestration_v2_events) から復元
        if schema == T3SchemaVersion::V2 && tables.contains("orchestration_v2_events") {
            return Self::query_v2_events_fallback(pool, thread_id).await;
        }

        Ok((Vec::new(), None))
    }

    async fn query_v2_events_fallback(
        pool: &SqlitePool,
        thread_id: &str,
    ) -> Result<(Vec<ImportedTurn>, Option<String>), ImportError> {
        let cols = table_columns(pool, "orchestration_v2_events").await?;
        let Some(tid_col) = first_col(&cols, &["thread_id", "stream_id", "aggregate_id"]) else {
            return Ok((Vec::new(), None));
        };
        let payload_col = first_col(&cols, &["payload_json", "payload", "data"]);
        let type_col = first_col(&cols, &["event_type", "type", "kind"]);
        let ts_col = first_col(&cols, &["created_at", "occurred_at", "timestamp"]);
        let seq_col = first_col(&cols, &["seq", "sequence"]);

        let Some(payload_col) = payload_col else {
            return Ok((Vec::new(), None));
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
                let text = obj
                    .get("text")
                    .or_else(|| obj.get("content"))
                    .or_else(|| obj.get("prompt"))
                    .map(extract_text_from_value)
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
                let text = obj
                    .get("text")
                    .or_else(|| obj.get("content"))
                    .map(extract_text_from_value)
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

        Ok((turns, discovered_ext_id))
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

            let (turns, fallback_ext_id) =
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

            Ok(ImportedSessionBundle {
                conversation,
                worktree_path_hint: thread.worktree_path_hint,
                source_provider_hint,
                model_hint: thread.model_hint,
            })
        })
    }

    fn parse_text_export(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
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
        build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            doc.title.as_deref(),
            doc.cwd_hint,
            doc.upstream_id,
            None,
            doc.turns,
            doc.skipped_lines,
        )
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
        let conversation = self.parse_text_export(path)?;
        if let Some(expected_key) = source_session_key.map(str::trim).filter(|s| !s.is_empty())
            && conversation.source_session_key != expected_key
        {
            return Err(ImportError::ParseFailed(format!(
                "requested source_session_key '{expected_key}' did not match '{}'",
                conversation.source_session_key
            )));
        }
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: None,
            model_hint: None,
        })
    }
}

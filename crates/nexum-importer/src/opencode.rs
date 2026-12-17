//! OpenCode（現行 SQLite `opencode.db` および旧 JSON ストレージ / export JSON）
//! 読み取り専用セッションインポーター。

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
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, PER_SOURCE_DISCOVER_CAP, build_conversation,
    build_discovered_file, dedup_paths, default_home_dir, derive_title,
    extract_effort_from_options_value, extract_normalized_effort, extract_sanitized_model,
    extract_text_from_value, is_sqlite_extension, normalize_display_hint, parse_timestamp_ms,
    read_verified_file, sanitize_upstream_session_id, strip_source_key_prefix, strip_utf8_bom,
    truncate_chars, turns_to_normalized_events, value_to_preview, walk_regular_files,
    walk_sqlite_files,
};
use crate::sqlite_snapshot::{list_tables, table_columns, with_sqlite_snapshot};

/// OpenCode 用 Layer 2 ネイティブ再開ドライバー ID。
pub const OPENCODE_NATIVE_DRIVER_ID: &str = "acp:opencode";

const OPENCODE_SQLITE_FILE_NAMES: &[&str] = &["opencode.db"];

/// OpenCode 会話ログの読み取り専用アダプター（SQLite `opencode.db` + 旧 JSON 両対応）。
#[derive(Debug, Default, Clone, Copy)]
pub struct OpenCodeImporter;

#[derive(Debug, Clone)]
struct OpenCodeSessionRow {
    id: String,
    title: Option<String>,
    cwd_hint: Option<String>,
    model_hint: Option<String>,
    reasoning_effort_hint: Option<String>,
    updated_at_ms: Option<u64>,
}

/// 対象 OS 文字列を指定可能な OpenCode データディレクトリ解決（3OS 決定論的テスト対応）。
pub fn resolve_default_data_dirs_with_env<F>(os: &str, get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut dirs = Vec::new();
    if let Some(v) = get_env("OPENCODE_DATA").filter(|s| !s.trim().is_empty()) {
        dirs.push(PathBuf::from(v.trim()));
    }
    if let Some(xdg) = get_env("XDG_DATA_HOME").filter(|s| !s.trim().is_empty()) {
        dirs.push(PathBuf::from(xdg.trim()).join("opencode"));
    }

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

    match os {
        "windows" => {
            if let Some(local) = get_env("LOCALAPPDATA").filter(|s| !s.trim().is_empty()) {
                dirs.push(PathBuf::from(local.trim()).join("opencode"));
            }
            if let Some(roaming) = get_env("APPDATA").filter(|s| !s.trim().is_empty()) {
                dirs.push(PathBuf::from(roaming.trim()).join("opencode"));
            }
            if let Some(h) = &home {
                dirs.push(h.join(".local").join("share").join("opencode"));
            }
        }
        "macos" => {
            if let Some(h) = &home {
                dirs.push(h.join(".local").join("share").join("opencode"));
                dirs.push(
                    h.join("Library")
                        .join("Application Support")
                        .join("opencode"),
                );
            }
        }
        _ => {
            if let Some(h) = &home {
                dirs.push(h.join(".local").join("share").join("opencode"));
            }
        }
    }

    dedup_paths(dirs)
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

impl OpenCodeImporter {
    fn default_data_dirs() -> Vec<PathBuf> {
        let mut dirs =
            resolve_default_data_dirs_with_env(std::env::consts::OS, |k| std::env::var(k).ok());
        if dirs.is_empty()
            && let Some(home) = default_home_dir()
        {
            dirs.push(home.join(".local").join("share").join("opencode"));
        }
        dirs
    }

    fn is_legacy_json_candidate(path: &Path, is_default_root: bool) -> bool {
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
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Some(ImportedRole::User),
            "assistant" | "model" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        }
    }

    fn push_part_value(
        p_obj: &serde_json::Map<String, Value>,
        text_parts: &mut Vec<String>,
        reasoning_parts: &mut Vec<String>,
        tool_calls: &mut Vec<(Option<String>, Option<String>, Option<String>)>,
    ) {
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
                    .or_else(|| p_obj.get("toolInvocation").and_then(|ti| ti.get("args")))
                    .and_then(value_to_preview);
                let output = state
                    .and_then(|s| s.get("output"))
                    .or_else(|| p_obj.get("output"))
                    .or_else(|| p_obj.get("toolInvocation").and_then(|ti| ti.get("result")))
                    .and_then(value_to_preview);
                if name.is_some() || input.is_some() || output.is_some() {
                    tool_calls.push((name, input, output));
                }
            }
            _ => {}
        }
    }

    async fn load_project_worktrees(
        pool: &SqlitePool,
        tables: &HashSet<String>,
    ) -> HashMap<String, String> {
        if !tables.contains("project") {
            return HashMap::new();
        }
        let Ok(cols) = table_columns(pool, "project").await else {
            return HashMap::new();
        };
        let Some(id_col) = first_col(&cols, &["id", "project_id"]) else {
            return HashMap::new();
        };
        let Some(wt_col) = first_col(&cols, &["worktree", "directory", "path", "root_path"]) else {
            return HashMap::new();
        };
        let sql = format!("SELECT \"{id_col}\" AS pid, \"{wt_col}\" AS pwt FROM \"project\"");
        let Ok(rows) = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await else {
            return HashMap::new();
        };
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            if let (Some(pid), Some(pwt)) =
                (read_opt_string(&row, "pid"), read_opt_string(&row, "pwt"))
            {
                map.insert(pid, pwt);
            }
        }
        map
    }

    fn update_model_and_effort(
        obj: &serde_json::Map<String, Value>,
        model_hint: &mut Option<String>,
        reasoning_effort_hint: &mut Option<String>,
    ) {
        let model_obj = obj.get("model").and_then(Value::as_object);
        let candidate_model = extract_sanitized_model(obj, &["modelID", "model_id", "model"])
            .or_else(|| {
                model_obj.and_then(|m| extract_sanitized_model(m, &["modelID", "model_id", "id"]))
            });
        if let Some(m) = candidate_model {
            *model_hint = Some(m);
        }

        const EFFORT_KEYS: &[&str] = &[
            "variant",
            "reasoningEffort",
            "reasoning_effort",
            "effort",
            "thought_level",
            "thinkingLevel",
        ];
        let candidate_effort = extract_normalized_effort(obj, EFFORT_KEYS)
            .or_else(|| model_obj.and_then(|m| extract_normalized_effort(m, EFFORT_KEYS)))
            .or_else(|| {
                obj.get("options")
                    .and_then(extract_effort_from_options_value)
            });
        if let Some(e) = candidate_effort {
            *reasoning_effort_hint = Some(e);
        }
    }

    async fn query_sessions(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        target_session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<OpenCodeSessionRow>, ImportError> {
        if !tables.contains("session") {
            return Err(ImportError::UnsupportedFormat(
                "SQLite database does not contain OpenCode 'session' table".to_owned(),
            ));
        }
        let cols = table_columns(pool, "session").await?;
        let id_col = first_col(&cols, &["id", "session_id"]).ok_or_else(|| {
            ImportError::UnsupportedFormat("OpenCode 'session' table missing 'id' column".into())
        })?;
        let title_col = first_col(&cols, &["title", "name"]);
        let dir_col = first_col(&cols, &["directory", "cwd", "worktree"]);
        let pid_col = first_col(&cols, &["project_id"]);
        let data_col = first_col(&cols, &["data", "payload"]);
        let upd_col = first_col(&cols, &["time_updated", "updated_at", "updated_at_ms"]);
        let crt_col = first_col(&cols, &["time_created", "created_at", "created_at_ms"]);
        let del_col = first_col(&cols, &["time_archived", "deleted_at"]);

        let opt_col = |c: Option<&str>, alias: &str| match c {
            Some(name) => format!("\"{name}\" AS {alias}"),
            None => format!("NULL AS {alias}"),
        };

        let mut where_clauses = Vec::new();
        if let Some(d) = del_col {
            where_clauses.push(format!("\"{d}\" IS NULL"));
        }
        if target_session_id.is_some() {
            where_clauses.push(format!("\"{id_col}\" = ?1"));
        }
        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_clauses.join(" AND "))
        };
        let order_sql = match upd_col.or(crt_col) {
            Some(c) => format!(" ORDER BY \"{c}\" DESC, rowid DESC"),
            None => " ORDER BY rowid DESC".to_owned(),
        };

        let sql = format!(
            "SELECT \"{id_col}\" AS sid, {}, {}, {}, {}, {}, {} FROM \"session\"{where_sql}{order_sql} LIMIT {}",
            opt_col(title_col, "title"),
            opt_col(dir_col, "dir"),
            opt_col(pid_col, "pid"),
            opt_col(data_col, "sdata"),
            opt_col(upd_col, "upd"),
            opt_col(crt_col, "crt"),
            limit.max(1)
        );

        let rows = if let Some(sid) = target_session_id {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(sid)
                .fetch_all(pool)
                .await
        } else {
            sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await
        }
        .map_err(|err| {
            ImportError::ParseFailed(format!("failed to query OpenCode sessions: {err}"))
        })?;

        let projects = Self::load_project_worktrees(pool, tables).await;
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(id) = read_opt_string(&row, "sid") else {
                continue;
            };
            let title = read_opt_string(&row, "title");
            let pid = read_opt_string(&row, "pid");
            let cwd_hint = read_opt_string(&row, "dir")
                .or_else(|| pid.as_deref().and_then(|p| projects.get(p).cloned()));
            let mut model_hint: Option<String> = None;
            let mut reasoning_effort_hint: Option<String> = None;
            if let Some(raw_data) = read_opt_string(&row, "sdata")
                && let Ok(val) = serde_json::from_str::<Value>(&raw_data)
                && let Some(obj) = val.as_object()
            {
                Self::update_model_and_effort(obj, &mut model_hint, &mut reasoning_effort_hint);
            }
            let updated_at_ms =
                read_opt_timestamp_ms(&row, "upd").or_else(|| read_opt_timestamp_ms(&row, "crt"));
            sessions.push(OpenCodeSessionRow {
                id,
                title,
                cwd_hint,
                model_hint,
                reasoning_effort_hint,
                updated_at_ms,
            });
        }
        Ok(sessions)
    }

    async fn query_session_turns(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        session_id: &str,
    ) -> Result<(Vec<ImportedTurn>, Option<String>, Option<String>), ImportError> {
        if !tables.contains("message") {
            return Err(ImportError::UnsupportedFormat(
                "OpenCode SQLite database missing 'message' table".to_owned(),
            ));
        }

        // 1. part 表があれば message_id ごとにパーツを集約
        let mut parts_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
        if tables.contains("part") {
            let pcols = table_columns(pool, "part").await?;
            if let Some(mid_col) = first_col(&pcols, &["message_id"]) {
                let sid_col = first_col(&pcols, &["session_id"]);
                let data_col = first_col(&pcols, &["data", "payload", "content"]);
                let type_col = first_col(&pcols, &["type"]);
                let text_col = first_col(&pcols, &["text"]);
                let ts_col = first_col(&pcols, &["time_created", "created_at"]);
                let id_col = first_col(&pcols, &["id"]);

                let opt_col = |c: Option<&str>, alias: &str| match c {
                    Some(name) => format!("\"{name}\" AS {alias}"),
                    None => format!("NULL AS {alias}"),
                };
                let order_sql = match (ts_col, id_col) {
                    (Some(t), Some(i)) => format!("ORDER BY \"{t}\" ASC, \"{i}\" ASC, rowid ASC"),
                    (Some(t), None) => format!("ORDER BY \"{t}\" ASC, rowid ASC"),
                    (None, Some(i)) => format!("ORDER BY \"{i}\" ASC, rowid ASC"),
                    (None, None) => "ORDER BY rowid ASC".to_owned(),
                };
                let (sql, bind_sid) = if let Some(sc) = sid_col {
                    (
                        format!(
                            "SELECT \"{mid_col}\" AS mid, {}, {}, {} FROM \"part\" WHERE \"{sc}\" = ?1 {order_sql}",
                            opt_col(data_col, "pdata"),
                            opt_col(type_col, "ptype"),
                            opt_col(text_col, "ptext"),
                        ),
                        true,
                    )
                } else {
                    (
                        format!(
                            "SELECT \"{mid_col}\" AS mid, {}, {}, {} FROM \"part\" {order_sql}",
                            opt_col(data_col, "pdata"),
                            opt_col(type_col, "ptype"),
                            opt_col(text_col, "ptext"),
                        ),
                        false,
                    )
                };

                let rows = if bind_sid {
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .bind(session_id)
                        .fetch_all(pool)
                        .await
                } else {
                    sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await
                }
                .map_err(|err| {
                    ImportError::ParseFailed(format!("failed to query OpenCode parts: {err}"))
                })?;

                for row in rows {
                    let Some(mid) = read_opt_string(&row, "mid") else {
                        continue;
                    };
                    if let Some(raw_data) = read_opt_string(&row, "pdata")
                        && let Ok(val) = serde_json::from_str::<Value>(&raw_data)
                    {
                        parts_by_msg.entry(mid).or_default().push(val);
                    } else if let Some(ptext) = read_opt_string(&row, "ptext") {
                        let ptype = read_opt_string(&row, "ptype").unwrap_or_else(|| "text".into());
                        parts_by_msg
                            .entry(mid)
                            .or_default()
                            .push(serde_json::json!({
                                "type": ptype,
                                "text": ptext,
                            }));
                    }
                }
            }
        }

        // 2. message 表を読み取りターンへ変換
        let mcols = table_columns(pool, "message").await?;
        let sid_col = first_col(&mcols, &["session_id"]).ok_or_else(|| {
            ImportError::UnsupportedFormat(
                "OpenCode 'message' table missing 'session_id' column".into(),
            )
        })?;
        let id_col = first_col(&mcols, &["id", "message_id"]);
        let data_col = first_col(&mcols, &["data", "payload"]);
        let role_col = first_col(&mcols, &["role"]);
        let content_col = first_col(&mcols, &["content", "text"]);
        let ts_col = first_col(&mcols, &["time_created", "created_at", "timestamp"]);

        let opt_col = |c: Option<&str>, alias: &str| match c {
            Some(name) => format!("\"{name}\" AS {alias}"),
            None => format!("NULL AS {alias}"),
        };
        let order_sql = match (ts_col, id_col) {
            (Some(t), Some(i)) => format!("ORDER BY \"{t}\" ASC, \"{i}\" ASC, rowid ASC"),
            (Some(t), None) => format!("ORDER BY \"{t}\" ASC, rowid ASC"),
            (None, Some(i)) => format!("ORDER BY \"{i}\" ASC, rowid ASC"),
            (None, None) => "ORDER BY rowid ASC".to_owned(),
        };

        let sql = format!(
            "SELECT {}, {}, {}, {}, {} FROM \"message\" WHERE \"{sid_col}\" = ?1 {order_sql}",
            opt_col(id_col, "mid"),
            opt_col(data_col, "mdata"),
            opt_col(role_col, "mrole"),
            opt_col(content_col, "mcontent"),
            opt_col(ts_col, "mts"),
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(session_id)
            .fetch_all(pool)
            .await
            .map_err(|err| {
                ImportError::ParseFailed(format!("failed to query OpenCode messages: {err}"))
            })?;

        let mut turns = Vec::new();
        let mut latest_model: Option<String> = None;
        let mut latest_effort: Option<String> = None;
        for row in rows {
            let mid = read_opt_string(&row, "mid");
            let data_val =
                read_opt_string(&row, "mdata").and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let data_obj = data_val.as_ref().and_then(Value::as_object);
            if let Some(o) = data_obj {
                Self::update_model_and_effort(o, &mut latest_model, &mut latest_effort);
            }

            let role_raw = read_opt_string(&row, "mrole").or_else(|| {
                data_obj
                    .and_then(|o| o.get("role"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            let Some(role) = role_raw.as_deref().and_then(Self::parse_role) else {
                continue;
            };

            let timestamp_ms = read_opt_timestamp_ms(&row, "mts").or_else(|| {
                data_obj.and_then(|o| {
                    o.get("time")
                        .and_then(|t| t.get("created"))
                        .or_else(|| o.get("created_at"))
                        .and_then(parse_timestamp_ms)
                })
            });

            let mut text_parts = Vec::new();
            let mut reasoning_parts = Vec::new();
            let mut tool_calls: Vec<(Option<String>, Option<String>, Option<String>)> = Vec::new();

            if let Some(parts) = mid.as_deref().and_then(|id| parts_by_msg.get(id)) {
                for part in parts {
                    if let Some(p_obj) = part.as_object() {
                        Self::push_part_value(
                            p_obj,
                            &mut text_parts,
                            &mut reasoning_parts,
                            &mut tool_calls,
                        );
                    }
                }
            }
            if text_parts.is_empty()
                && let Some(raw_content) = read_opt_string(&row, "mcontent")
            {
                text_parts.push(raw_content);
            }
            if text_parts.is_empty()
                && let Some(obj) = data_obj
                && let Some(cval) = obj.get("content").or_else(|| obj.get("text"))
            {
                let extracted = extract_text_from_value(cval);
                if !extracted.trim().is_empty() {
                    text_parts.push(extracted);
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

        Ok((turns, latest_model, latest_effort))
    }

    fn discover_sqlite_db(
        db_path: &Path,
        limit: usize,
    ) -> Result<Vec<DiscoveredSessionCandidate>, ImportError> {
        with_sqlite_snapshot(db_path, move |pool, meta| async move {
            let tables = list_tables(&pool).await?;
            if !tables.contains("session") {
                return Err(ImportError::UnsupportedFormat(
                    "SQLite database does not contain OpenCode 'session' table".to_owned(),
                ));
            }
            let sessions = Self::query_sessions(&pool, &tables, None, limit).await?;
            let display_hint = normalize_display_hint(&meta.canonical_source_path);
            let mut out = Vec::with_capacity(sessions.len());
            for sess in sessions {
                let valid_ext = sanitize_upstream_session_id(Some(sess.id.clone())).is_some();
                out.push(DiscoveredSessionCandidate {
                    file: DiscoveredSourceFile {
                        source_kind: ImportSourceKind::Opencode,
                        path: meta.canonical_source_path.clone(),
                        source_display_hint: display_hint.clone(),
                        source_session_key: format!("opencode:{}", sess.id),
                        title: sess
                            .title
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| truncate_chars(s, 120)),
                        cwd_hint: sess.cwd_hint,
                        file_size_bytes: meta.total_bytes,
                        modified_at_ms: sess.updated_at_ms.or(meta.modified_at_ms),
                    },
                    worktree_path_hint: None,
                    source_provider_hint: Some(OPENCODE_NATIVE_DRIVER_ID.to_owned()),
                    native_resume_driver_id: if valid_ext {
                        Some(OPENCODE_NATIVE_DRIVER_ID.to_owned())
                    } else {
                        None
                    },
                    native_resume_available: valid_ext,
                    estimated_turn_count: None,
                });
            }
            Ok(out)
        })
    }

    fn parse_sqlite_session(
        db_path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let target_sid = source_session_key
            .map(|k| strip_source_key_prefix(k, ImportSourceKind::Opencode))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        with_sqlite_snapshot(db_path, move |pool, meta| async move {
            let tables = list_tables(&pool).await?;
            let sessions = Self::query_sessions(&pool, &tables, target_sid.as_deref(), 1).await?;
            let Some(sess) = sessions.into_iter().next() else {
                return Err(ImportError::ParseFailed(match target_sid {
                    Some(id) => format!("OpenCode session '{id}' not found in database"),
                    None => "no OpenCode sessions found in database".to_owned(),
                }));
            };

            let (turns, msg_model, msg_effort) =
                Self::query_session_turns(&pool, &tables, &sess.id).await?;
            if turns.is_empty() {
                return Err(ImportError::ParseFailed(format!(
                    "no valid conversation turns found in OpenCode session '{}'",
                    sess.id
                )));
            }

            let upstream_session_id = sanitize_upstream_session_id(Some(sess.id.clone()));
            let native_resume_supported = upstream_session_id.is_some();
            let native_resume_driver_id = if native_resume_supported {
                Some(OPENCODE_NATIVE_DRIVER_ID.to_owned())
            } else {
                None
            };
            let source_display_hint = normalize_display_hint(&meta.canonical_source_path);
            let title = derive_title(sess.title.as_deref(), &turns, &source_display_hint);
            let normalized_events =
                turns_to_normalized_events(&turns, upstream_session_id.as_deref());

            Ok(ImportedSessionBundle {
                conversation: ImportedConversation {
                    source_kind: ImportSourceKind::Opencode,
                    source_session_key: format!("opencode:{}", sess.id),
                    source_file_sha256: meta.db_family_sha256,
                    source_display_hint,
                    title,
                    cwd_hint: sess.cwd_hint,
                    upstream_session_id,
                    native_resume_supported,
                    native_resume_driver_id,
                    turns,
                    normalized_events,
                    skipped_lines: 0,
                },
                worktree_path_hint: None,
                source_provider_hint: Some(OPENCODE_NATIVE_DRIVER_ID.to_owned()),
                model_hint: msg_model.or(sess.model_hint),
                reasoning_effort_hint: msg_effort.or(sess.reasoning_effort_hint),
            })
        })
    }

    fn parse_legacy_json_bundle(&self, path: &Path) -> Result<ImportedSessionBundle, ImportError> {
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

        let mut model_hint: Option<String> = None;
        let mut reasoning_effort_hint: Option<String> = None;
        Self::update_model_and_effort(obj, &mut model_hint, &mut reasoning_effort_hint);
        Self::update_model_and_effort(info, &mut model_hint, &mut reasoning_effort_hint);

        let mut turns = Vec::new();
        for msg in messages {
            let Some(msg_obj) = msg.as_object() else {
                continue;
            };
            let msg_info = msg_obj
                .get("info")
                .and_then(Value::as_object)
                .unwrap_or(msg_obj);
            Self::update_model_and_effort(msg_obj, &mut model_hint, &mut reasoning_effort_hint);
            Self::update_model_and_effort(msg_info, &mut model_hint, &mut reasoning_effort_hint);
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
                    if let Some(p_obj) = part.as_object() {
                        Self::push_part_value(
                            p_obj,
                            &mut text_parts,
                            &mut reasoning_parts,
                            &mut tool_calls,
                        );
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

        let conversation = build_conversation(
            self.source_kind(),
            &canonical,
            digest,
            title.as_deref(),
            cwd_hint,
            upstream_id,
            self.default_native_driver_id(),
            turns,
            0,
        )?;
        Ok(ImportedSessionBundle {
            conversation,
            worktree_path_hint: None,
            source_provider_hint: Some(OPENCODE_NATIVE_DRIVER_ID.to_owned()),
            model_hint,
            reasoning_effort_hint,
        })
    }

    fn parse_legacy_json(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        Ok(self.parse_legacy_json_bundle(path)?.conversation)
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
            Self::default_data_dirs()
        } else {
            ctx.explicit_roots.clone()
        };

        let mut seen_keys = HashSet::new();
        let mut results = Vec::new();

        // 1. SQLite `opencode.db` を優先探索
        let mut db_paths = Vec::new();
        for root in &roots {
            if is_default_root {
                let candidate = root.join("opencode.db");
                if candidate.is_file() {
                    db_paths.push(candidate);
                }
            } else {
                db_paths.extend(walk_sqlite_files(
                    root,
                    DEFAULT_MAX_DISCOVER_DEPTH,
                    OPENCODE_SQLITE_FILE_NAMES,
                ));
            }
        }
        for db_path in dedup_paths(db_paths) {
            if results.len() >= limit {
                break;
            }
            if let Ok(cands) = Self::discover_sqlite_db(&db_path, limit) {
                for cand in cands {
                    if results.len() >= limit {
                        break;
                    }
                    if seen_keys.insert(cand.file.source_session_key.clone()) {
                        results.push(cand);
                    }
                }
            }
        }

        // 2. 旧 JSON ストレージ / export JSON フォールバック
        for root in &roots {
            if results.len() >= limit {
                break;
            }
            for path in walk_regular_files(root, DEFAULT_MAX_DISCOVER_DEPTH) {
                if results.len() >= limit {
                    break;
                }
                if !Self::is_legacy_json_candidate(&path, is_default_root) {
                    continue;
                }
                if let Ok(conv) = self.parse_legacy_json(&path) {
                    let file = build_discovered_file(self.source_kind(), path, &conv);
                    if seen_keys.insert(file.source_session_key.clone()) {
                        results.push(DiscoveredSessionCandidate {
                            file,
                            worktree_path_hint: None,
                            source_provider_hint: Some(OPENCODE_NATIVE_DRIVER_ID.to_owned()),
                            native_resume_driver_id: conv.native_resume_driver_id,
                            native_resume_available: conv.native_resume_supported,
                            estimated_turn_count: Some(conv.turns.len() as u32),
                        });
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
        self.parse_legacy_json(path)
    }

    fn parse_session(
        &self,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        if is_sqlite_extension(path) {
            return Self::parse_sqlite_session(path, source_session_key);
        }
        let bundle = self.parse_legacy_json_bundle(path)?;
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

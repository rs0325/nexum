//! Cursor（`state.vscdb` + `workspace.json`）読み取り専用セッションインポーター。
//!
//! `sqlite_snapshot::with_sqlite_snapshot` 経由で `cursorDiskKV` / `ItemTable` を
//! 動的イントロスペクション読み取りし、`workspace.json` からプロジェクト `cwd_hint` を復元する。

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
    DEFAULT_MAX_DISCOVER_DEPTH, MAX_DISCOVER_FILES, MAX_TITLE_CHARS, PER_SOURCE_DISCOVER_CAP,
    dedup_paths, derive_title, extract_non_empty_str, extract_text_from_value, is_sqlite_extension,
    normalize_display_hint, parse_timestamp_ms, strip_source_key_prefix, truncate_chars,
    turns_to_normalized_events, value_to_preview, walk_sqlite_files,
};
use crate::sqlite_snapshot::{list_tables, table_columns, with_sqlite_snapshot};
use crate::vscode_workspace::{
    decode_file_uri, default_editor_user_dirs, resolve_editor_user_dirs_with_env,
    resolve_workspace_folder_hint,
};

const CURSOR_VSCDB_FILE_NAMES: &[&str] = &["state.vscdb"];
const AICHAT_KEY_PREFIX: &str = "aichat-";

/// Cursor 会話履歴（`state.vscdb`）用インポーター。
#[derive(Debug, Default, Clone, Copy)]
pub struct CursorImporter;

#[derive(Debug, Clone)]
struct CursorCandidateMeta {
    id: String,
    title: Option<String>,
    cwd_hint: Option<String>,
    updated_at_ms: Option<u64>,
}

/// 対象 OS と環境変数参照を注入可能な Cursor `state.vscdb` 探索パス解決（3OS テスト対応）。
pub fn resolve_default_vscdb_roots_with_env<F>(os: &str, get_env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let user_dirs = resolve_editor_user_dirs_with_env(os, &["Cursor"], get_env);
    let mut roots = Vec::new();
    for user_dir in user_dirs {
        roots.push(user_dir.join("workspaceStorage"));
        roots.push(user_dir.join("globalStorage").join("state.vscdb"));
    }
    dedup_paths(roots)
}

fn escape_sqlite_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn read_text_or_blob(row: &sqlx::sqlite::SqliteRow, col: &str) -> Option<String> {
    if let Ok(Some(s)) = row.try_get::<Option<String>, _>(col) {
        return Some(s);
    }
    if let Ok(Some(bytes)) = row.try_get::<Option<Vec<u8>>, _>(col) {
        return String::from_utf8(bytes).ok();
    }
    None
}

fn extract_workspace_from_composer_obj(obj: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(direct) = extract_non_empty_str(obj, &["cwd", "workspacePath", "workspace_root"]) {
        return decode_file_uri(&direct)
            .map(|p| p.to_string_lossy().into_owned())
            .or(Some(direct));
    }
    for key in ["workspaceUris", "folderUris"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array)
            && let Some(first) = arr.iter().filter_map(Value::as_str).next()
            && let Some(path) = decode_file_uri(first)
        {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    None
}

fn parse_bubble_role(obj: &serde_json::Map<String, Value>) -> Option<ImportedRole> {
    if let Some(t) = obj.get("type").and_then(Value::as_i64) {
        return match t {
            1 => Some(ImportedRole::User),
            2 => Some(ImportedRole::Assistant),
            _ => None,
        };
    }
    if let Some(s) = obj
        .get("type")
        .or_else(|| obj.get("role"))
        .and_then(Value::as_str)
    {
        return match s.trim().to_ascii_lowercase().as_str() {
            "user" | "human" => Some(ImportedRole::User),
            "ai" | "assistant" | "model" | "bot" => Some(ImportedRole::Assistant),
            "system" => Some(ImportedRole::System),
            "tool" => Some(ImportedRole::Tool),
            _ => None,
        };
    }
    None
}

fn parse_bubble_turn(obj: &serde_json::Map<String, Value>, idx: usize) -> Option<ImportedTurn> {
    let role = parse_bubble_role(obj)?;
    let text = obj
        .get("text")
        .or_else(|| obj.get("rawText"))
        .or_else(|| obj.get("content"))
        .map(extract_text_from_value)
        .unwrap_or_default();

    let reasoning = obj.get("thinking").and_then(|v| match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Object(o) => extract_non_empty_str(o, &["text", "thinking"]),
        _ => None,
    });

    let mut tool_name = None;
    let mut tool_input_preview = None;
    let mut tool_output_preview = None;
    if let Some(tfd) = obj.get("toolFormerData").and_then(Value::as_object) {
        tool_name = extract_non_empty_str(tfd, &["name", "toolName"]);
        tool_input_preview = tfd
            .get("rawArgs")
            .or_else(|| tfd.get("params"))
            .or_else(|| tfd.get("input"))
            .and_then(value_to_preview);
        tool_output_preview = tfd
            .get("result")
            .or_else(|| tfd.get("output"))
            .and_then(value_to_preview);
    }

    let timestamp_ms = obj
        .get("createdAt")
        .or_else(|| obj.get("timestamp"))
        .and_then(parse_timestamp_ms);

    if text.trim().is_empty()
        && reasoning.is_none()
        && tool_name.is_none()
        && tool_output_preview.is_none()
    {
        return None;
    }

    Some(ImportedTurn {
        turn_id: format!("cursor-turn-{}", idx + 1),
        role,
        text,
        reasoning,
        tool_name,
        tool_input_preview,
        tool_output_preview,
        timestamp_ms,
    })
}

impl CursorImporter {
    fn default_vscdb_roots() -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for user_dir in default_editor_user_dirs(&["Cursor"]) {
            roots.push(user_dir.join("workspaceStorage"));
            roots.push(user_dir.join("globalStorage").join("state.vscdb"));
        }
        dedup_paths(roots)
    }

    async fn has_kv_table(pool: &SqlitePool, tables: &HashSet<String>, table: &str) -> bool {
        if !tables.contains(table) {
            return false;
        }
        let Ok(cols) = table_columns(pool, table).await else {
            return false;
        };
        cols.contains("key") && cols.contains("value")
    }

    async fn query_kv_single(pool: &SqlitePool, table: &str, key: &str) -> Option<String> {
        let sql = format!("SELECT \"value\" AS val FROM \"{table}\" WHERE \"key\" = ?1 LIMIT 1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(key)
            .fetch_optional(pool)
            .await
            .ok()??;
        read_text_or_blob(&row, "val")
    }

    async fn list_candidates_from_pool(
        pool: &SqlitePool,
        tables: &HashSet<String>,
        workspace_cwd: Option<&str>,
    ) -> Result<Vec<CursorCandidateMeta>, ImportError> {
        let has_disk_kv = Self::has_kv_table(pool, tables, "cursorDiskKV").await;
        let has_item_table = Self::has_kv_table(pool, tables, "ItemTable").await;
        if !has_disk_kv && !has_item_table {
            return Err(ImportError::UnsupportedFormat(
                "SQLite database does not contain Cursor ItemTable/cursorDiskKV".to_owned(),
            ));
        }

        let mut seen = HashSet::new();
        let mut out = Vec::new();

        // 1. cursorDiskKV の composerData:*
        if has_disk_kv {
            let rows = sqlx::query(
                "SELECT \"key\" AS k, \"value\" AS val FROM \"cursorDiskKV\" WHERE \"key\" LIKE 'composerData:%'",
            )
            .fetch_all(pool)
            .await
            .map_err(|err| ImportError::ParseFailed(format!("failed to query cursorDiskKV: {err}")))?;

            for row in rows {
                let Some(key) = read_text_or_blob(&row, "k") else {
                    continue;
                };
                let Some(raw_val) = read_text_or_blob(&row, "val") else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&raw_val) else {
                    continue;
                };
                let Some(obj) = val.as_object() else {
                    continue;
                };

                let composer_id =
                    extract_non_empty_str(obj, &["composerId", "id"]).unwrap_or_else(|| {
                        key.strip_prefix("composerData:").unwrap_or(&key).to_owned()
                    });
                if composer_id.is_empty() || !seen.insert(composer_id.clone()) {
                    continue;
                }
                let has_conv = obj
                    .get("conversation")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                    || obj
                        .get("fullConversationHeadersOnly")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                if !has_conv {
                    continue;
                }

                let title = extract_non_empty_str(obj, &["name", "title"]);
                let cwd_hint = workspace_cwd
                    .map(str::to_owned)
                    .or_else(|| extract_workspace_from_composer_obj(obj));
                let updated_at_ms = obj
                    .get("lastUpdatedAt")
                    .or_else(|| obj.get("updatedAt"))
                    .or_else(|| obj.get("createdAt"))
                    .and_then(parse_timestamp_ms);

                out.push(CursorCandidateMeta {
                    id: composer_id,
                    title,
                    cwd_hint,
                    updated_at_ms,
                });
            }
        }

        // 2. ItemTable の composer.composerData (allComposers)
        if has_item_table
            && let Some(raw) =
                Self::query_kv_single(pool, "ItemTable", "composer.composerData").await
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(composers) = val.get("allComposers").and_then(Value::as_array)
        {
            for item in composers {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(composer_id) = extract_non_empty_str(obj, &["composerId", "id"]) else {
                    continue;
                };
                if !seen.insert(composer_id.clone()) {
                    continue;
                }
                let title = extract_non_empty_str(obj, &["name", "title"]);
                let cwd_hint = workspace_cwd
                    .map(str::to_owned)
                    .or_else(|| extract_workspace_from_composer_obj(obj));
                let updated_at_ms = obj
                    .get("lastUpdatedAt")
                    .or_else(|| obj.get("updatedAt"))
                    .or_else(|| obj.get("createdAt"))
                    .and_then(parse_timestamp_ms);
                out.push(CursorCandidateMeta {
                    id: composer_id,
                    title,
                    cwd_hint,
                    updated_at_ms,
                });
            }
        }

        // 3. ItemTable の workbench.panel.aichat.view.aichat.chatdata
        if has_item_table
            && let Some(raw) = Self::query_kv_single(
                pool,
                "ItemTable",
                "workbench.panel.aichat.view.aichat.chatdata",
            )
            .await
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(tabs) = val.get("tabs").and_then(Value::as_array)
        {
            for tab in tabs {
                let Some(obj) = tab.as_object() else {
                    continue;
                };
                let Some(bubbles) = obj.get("bubbles").and_then(Value::as_array) else {
                    continue;
                };
                if bubbles.is_empty() {
                    continue;
                }
                let Some(tab_id) = extract_non_empty_str(obj, &["tabId", "id"]) else {
                    continue;
                };
                let full_id = format!("{AICHAT_KEY_PREFIX}{tab_id}");
                if !seen.insert(full_id.clone()) {
                    continue;
                }
                let title = extract_non_empty_str(obj, &["chatTitle", "title", "name"]);
                let updated_at_ms = obj
                    .get("lastSendTime")
                    .or_else(|| obj.get("timestamp"))
                    .and_then(parse_timestamp_ms);
                out.push(CursorCandidateMeta {
                    id: full_id,
                    title,
                    cwd_hint: workspace_cwd.map(str::to_owned),
                    updated_at_ms,
                });
            }
        }

        out.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });

        Ok(out)
    }

    async fn load_composer_turns(
        pool: &SqlitePool,
        has_disk_kv: bool,
        composer_id: &str,
        composer_obj: &serde_json::Map<String, Value>,
    ) -> Vec<ImportedTurn> {
        let mut turns = Vec::new();

        // A. インライン conversation 配列
        if let Some(conv) = composer_obj.get("conversation").and_then(Value::as_array)
            && !conv.is_empty()
        {
            for item in conv {
                if let Some(b_obj) = item.as_object()
                    && let Some(turn) = parse_bubble_turn(b_obj, turns.len())
                {
                    turns.push(turn);
                }
            }
            if !turns.is_empty() {
                return turns;
            }
        }

        // B. fullConversationHeadersOnly + cursorDiskKV の bubbleId:<composerId>:*
        if has_disk_kv
            && let Some(headers) = composer_obj
                .get("fullConversationHeadersOnly")
                .and_then(Value::as_array)
            && !headers.is_empty()
        {
            let prefix = format!("bubbleId:{composer_id}:");
            let like_pattern = format!("{}%", escape_sqlite_like(&prefix));
            if let Ok(rows) = sqlx::query(
                "SELECT \"key\" AS k, \"value\" AS val FROM \"cursorDiskKV\" WHERE \"key\" LIKE ?1 ESCAPE '\\'",
            )
            .bind(&like_pattern)
            .fetch_all(pool)
            .await
            {
                let mut bubble_map: HashMap<String, Value> = HashMap::with_capacity(rows.len());
                for row in rows {
                    if let (Some(k), Some(v)) =
                        (read_text_or_blob(&row, "k"), read_text_or_blob(&row, "val"))
                        && let Ok(parsed) = serde_json::from_str::<Value>(&v)
                    {
                        let bid = k.strip_prefix(&prefix).unwrap_or(&k).to_owned();
                        bubble_map.insert(bid, parsed);
                    }
                }
                for header in headers {
                    let Some(h_obj) = header.as_object() else {
                        continue;
                    };
                    let Some(bid) = extract_non_empty_str(h_obj, &["bubbleId", "id"]) else {
                        continue;
                    };
                    if let Some(b_obj) = bubble_map.get(&bid).and_then(Value::as_object)
                        && let Some(turn) = parse_bubble_turn(b_obj, turns.len())
                    {
                        turns.push(turn);
                    }
                }
            }
        }

        turns
    }

    fn discover_vscdb(
        db_path: &Path,
        limit: usize,
    ) -> Result<Vec<DiscoveredSessionCandidate>, ImportError> {
        let workspace_cwd = db_path.parent().and_then(resolve_workspace_folder_hint);
        with_sqlite_snapshot(db_path, move |pool, meta| async move {
            let tables = list_tables(&pool).await?;
            let items =
                Self::list_candidates_from_pool(&pool, &tables, workspace_cwd.as_deref()).await?;
            let display_hint = normalize_display_hint(&meta.canonical_source_path);

            let mut out = Vec::with_capacity(items.len().min(limit));
            for item in items.into_iter().take(limit) {
                out.push(DiscoveredSessionCandidate {
                    file: DiscoveredSourceFile {
                        source_kind: ImportSourceKind::Cursor,
                        path: meta.canonical_source_path.clone(),
                        source_display_hint: display_hint.clone(),
                        source_session_key: format!("cursor:{}", item.id),
                        title: item
                            .title
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| truncate_chars(s, MAX_TITLE_CHARS)),
                        cwd_hint: item.cwd_hint,
                        file_size_bytes: meta.total_bytes,
                        modified_at_ms: item.updated_at_ms.or(meta.modified_at_ms),
                    },
                    worktree_path_hint: None,
                    source_provider_hint: None,
                    native_resume_driver_id: None,
                    native_resume_available: false,
                    estimated_turn_count: None,
                });
            }
            Ok(out)
        })
    }

    fn parse_vscdb_session(
        db_path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        let workspace_cwd = db_path.parent().and_then(resolve_workspace_folder_hint);
        let requested_id = source_session_key
            .map(|k| strip_source_key_prefix(k, ImportSourceKind::Cursor))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        with_sqlite_snapshot(db_path, move |pool, meta| async move {
            let tables = list_tables(&pool).await?;
            let has_disk_kv = Self::has_kv_table(&pool, &tables, "cursorDiskKV").await;
            let has_item_table = Self::has_kv_table(&pool, &tables, "ItemTable").await;
            if !has_disk_kv && !has_item_table {
                return Err(ImportError::UnsupportedFormat(
                    "SQLite database does not contain Cursor tables".to_owned(),
                ));
            }

            let target_id = match requested_id {
                Some(id) => id,
                None => {
                    let cands =
                        Self::list_candidates_from_pool(&pool, &tables, workspace_cwd.as_deref())
                            .await?;
                    cands.into_iter().next().map(|c| c.id).ok_or_else(|| {
                        ImportError::ParseFailed("no Cursor sessions found in state.vscdb".into())
                    })?
                }
            };

            let mut title: Option<String> = None;
            let mut cwd_hint = workspace_cwd;
            let mut turns = Vec::new();

            if let Some(tab_id) = target_id.strip_prefix(AICHAT_KEY_PREFIX) {
                if has_item_table
                    && let Some(raw) = Self::query_kv_single(
                        &pool,
                        "ItemTable",
                        "workbench.panel.aichat.view.aichat.chatdata",
                    )
                    .await
                    && let Ok(val) = serde_json::from_str::<Value>(&raw)
                    && let Some(tabs) = val.get("tabs").and_then(Value::as_array)
                {
                    for tab in tabs {
                        let Some(obj) = tab.as_object() else {
                            continue;
                        };
                        let id_match = extract_non_empty_str(obj, &["tabId", "id"])
                            .is_some_and(|id| id == tab_id);
                        if !id_match {
                            continue;
                        }
                        title = extract_non_empty_str(obj, &["chatTitle", "title", "name"]);
                        if let Some(bubbles) = obj.get("bubbles").and_then(Value::as_array) {
                            for b in bubbles {
                                if let Some(b_obj) = b.as_object()
                                    && let Some(turn) = parse_bubble_turn(b_obj, turns.len())
                                {
                                    turns.push(turn);
                                }
                            }
                        }
                        break;
                    }
                }
            } else {
                // composerData:<id> を cursorDiskKV から優先取得
                let mut composer_val: Option<Value> = None;
                if has_disk_kv {
                    let key = format!("composerData:{target_id}");
                    if let Some(raw) = Self::query_kv_single(&pool, "cursorDiskKV", &key).await {
                        composer_val = serde_json::from_str::<Value>(&raw).ok();
                    }
                }
                if composer_val.is_none()
                    && has_item_table
                    && let Some(raw) =
                        Self::query_kv_single(&pool, "ItemTable", "composer.composerData").await
                    && let Ok(val) = serde_json::from_str::<Value>(&raw)
                    && let Some(composers) = val.get("allComposers").and_then(Value::as_array)
                {
                    composer_val = composers
                        .iter()
                        .find(|c| {
                            c.as_object()
                                .and_then(|o| extract_non_empty_str(o, &["composerId", "id"]))
                                .is_some_and(|id| id == target_id)
                        })
                        .cloned();
                }

                if let Some(obj) = composer_val.as_ref().and_then(Value::as_object) {
                    title = extract_non_empty_str(obj, &["name", "title"]);
                    if cwd_hint.is_none() {
                        cwd_hint = extract_workspace_from_composer_obj(obj);
                    }
                    turns = Self::load_composer_turns(&pool, has_disk_kv, &target_id, obj).await;
                }
            }

            if turns.is_empty() {
                return Err(ImportError::ParseFailed(format!(
                    "no valid conversation turns found for Cursor session '{target_id}'"
                )));
            }

            let source_display_hint = normalize_display_hint(&meta.canonical_source_path);
            let resolved_title = derive_title(title.as_deref(), &turns, &source_display_hint);
            let normalized_events = turns_to_normalized_events(&turns, None);

            Ok(ImportedSessionBundle {
                conversation: ImportedConversation {
                    source_kind: ImportSourceKind::Cursor,
                    source_session_key: format!("cursor:{target_id}"),
                    source_file_sha256: meta.db_family_sha256,
                    source_display_hint,
                    title: resolved_title,
                    cwd_hint,
                    upstream_session_id: None,
                    native_resume_supported: false,
                    native_resume_driver_id: None,
                    turns,
                    normalized_events,
                    skipped_lines: 0,
                },
                worktree_path_hint: None,
                source_provider_hint: None,
                model_hint: None,
                reasoning_effort_hint: None,
            })
        })
    }
}

impl SessionImporter for CursorImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::Cursor
    }

    fn display_name(&self) -> &'static str {
        "Cursor"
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
        let roots = if ctx.explicit_roots.is_empty() {
            Self::default_vscdb_roots()
        } else {
            ctx.explicit_roots.clone()
        };

        let mut db_paths = Vec::new();
        for root in roots {
            db_paths.extend(walk_sqlite_files(
                &root,
                DEFAULT_MAX_DISCOVER_DEPTH,
                CURSOR_VSCDB_FILE_NAMES,
            ));
        }

        let mut seen_keys = HashSet::new();
        let mut results = Vec::new();
        for db_path in dedup_paths(db_paths) {
            if results.len() >= limit {
                break;
            }
            if let Ok(cands) = Self::discover_vscdb(&db_path, limit) {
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
        results
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        if !is_sqlite_extension(path) {
            return Err(ImportError::UnsupportedFormat(
                "Cursor importer expects a .vscdb SQLite file".to_owned(),
            ));
        }
        Ok(Self::parse_vscdb_session(path, None)?.conversation)
    }

    fn parse_session(
        &self,
        path: &Path,
        source_session_key: Option<&str>,
    ) -> Result<ImportedSessionBundle, ImportError> {
        if !is_sqlite_extension(path) {
            return Err(ImportError::UnsupportedFormat(
                "Cursor importer expects a .vscdb SQLite file".to_owned(),
            ));
        }
        Self::parse_vscdb_session(path, source_session_key)
    }
}

#![forbid(unsafe_code)]
//! Nexum 永続化層（SQLite WAL + FTS5 + `seq_id` イベントログ）。

mod error;

use std::fs;
use std::path::Path;
use std::time::Duration;

use nexum_contracts::{
    ExecutionTarget, NormalizedAgentEvent, PersistedSessionEvent, SessionSearchHit, SessionStatus,
    SessionSummary, WorkspaceRecord, WsServerEnvelope,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};

pub use error::StorageError;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_CONNECTIONS: u32 = 8;
const MAX_SESSION_EVENTS_LIMIT: u32 = 1000;
const MAX_REPLAY_LIMIT: u32 = 1000;
const MAX_SEARCH_LIMIT: u32 = 100;
const MAX_SEARCH_QUERY_CHARS: usize = 1024;
const SNIPPET_CONTEXT_CHARS: usize = 48;
const RECOVERY_REASON: &str = "前回プロセス終了時に実行中だったため自動リカバリしました";

/// SQLite ベースの Nexum 永続化ストア。
#[derive(Clone, Debug)]
pub struct SqliteStorage {
    pool: SqlitePool,
}

impl SqliteStorage {
    /// 実ファイル SQLite DB を開き、WAL・外部キー・マイグレーションを適用する。
    ///
    /// 親ディレクトリが存在しない場合は安全に作成する（Unix 環境では権限 `0o700` を付与）。
    pub async fn open(db_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = db_path.as_ref();
        ensure_parent_dir(path)?;

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);

        let pool = SqlitePoolOptions::new()
            .max_connections(DEFAULT_MAX_CONNECTIONS)
            .connect_with(options)
            .await?;

        let storage = Self { pool };
        storage.run_migrations().await?;
        Ok(storage)
    }

    /// テスト・一時用途向けのインメモリ SQLite DB を開く。
    ///
    /// 複数接続間でインメモリ DB が消失しないよう最大接続数を 1 に固定する。
    pub async fn open_in_memory() -> Result<Self, StorageError> {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .in_memory(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;

        let storage = Self { pool };
        storage.run_migrations().await?;
        Ok(storage)
    }

    /// 接続プールをグレースフルクローズする。
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// 現在の `PRAGMA journal_mode` 値を返す。
    pub async fn journal_mode(&self) -> Result<String, StorageError> {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&self.pool)
            .await?;
        Ok(mode)
    }

    /// 現在の `PRAGMA foreign_keys` 設定が有効かどうかを返す。
    pub async fn foreign_keys_enabled(&self) -> Result<bool, StorageError> {
        let enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&self.pool)
            .await?;
        Ok(enabled == 1)
    }

    async fn run_migrations(&self) -> Result<(), StorageError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // シーケンス最高水位・WS 再送ログ
    // -------------------------------------------------------------------------

    /// 現在の `ws_replay_log` における最大 `seq_id` を返す（空なら `0`）。
    pub async fn current_max_seq_id(&self) -> Result<u64, StorageError> {
        let max_seq: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq_id), 0) FROM ws_replay_log")
            .fetch_one(&self.pool)
            .await?;
        i64_to_u64(max_seq, "ws_replay_log.seq_id")
    }

    /// WebSocket 再送封筒を `ws_replay_log` に追記する。
    pub async fn append_ws_replay_envelope(
        &self,
        session_id: Option<&str>,
        envelope: &WsServerEnvelope,
    ) -> Result<(), StorageError> {
        let seq_id = u64_to_i64(envelope.seq_id, "envelope.seq_id")?;
        let created_at_ms = u64_to_i64(envelope.timestamp_ms, "envelope.timestamp_ms")?;
        let envelope_json = serde_json::to_string(envelope)?;

        sqlx::query(
            "INSERT INTO ws_replay_log (seq_id, session_id, envelope_json, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(seq_id)
        .bind(session_id)
        .bind(envelope_json)
        .bind(created_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// 単一トランザクションで `session_events` と `ws_replay_log` を原子的に永続化する。
    pub async fn append_session_event_with_replay(
        &self,
        event: &PersistedSessionEvent,
        envelope: &WsServerEnvelope,
    ) -> Result<(), StorageError> {
        if event.seq_id == 0 || envelope.seq_id == 0 || event.seq_id != envelope.seq_id {
            return Err(StorageError::InvalidData(format!(
                "event.seq_id ({}) and envelope.seq_id ({}) must be positive and equal",
                event.seq_id, envelope.seq_id
            )));
        }

        let event_seq_id = u64_to_i64(event.seq_id, "event.seq_id")?;
        let event_created_at_ms = u64_to_i64(event.created_at_ms, "event.created_at_ms")?;
        let event_kind = event.event.kind_name();
        let event_turn_id = event.turn_id.as_deref().or_else(|| event.event.turn_id());
        let event_json = serde_json::to_string(&event.event)?;

        let envelope_seq_id = u64_to_i64(envelope.seq_id, "envelope.seq_id")?;
        let envelope_created_at_ms = u64_to_i64(envelope.timestamp_ms, "envelope.timestamp_ms")?;
        let envelope_json = serde_json::to_string(envelope)?;

        let mut tx = self.pool.begin().await?;

        sqlx::query(
            "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(event_seq_id)
        .bind(&event.session_id)
        .bind(event_turn_id)
        .bind(event_kind)
        .bind(event_json)
        .bind(event_created_at_ms)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO ws_replay_log (seq_id, session_id, envelope_json, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(envelope_seq_id)
        .bind(Some(event.session_id.as_str()))
        .bind(envelope_json)
        .bind(envelope_created_at_ms)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    /// 指定範囲 `(after_seq_id, up_to_seq_id]` の再送封筒を昇順で取得する。
    pub async fn list_ws_replay_envelopes_range(
        &self,
        after_seq_id: u64,
        up_to_seq_id: u64,
    ) -> Result<Vec<WsServerEnvelope>, StorageError> {
        if up_to_seq_id <= after_seq_id {
            return Ok(Vec::new());
        }

        let after = u64_to_i64(after_seq_id, "after_seq_id")?;
        let up_to = u64_to_i64(up_to_seq_id, "up_to_seq_id")?;

        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT envelope_json FROM ws_replay_log \
             WHERE seq_id > ?1 AND seq_id <= ?2 \
             ORDER BY seq_id ASC",
        )
        .bind(after)
        .bind(up_to)
        .fetch_all(&self.pool)
        .await?;

        deserialize_envelopes(rows)
    }

    /// `after_seq_id` より後の再送封筒を最大 `limit` 件、昇順で取得する。
    pub async fn list_ws_replay_envelopes_after(
        &self,
        after_seq_id: u64,
        limit: u32,
    ) -> Result<Vec<WsServerEnvelope>, StorageError> {
        let after = u64_to_i64(after_seq_id, "after_seq_id")?;
        let clamped_limit = i64::from(limit.clamp(1, MAX_REPLAY_LIMIT));

        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT envelope_json FROM ws_replay_log \
             WHERE seq_id > ?1 \
             ORDER BY seq_id ASC \
             LIMIT ?2",
        )
        .bind(after)
        .bind(clamped_limit)
        .fetch_all(&self.pool)
        .await?;

        deserialize_envelopes(rows)
    }

    /// 古い再送ログを削除し、最新 `max_rows` 件のみ保持する。
    ///
    /// `max_rows` が `0` でも必ず最新の 1 件を保持し、`current_max_seq_id()` の逆行を防止する。
    pub async fn prune_ws_replay_log_keep_latest(
        &self,
        max_rows: u64,
    ) -> Result<u64, StorageError> {
        let keep = u64_to_i64(max_rows.clamp(1, i64::MAX as u64), "max_rows")?;

        let result = sqlx::query(
            "DELETE FROM ws_replay_log \
             WHERE seq_id NOT IN ( \
                 SELECT seq_id FROM ws_replay_log \
                 ORDER BY seq_id DESC \
                 LIMIT ?1 \
             )",
        )
        .bind(keep)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Workspace CRUD
    // -------------------------------------------------------------------------

    /// ワークスペースを新規登録する（`root_path` 重複時は `StorageError::Conflict`）。
    pub async fn create_workspace(
        &self,
        record: &WorkspaceRecord,
    ) -> Result<WorkspaceRecord, StorageError> {
        let created_at_ms = u64_to_i64(record.created_at_ms, "workspace.created_at_ms")?;
        let updated_at_ms = u64_to_i64(record.updated_at_ms, "workspace.updated_at_ms")?;
        let is_git_repo = i64::from(record.is_git_repo);

        sqlx::query(
            "INSERT INTO workspaces \
             (workspace_id, name, root_path, is_git_repo, dock_layout_json, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(&record.workspace_id)
        .bind(&record.name)
        .bind(&record.root_path)
        .bind(is_git_repo)
        .bind(&record.dock_layout_json)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(record.clone())
    }

    /// `workspace_id` でワークスペースを取得する。
    pub async fn get_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let row: Option<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, created_at_ms, updated_at_ms \
             FROM workspaces WHERE workspace_id = ?1",
        )
        .bind(workspace_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// `root_path` でワークスペースを取得する。
    pub async fn get_workspace_by_root_path(
        &self,
        root_path: &str,
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let row: Option<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, created_at_ms, updated_at_ms \
             FROM workspaces WHERE root_path = ?1",
        )
        .bind(root_path)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 登録済みワークスペース一覧を更新日時の降順で返す。
    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StorageError> {
        let rows: Vec<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, created_at_ms, updated_at_ms \
             FROM workspaces ORDER BY updated_at_ms DESC, workspace_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// ワークスペースのドックレイアウト JSON を更新する。
    pub async fn update_workspace_layout(
        &self,
        workspace_id: &str,
        dock_layout_json: &str,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let result = sqlx::query(
            "UPDATE workspaces SET dock_layout_json = ?1, updated_at_ms = ?2 WHERE workspace_id = ?3",
        )
        .bind(dock_layout_json)
        .bind(updated_at)
        .bind(workspace_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// ワークスペースを削除する（配下の sessions / events / messages / FTS もカスケード削除）。
    pub async fn delete_workspace(&self, workspace_id: &str) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM workspaces WHERE workspace_id = ?1")
            .bind(workspace_id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }

    // -------------------------------------------------------------------------
    // Session CRUD & リカバリ
    // -------------------------------------------------------------------------

    /// セッションを新規作成する。
    pub async fn create_session(
        &self,
        summary: &SessionSummary,
        target: &ExecutionTarget,
        parent_session_id: Option<&str>,
        model_override: Option<&str>,
    ) -> Result<SessionSummary, StorageError> {
        let status = session_status_to_str(summary.status);
        let target_json = serde_json::to_string(target)?;
        let created_at_ms = u64_to_i64(summary.created_at_ms, "session.created_at_ms")?;
        let updated_at_ms = u64_to_i64(summary.updated_at_ms, "session.updated_at_ms")?;
        let effective_parent_session_id =
            parent_session_id.or(summary.parent_session_id.as_deref());
        let effective_model_override = model_override.or(summary.model_override.as_deref());

        sqlx::query(
            "INSERT INTO sessions \
             (session_id, workspace_id, driver_id, external_session_id, parent_session_id, title, \
              status, target_json, worktree_path, model_override, last_error, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .bind(&summary.session_id)
        .bind(&summary.workspace_id)
        .bind(&summary.driver_id)
        .bind(&summary.external_session_id)
        .bind(effective_parent_session_id)
        .bind(&summary.title)
        .bind(status)
        .bind(target_json)
        .bind(&summary.worktree_path)
        .bind(effective_model_override)
        .bind(&summary.last_error)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        let mut persisted = summary.clone();
        persisted.target = target.clone();
        persisted.parent_session_id = effective_parent_session_id.map(str::to_owned);
        persisted.model_override = effective_model_override.map(str::to_owned);
        Ok(persisted)
    }

    /// `session_id` でセッション概要を取得する。
    pub async fn get_session(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionSummary>, StorageError> {
        let row: Option<SessionRow> = sqlx::query_as(
            "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                    title, status, target_json, worktree_path, model_override, last_error, \
                    created_at_ms, updated_at_ms \
             FROM sessions WHERE session_id = ?1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// セッション概要・実行先ターゲット・モデル上書き指定をまとめて取得する。
    pub async fn get_session_target(
        &self,
        session_id: &str,
    ) -> Result<Option<(SessionSummary, ExecutionTarget, Option<String>)>, StorageError> {
        let Some(summary) = self.get_session(session_id).await? else {
            return Ok(None);
        };
        let target = summary.target.clone();
        let model_override = summary.model_override.clone();
        Ok(Some((summary, target, model_override)))
    }

    /// セッション一覧を更新日時の降順で取得する（`workspace_id` 指定時は絞り込み）。
    pub async fn list_sessions(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let rows: Vec<SessionRow> = match workspace_id {
            Some(ws_id) => {
                sqlx::query_as(
                    "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                            title, status, target_json, worktree_path, model_override, last_error, \
                            created_at_ms, updated_at_ms \
                     FROM sessions WHERE workspace_id = ?1 \
                     ORDER BY updated_at_ms DESC, session_id ASC",
                )
                .bind(ws_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                            title, status, target_json, worktree_path, model_override, last_error, \
                            created_at_ms, updated_at_ms \
                     FROM sessions \
                     ORDER BY updated_at_ms DESC, session_id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// セッションの状態・直近エラーを更新する。
    pub async fn update_session_status(
        &self,
        session_id: &str,
        status: SessionStatus,
        last_error: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let result = sqlx::query(
            "UPDATE sessions SET status = ?1, last_error = ?2, updated_at_ms = ?3 \
             WHERE session_id = ?4",
        )
        .bind(session_status_to_str(status))
        .bind(last_error)
        .bind(updated_at)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// 外部セッション ID をセッションに紐づける。
    pub async fn bind_external_session_id(
        &self,
        session_id: &str,
        external_session_id: &str,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let result = sqlx::query(
            "UPDATE sessions SET external_session_id = ?1, updated_at_ms = ?2 \
             WHERE session_id = ?3",
        )
        .bind(external_session_id)
        .bind(updated_at)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// 起動時に前回異常終了で `running` のまま残っていたセッションを `idle` へ安全にリカバリする。
    pub async fn recover_running_sessions_on_startup(
        &self,
        updated_at_ms: u64,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let mut rows: Vec<SessionRow> = sqlx::query_as(
            "UPDATE sessions \
             SET status = 'idle', last_error = ?1, updated_at_ms = ?2 \
             WHERE status = 'running' \
             RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                       title, status, target_json, worktree_path, model_override, last_error, \
                       created_at_ms, updated_at_ms",
        )
        .bind(RECOVERY_REASON)
        .bind(updated_at)
        .fetch_all(&self.pool)
        .await?;

        rows.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        rows.into_iter().map(TryInto::try_into).collect()
    }

    // -------------------------------------------------------------------------
    // Session Events 取得
    // -------------------------------------------------------------------------

    /// セッションイベントを `seq_id` 昇順でページング取得する。
    ///
    /// `limit` は `1..=1000` にクランプされ、`limit + 1` 件取得して `has_more` を正確に返す。
    pub async fn list_session_events(
        &self,
        session_id: &str,
        after_seq_id: Option<u64>,
        limit: u32,
    ) -> Result<(Vec<PersistedSessionEvent>, bool), StorageError> {
        let clamped_limit = limit.clamp(1, MAX_SESSION_EVENTS_LIMIT);
        let fetch_limit = i64::from(clamped_limit) + 1;

        let rows: Vec<SessionEventRow> = match after_seq_id {
            Some(after) => {
                let after_i64 = u64_to_i64(after, "after_seq_id")?;
                sqlx::query_as(
                    "SELECT seq_id, session_id, turn_id, event_json, created_at_ms \
                     FROM session_events \
                     WHERE session_id = ?1 AND seq_id > ?2 \
                     ORDER BY seq_id ASC \
                     LIMIT ?3",
                )
                .bind(session_id)
                .bind(after_i64)
                .bind(fetch_limit)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT seq_id, session_id, turn_id, event_json, created_at_ms \
                     FROM session_events \
                     WHERE session_id = ?1 \
                     ORDER BY seq_id ASC \
                     LIMIT ?2",
                )
                .bind(session_id)
                .bind(fetch_limit)
                .fetch_all(&self.pool)
                .await?
            }
        };

        let has_more = rows.len() > clamped_limit as usize;
        let events = rows
            .into_iter()
            .take(clamped_limit as usize)
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        Ok((events, has_more))
    }

    // -------------------------------------------------------------------------
    // Message 永続化 & FTS5 全文検索
    // -------------------------------------------------------------------------

    /// 検索対象メッセージを `session_messages` に保存する（FTS5 はトリガーで自動同期）。
    pub async fn insert_session_message(
        &self,
        session_id: &str,
        turn_id: &str,
        role: &str,
        content: &str,
        seq_id: u64,
        created_at_ms: u64,
    ) -> Result<i64, StorageError> {
        let seq = u64_to_i64(seq_id, "message.seq_id")?;
        let created_at = u64_to_i64(created_at_ms, "message.created_at_ms")?;

        let result = sqlx::query(
            "INSERT INTO session_messages (session_id, turn_id, role, content, seq_id, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(session_id)
        .bind(turn_id)
        .bind(role)
        .bind(content)
        .bind(seq)
        .bind(created_at)
        .execute(&self.pool)
        .await?;

        Ok(result.last_insert_rowid())
    }

    /// セッションメッセージを全文検索する。
    ///
    /// - 前後空白をトリムし空文字列なら空配列を返す。
    /// - `limit` は `1..=100` にクランプする。
    /// - Unicode 3 文字以上は FTS5 trigram 単一フレーズ検索（特殊記号の構文インジェクション防止）。
    /// - Unicode 1〜2 文字はエスケープ済み `LIKE ... ESCAPE '\'` による部分一致検索。
    pub async fn search_messages(
        &self,
        workspace_id: Option<&str>,
        query: &str,
        limit: u32,
    ) -> Result<Vec<SessionSearchHit>, StorageError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Ok(Vec::new());
        }
        let char_count = trimmed.chars().count();
        if char_count > MAX_SEARCH_QUERY_CHARS {
            return Ok(Vec::new());
        }

        let clamped_limit = i64::from(limit.clamp(1, MAX_SEARCH_LIMIT));
        let rows: Vec<SearchHitRow> = if char_count >= 3 {
            let phrase = format_fts5_phrase(trimmed);
            match workspace_id {
                Some(ws_id) => {
                    sqlx::query_as(
                        "SELECT m.session_id, s.workspace_id, s.title AS session_title, \
                                m.turn_id, m.role, m.content, m.seq_id, m.created_at_ms \
                         FROM session_messages_fts \
                         JOIN session_messages m ON m.message_id = session_messages_fts.rowid \
                         JOIN sessions s ON s.session_id = m.session_id \
                         WHERE session_messages_fts MATCH ?1 AND s.workspace_id = ?2 \
                         ORDER BY m.seq_id DESC \
                         LIMIT ?3",
                    )
                    .bind(phrase)
                    .bind(ws_id)
                    .bind(clamped_limit)
                    .fetch_all(&self.pool)
                    .await?
                }
                None => {
                    sqlx::query_as(
                        "SELECT m.session_id, s.workspace_id, s.title AS session_title, \
                                m.turn_id, m.role, m.content, m.seq_id, m.created_at_ms \
                         FROM session_messages_fts \
                         JOIN session_messages m ON m.message_id = session_messages_fts.rowid \
                         JOIN sessions s ON s.session_id = m.session_id \
                         WHERE session_messages_fts MATCH ?1 \
                         ORDER BY m.seq_id DESC \
                         LIMIT ?2",
                    )
                    .bind(phrase)
                    .bind(clamped_limit)
                    .fetch_all(&self.pool)
                    .await?
                }
            }
        } else {
            let pattern = format!("%{}%", escape_like_pattern(trimmed));
            match workspace_id {
                Some(ws_id) => {
                    sqlx::query_as(
                        "SELECT m.session_id, s.workspace_id, s.title AS session_title, \
                                m.turn_id, m.role, m.content, m.seq_id, m.created_at_ms \
                         FROM session_messages m \
                         JOIN sessions s ON s.session_id = m.session_id \
                         WHERE m.content LIKE ?1 ESCAPE '\\' AND s.workspace_id = ?2 \
                         ORDER BY m.seq_id DESC \
                         LIMIT ?3",
                    )
                    .bind(pattern)
                    .bind(ws_id)
                    .bind(clamped_limit)
                    .fetch_all(&self.pool)
                    .await?
                }
                None => {
                    sqlx::query_as(
                        "SELECT m.session_id, s.workspace_id, s.title AS session_title, \
                                m.turn_id, m.role, m.content, m.seq_id, m.created_at_ms \
                         FROM session_messages m \
                         JOIN sessions s ON s.session_id = m.session_id \
                         WHERE m.content LIKE ?1 ESCAPE '\\' \
                         ORDER BY m.seq_id DESC \
                         LIMIT ?2",
                    )
                    .bind(pattern)
                    .bind(clamped_limit)
                    .fetch_all(&self.pool)
                    .await?
                }
            }
        };

        rows.into_iter().map(|row| row.into_hit(trimmed)).collect()
    }
}

// -----------------------------------------------------------------------------
// 内部行マッピング型・変換ヘルパー
// -----------------------------------------------------------------------------

#[derive(FromRow)]
struct WorkspaceRow {
    workspace_id: String,
    name: String,
    root_path: String,
    is_git_repo: i64,
    dock_layout_json: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<WorkspaceRow> for WorkspaceRecord {
    type Error = StorageError;

    fn try_from(row: WorkspaceRow) -> Result<Self, Self::Error> {
        Ok(Self {
            workspace_id: row.workspace_id,
            name: row.name,
            root_path: row.root_path,
            is_git_repo: row.is_git_repo != 0,
            dock_layout_json: row.dock_layout_json,
            created_at_ms: i64_to_u64(row.created_at_ms, "workspaces.created_at_ms")?,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "workspaces.updated_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct SessionRow {
    session_id: String,
    workspace_id: String,
    driver_id: String,
    external_session_id: Option<String>,
    parent_session_id: Option<String>,
    title: String,
    status: String,
    target_json: String,
    worktree_path: Option<String>,
    model_override: Option<String>,
    last_error: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<SessionRow> for SessionSummary {
    type Error = StorageError;

    fn try_from(row: SessionRow) -> Result<Self, Self::Error> {
        let status = parse_session_status(&row.status)?;
        let target: ExecutionTarget = serde_json::from_str(&row.target_json)?;
        Ok(Self {
            session_id: row.session_id,
            workspace_id: row.workspace_id,
            driver_id: row.driver_id,
            external_session_id: row.external_session_id,
            parent_session_id: row.parent_session_id,
            title: row.title,
            status,
            target,
            worktree_path: row.worktree_path,
            model_override: row.model_override,
            last_error: row.last_error,
            created_at_ms: i64_to_u64(row.created_at_ms, "sessions.created_at_ms")?,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "sessions.updated_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct SessionEventRow {
    seq_id: i64,
    session_id: String,
    turn_id: Option<String>,
    event_json: String,
    created_at_ms: i64,
}

impl TryFrom<SessionEventRow> for PersistedSessionEvent {
    type Error = StorageError;

    fn try_from(row: SessionEventRow) -> Result<Self, Self::Error> {
        let event: NormalizedAgentEvent = serde_json::from_str(&row.event_json)?;
        Ok(Self {
            seq_id: i64_to_u64(row.seq_id, "session_events.seq_id")?,
            session_id: row.session_id,
            turn_id: row.turn_id,
            event,
            created_at_ms: i64_to_u64(row.created_at_ms, "session_events.created_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct SearchHitRow {
    session_id: String,
    workspace_id: String,
    session_title: String,
    turn_id: String,
    role: String,
    content: String,
    seq_id: i64,
    created_at_ms: i64,
}

impl SearchHitRow {
    fn into_hit(self, query: &str) -> Result<SessionSearchHit, StorageError> {
        Ok(SessionSearchHit {
            session_id: self.session_id,
            workspace_id: self.workspace_id,
            session_title: self.session_title,
            turn_id: self.turn_id,
            role: self.role,
            snippet: build_snippet(&self.content, query),
            seq_id: i64_to_u64(self.seq_id, "session_messages.seq_id")?,
            created_at_ms: i64_to_u64(self.created_at_ms, "session_messages.created_at_ms")?,
        })
    }
}

fn ensure_parent_dir(db_path: &Path) -> Result<(), StorageError> {
    let Some(parent) = db_path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(());
    }

    fs::create_dir_all(parent).map_err(|err| {
        StorageError::Database(format!("failed to create database parent directory: {err}"))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        fs::set_permissions(parent, perms).map_err(|err| {
            StorageError::Database(format!(
                "failed to restrict database directory permissions: {err}"
            ))
        })?;
    }

    Ok(())
}

fn u64_to_i64(value: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(value)
        .map_err(|_| StorageError::InvalidData(format!("{field} overflows i64: {value}")))
}

fn i64_to_u64(value: i64, field: &str) -> Result<u64, StorageError> {
    u64::try_from(value)
        .map_err(|_| StorageError::InvalidData(format!("{field} must be non-negative: {value}")))
}

fn session_status_to_str(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Idle => "idle",
        SessionStatus::Running => "running",
        SessionStatus::Error => "error",
        SessionStatus::Stopped => "stopped",
    }
}

fn parse_session_status(raw: &str) -> Result<SessionStatus, StorageError> {
    match raw {
        "idle" => Ok(SessionStatus::Idle),
        "running" => Ok(SessionStatus::Running),
        "error" => Ok(SessionStatus::Error),
        "stopped" => Ok(SessionStatus::Stopped),
        _ => Err(StorageError::InvalidData(format!(
            "unknown session status: {raw}"
        ))),
    }
}

fn deserialize_envelopes(rows: Vec<String>) -> Result<Vec<WsServerEnvelope>, StorageError> {
    rows.into_iter()
        .map(|json| serde_json::from_str(&json).map_err(StorageError::from))
        .collect()
}

fn format_fts5_phrase(raw: &str) -> String {
    let escaped = raw.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn build_snippet(content: &str, needle: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= SNIPPET_CONTEXT_CHARS * 2 {
        return content.to_owned();
    }

    let (match_orig_char_idx, match_orig_len) = if let Some(byte_idx) = content.find(needle) {
        (content[..byte_idx].chars().count(), needle.chars().count())
    } else {
        let mut lower_content = String::with_capacity(content.len());
        let mut byte_to_orig_char = Vec::with_capacity(content.len());
        for (orig_idx, ch) in content.chars().enumerate() {
            for lower_ch in ch.to_lowercase() {
                lower_content.push(lower_ch);
                byte_to_orig_char.resize(lower_content.len(), orig_idx);
            }
        }
        let lower_needle = needle.to_lowercase();
        if let Some(byte_idx) = lower_content.find(&lower_needle) {
            let start_orig = byte_to_orig_char.get(byte_idx).copied().unwrap_or(0);
            let match_end_byte = byte_idx.saturating_add(lower_needle.len());
            let end_orig = if match_end_byte == 0 {
                start_orig
            } else {
                byte_to_orig_char
                    .get(match_end_byte.saturating_sub(1))
                    .map(|idx| idx.saturating_add(1))
                    .unwrap_or(chars.len())
            };
            (start_orig, end_orig.saturating_sub(start_orig))
        } else {
            (0, needle.chars().count())
        }
    };

    let start = match_orig_char_idx
        .min(chars.len())
        .saturating_sub(SNIPPET_CONTEXT_CHARS);
    let end = match_orig_char_idx
        .saturating_add(match_orig_len)
        .saturating_add(SNIPPET_CONTEXT_CHARS)
        .min(chars.len())
        .max(start);

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    for ch in &chars[start..end] {
        out.push(*ch);
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_snippet_does_not_panic_on_unicode_case_expansion() {
        let content = format!("{}{}needle", "İ".repeat(60), "a".repeat(40));
        let snippet = build_snippet(&content, "NEEDLE");
        assert!(snippet.contains("needle"), "unexpected snippet: {snippet}");
    }

    #[tokio::test]
    async fn delete_workspace_leaves_zero_fts_orphans_and_passes_integrity_check() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");

        let ws = WorkspaceRecord {
            workspace_id: "ws_fts".to_owned(),
            name: "WS FTS".to_owned(),
            root_path: "/repos/fts".to_owned(),
            is_git_repo: true,
            dock_layout_json: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        storage.create_workspace(&ws).await.expect("create ws");

        let target = ExecutionTarget::Local {
            working_dir: "/repos/fts".to_owned(),
        };
        let parent = SessionSummary {
            session_id: "ses_parent".to_owned(),
            workspace_id: "ws_fts".to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Parent".to_owned(),
            status: SessionStatus::Idle,
            target: target.clone(),
            worktree_path: None,
            model_override: None,
            last_error: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        let child = SessionSummary {
            session_id: "ses_child".to_owned(),
            parent_session_id: Some("ses_parent".to_owned()),
            title: "Child".to_owned(),
            ..parent.clone()
        };
        storage
            .create_session(&parent, &target, None, None)
            .await
            .expect("create parent");
        storage
            .create_session(&child, &target, None, None)
            .await
            .expect("create child");

        storage
            .insert_session_message(
                "ses_parent",
                "t1",
                "assistant",
                "親セッションの孤児検証メッセージ",
                1,
                101,
            )
            .await
            .expect("insert parent msg");
        storage
            .insert_session_message(
                "ses_child",
                "t2",
                "assistant",
                "子セッションの孤児検証メッセージ",
                2,
                102,
            )
            .await
            .expect("insert child msg");

        assert!(storage.delete_workspace("ws_fts").await.expect("delete ws"));

        let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_messages_fts")
            .fetch_one(&storage.pool)
            .await
            .expect("count fts rows");
        assert_eq!(fts_count, 0);

        sqlx::query(
            "INSERT INTO session_messages_fts(session_messages_fts) VALUES ('integrity-check')",
        )
        .execute(&storage.pool)
        .await
        .expect("fts integrity-check");

        storage.close().await;
    }
}

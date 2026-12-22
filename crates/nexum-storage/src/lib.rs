#![forbid(unsafe_code)]
//! Nexum 永続化層（SQLite WAL + FTS5 + `seq_id` イベントログ）。

mod error;
pub mod glossary;
pub mod lease_scope;
pub mod lease_types;
pub mod peer_group;
pub mod postgres;
pub mod project;
pub mod provider_connection;
mod remote;
mod remote_pwa;
pub mod usage;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nexum_contracts::{
    AttentionItem, AttentionKind, AttentionOption, AttentionStatus, CanvasLayout, CanvasPosition,
    CanvasViewport, CompactionStrategy, CompactionTriggerKind, DaemonEvent, ExecutionTarget,
    NormalizedAgentEvent, PermissionMode, PersistedSessionEvent, ScratchFileRef,
    SessionCompactionRecord, SessionSearchHit, SessionStatus, SessionSummary, WorkflowEdge,
    WorkflowEdgeKind, WorkflowRunDetail, WorkflowRunStatus, WorkflowStageKind,
    WorkflowStageRunStatus, WorkflowStageRunSummary, WorkspaceRecord, WsServerEnvelope,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, QueryBuilder, Sqlite, SqliteConnection, SqlitePool};

pub use error::StorageError;
pub use glossary::*;
pub use lease_types::{
    LeaseAcquireOutcome, LeaseAcquireRequest, LeaseEventNotification, LeaseGraceOutcome,
    LeaseInvalidation, LeaseListFilter, LeaseRecoveryOutcome, LeaseReleaseOutcome,
    LeaseRevokeOutcome, LeaseTickOutcome,
};
pub use peer_group::*;
pub use postgres::{
    LEASE_EVENTS_CHANNEL, PgLeaseEventListener, PostgresSharedStorage, SHARED_MIGRATION_SQL,
};
pub use project::*;
pub use provider_connection::*;
pub use remote_pwa::*;
pub use usage::*;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_CONNECTIONS: u32 = 8;
const MAX_SESSION_EVENTS_LIMIT: u32 = 4000;
/// `list_session_events_raw` の 1 バッチあたり元イベント読込行数。
const SESSION_EVENTS_RAW_BATCH_SIZE: usize = 2048;
/// `list_session_events_raw` の 1 ページあたり元イベント走査上限行数。
const MAX_SESSION_EVENTS_RAW_SCAN_ROWS: usize = 65_536;
/// `session.events` 1 ページあたりの既定累積ペイロード上限（2 MiB）。
pub const DEFAULT_SESSION_EVENTS_MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_REPLAY_LIMIT: u32 = 1000;
const MAX_SEARCH_LIMIT: u32 = 100;
const MAX_SEARCH_QUERY_CHARS: usize = 1024;
const MAX_ATTENTION_LIST_LIMIT: u32 = 1000;
const DEFAULT_ATTENTION_LIST_LIMIT: u32 = 500;
const MAX_WORKFLOW_LIST_LIMIT: u32 = 500;
const DEFAULT_WORKFLOW_LIST_LIMIT: u32 = 100;
const MAX_CANVAS_LAYOUT_BYTES: usize = 1024 * 1024;
/// Canvas レイアウトの `positions` マップで許容する最大エントリ数。
pub const MAX_CANVAS_LAYOUT_ENTRIES: usize = 4096;
const SNIPPET_CONTEXT_CHARS: usize = 48;
const RECOVERY_REASON: &str = "前回プロセス終了時に実行中だったため自動リカバリしました";
const ATTENTION_RECOVERY_REASON: &str =
    "前回プロセス終了時に未解決だったため自動期限切れにしました";

/// `NormalizedAgentEvent` へのデシリアライズを省いた生 JSON 形式の永続化済みセッションイベント。
///
/// `PersistedSessionEvent` と同一の JSON スキーマへシリアライズされる。
#[derive(Debug, Clone, Serialize)]
pub struct RawPersistedSessionEvent {
    pub seq_id: u64,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub event: Box<RawValue>,
    pub created_at_ms: u64,
}

/// `finalize_worker_turn_atomic` の実行結果。
#[derive(Debug, Clone)]
pub struct FinalizeWorkerTurnOutcome {
    /// 新規イベントとして永続化されたか（`false` の場合は重複リプレイ）。
    pub inserted: bool,
    /// `status_update` が指定された場合の更新後セッションサマリ。
    pub updated_summary: Option<SessionSummary>,
}

/// 起動フェーズ②の未アタッチセッション復旧対象。
#[derive(Debug, Clone)]
pub struct StartupRecoveryCandidate {
    pub session_id: String,
    /// 未終了ターンが存在する場合のターン ID（`active_turn_id` または `turn_finished` 未記録の最新ターン）。
    pub unfinished_turn_id: Option<String>,
}

async fn retry_sqlite_busy<T, F, Fut>(mut op: F) -> Result<T, StorageError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, StorageError>>,
{
    const MAX_ATTEMPTS: usize = 20;
    let mut attempt = 0usize;
    loop {
        match op().await {
            Ok(val) => return Ok(val),
            Err(StorageError::Database(msg))
                if attempt + 1 < MAX_ATTEMPTS
                    && (msg.contains("database is locked")
                        || msg.contains("database table is locked")) =>
            {
                attempt += 1;
                let delay_ms = 5u64.saturating_mul((attempt as u64).min(5));
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// `list_session_events_raw` のページ結果（`SessionEventsResult` と同一の JSON スキーマ）。
#[derive(Debug, Clone, Serialize)]
pub struct RawSessionEventsPage {
    pub events: Vec<RawPersistedSessionEvent>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_item_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_seq_id: Option<u64>,
}

fn is_timeline_notice_kind(event_kind: &str) -> bool {
    matches!(
        event_kind,
        "context_compacted" | "subagent_linked" | "session_error"
    )
}

/// ワークフローステージ状態更新パラメータ。
///
/// 各任意フィールドは 3 値を表す:
/// - `None`: 既存値を保持（未更新）
/// - `Some(None)`: `NULL` にクリア
/// - `Some(Some(value))`: 指定値で更新
#[derive(Debug, Clone)]
pub struct WorkflowStageStatusUpdate<'a> {
    pub status: WorkflowStageRunStatus,
    pub session_id: Option<Option<&'a str>>,
    pub worktree_path: Option<Option<&'a str>>,
    pub active_attention_id: Option<Option<&'a str>>,
    pub output_summary: Option<Option<&'a str>>,
    pub last_error: Option<Option<&'a str>>,
    pub started_at_ms: Option<Option<u64>>,
    pub finished_at_ms: Option<Option<u64>>,
    pub updated_at_ms: u64,
}

impl<'a> WorkflowStageStatusUpdate<'a> {
    /// 必須項目のみ指定した部分更新パラメータを生成する（任意項目はすべて未更新）。
    pub fn new(status: WorkflowStageRunStatus, updated_at_ms: u64) -> Self {
        Self {
            status,
            session_id: None,
            worktree_path: None,
            active_attention_id: None,
            output_summary: None,
            last_error: None,
            started_at_ms: None,
            finished_at_ms: None,
            updated_at_ms,
        }
    }

    /// `session_id` を設定またはクリアする。
    pub fn with_session_id(mut self, session_id: Option<&'a str>) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// `worktree_path` を設定またはクリアする。
    pub fn with_worktree_path(mut self, worktree_path: Option<&'a str>) -> Self {
        self.worktree_path = Some(worktree_path);
        self
    }

    /// `active_attention_id` を設定またはクリアする。
    pub fn with_active_attention_id(mut self, active_attention_id: Option<&'a str>) -> Self {
        self.active_attention_id = Some(active_attention_id);
        self
    }

    /// `output_summary` を設定またはクリアする。
    pub fn with_output_summary(mut self, output_summary: Option<&'a str>) -> Self {
        self.output_summary = Some(output_summary);
        self
    }

    /// `last_error` を設定またはクリアする。
    pub fn with_last_error(mut self, last_error: Option<&'a str>) -> Self {
        self.last_error = Some(last_error);
        self
    }

    /// `started_at_ms` を設定またはクリアする。
    pub fn with_started_at_ms(mut self, started_at_ms: Option<u64>) -> Self {
        self.started_at_ms = Some(started_at_ms);
        self
    }

    /// `finished_at_ms` を設定またはクリアする。
    pub fn with_finished_at_ms(mut self, finished_at_ms: Option<u64>) -> Self {
        self.finished_at_ms = Some(finished_at_ms);
        self
    }
}

type LeasePrincipalLockMap =
    Arc<tokio::sync::Mutex<HashMap<(String, String), std::sync::Weak<tokio::sync::Mutex<()>>>>>;

/// SQLite ベースの Nexum 永続化ストア。
#[derive(Clone, Debug)]
pub struct SqliteStorage {
    pool: SqlitePool,
    pub(crate) lease_locks: LeasePrincipalLockMap,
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

        let storage = Self {
            pool,
            lease_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        };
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

        let storage = Self {
            pool,
            lease_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        };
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

    /// 現在の `ws_replay_log` および `session_events` における最大 `seq_id` を返す（空なら `0`）。
    pub async fn current_max_seq_id(&self) -> Result<u64, StorageError> {
        let max_seq: i64 = sqlx::query_scalar(
            "SELECT MAX(max_seq) FROM ( \
                 SELECT COALESCE(MAX(seq_id), 0) AS max_seq FROM ws_replay_log \
                 UNION ALL \
                 SELECT COALESCE(MAX(seq_id), 0) AS max_seq FROM session_events \
             )",
        )
        .fetch_one(&self.pool)
        .await?;
        i64_to_u64(max_seq, "current_max_seq_id")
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

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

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

    /// 単一 `BEGIN IMMEDIATE ... COMMIT` トランザクション内でワーカーイベントを冪等かつ原子的に永続化する。
    ///
    /// - 対象セッションが存在しない場合は `StorageError::NotFound`。
    /// - `active_worker_id != Some(worker_id)`（未バインド・解除後・別ワーカー）の場合は `StorageError::Conflict`。
    /// - `active_worker_id == Some(worker_id)` かつ `worker_seq <= last_acked_worker_seq` の場合は
    ///   重複リプレイと判定して挿入をスキップし、`Ok(false)` を返す。
    /// - `worker_seq > last_acked_worker_seq` の場合は `session_events` と `ws_replay_log` を挿入し、
    ///   `last_acked_worker_seq`・`updated_at_ms` を更新して `Ok(true)` を返す。
    pub async fn append_worker_session_event_with_replay(
        &self,
        worker_id: &str,
        worker_seq: u64,
        event: &PersistedSessionEvent,
        envelope: &WsServerEnvelope,
    ) -> Result<bool, StorageError> {
        if worker_id.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "worker_id must not be empty".to_owned(),
            ));
        }
        if worker_seq == 0 {
            return Err(StorageError::InvalidData(
                "worker_seq must be positive".to_owned(),
            ));
        }
        if event.seq_id == 0 || envelope.seq_id == 0 || event.seq_id != envelope.seq_id {
            return Err(StorageError::InvalidData(format!(
                "event.seq_id ({}) and envelope.seq_id ({}) must be positive and equal",
                event.seq_id, envelope.seq_id
            )));
        }

        let worker_seq_i64 = u64_to_i64(worker_seq, "worker_seq")?;
        let event_seq_id = u64_to_i64(event.seq_id, "event.seq_id")?;
        let event_created_at_ms = u64_to_i64(event.created_at_ms, "event.created_at_ms")?;
        let event_kind = event.event.kind_name();
        let event_turn_id = event.turn_id.as_deref().or_else(|| event.event.turn_id());
        let event_json = serde_json::to_string(&event.event)?;

        let envelope_seq_id = u64_to_i64(envelope.seq_id, "envelope.seq_id")?;
        let envelope_created_at_ms = u64_to_i64(envelope.timestamp_ms, "envelope.timestamp_ms")?;
        let envelope_json = serde_json::to_string(envelope)?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let cursor_row: Option<(Option<String>, i64)> = sqlx::query_as(
            "SELECT active_worker_id, last_acked_worker_seq \
             FROM sessions WHERE session_id = ?1",
        )
        .bind(&event.session_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some((active_worker_id, last_acked_i64)) = cursor_row else {
            let _ = tx.rollback().await;
            return Err(StorageError::NotFound(format!(
                "session not found: {}",
                event.session_id
            )));
        };

        if active_worker_id.as_deref() != Some(worker_id) {
            let _ = tx.rollback().await;
            return Err(StorageError::Conflict(format!(
                "session {} is bound to worker {:?}, not {}",
                event.session_id, active_worker_id, worker_id
            )));
        }

        let last_acked_worker_seq =
            match i64_to_u64(last_acked_i64, "sessions.last_acked_worker_seq") {
                Ok(seq) => seq,
                Err(err) => {
                    let _ = tx.rollback().await;
                    return Err(err);
                }
            };
        if worker_seq <= last_acked_worker_seq {
            tx.rollback().await?;
            return Ok(false);
        }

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

        sqlx::query(
            "UPDATE sessions \
             SET last_acked_worker_seq = ?1, updated_at_ms = ?2 \
             WHERE session_id = ?3",
        )
        .bind(worker_seq_i64)
        .bind(event_created_at_ms)
        .bind(&event.session_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(true)
    }

    /// 単一 `BEGIN IMMEDIATE ... COMMIT` トランザクションでインプロセス経路の `TurnFinished` 永続化・
    /// 任意の assistant メッセージ冪等保存・条件付き `active_turn_id = NULL`・`status`/`last_error` 更新を一括実行する。
    ///
    /// SQLite の一時ロック競合は `retry_sqlite_busy` で自動再試行する。
    #[allow(clippy::too_many_arguments)]
    pub async fn finalize_turn_atomic(
        &self,
        event: &PersistedSessionEvent,
        envelope: &WsServerEnvelope,
        clear_active_turn_if_matches: Option<&str>,
        status_update: Option<(SessionStatus, Option<&str>)>,
        assistant_content: Option<&str>,
        update_last_output_at: bool,
        updated_at_ms: u64,
    ) -> Result<Option<SessionSummary>, StorageError> {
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
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let assistant_text = assistant_content
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        retry_sqlite_busy(|| {
            let pool = self.pool.clone();
            let session_id = event.session_id.clone();
            let event_turn_id = event_turn_id.map(str::to_owned);
            let event_json = event_json.clone();
            let envelope_json = envelope_json.clone();
            let clear_match = clear_active_turn_if_matches.map(str::to_owned);
            let status_upd =
                status_update.map(|(st, err)| (session_status_to_str(st), err.map(str::to_owned)));
            let assistant_text = assistant_text.clone();
            async move {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

                if let (Some(tid), Some(content)) =
                    (event_turn_id.as_deref(), assistant_text.as_deref())
                {
                    sqlx::query(
                        "INSERT INTO session_messages (session_id, turn_id, role, content, seq_id, created_at_ms) \
                         SELECT ?1, ?2, 'assistant', ?3, ?4, ?5 \
                         WHERE NOT EXISTS ( \
                           SELECT 1 FROM session_messages \
                           WHERE session_id = ?1 AND turn_id = ?2 AND role = 'assistant' \
                         )",
                    )
                    .bind(&session_id)
                    .bind(tid)
                    .bind(content)
                    .bind(event_seq_id)
                    .bind(updated_at)
                    .execute(&mut *tx)
                    .await?;
                }

                sqlx::query(
                    "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(event_seq_id)
                .bind(&session_id)
                .bind(event_turn_id.as_deref())
                .bind(event_kind)
                .bind(&event_json)
                .bind(event_created_at_ms)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "INSERT INTO ws_replay_log (seq_id, session_id, envelope_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(envelope_seq_id)
                .bind(Some(session_id.as_str()))
                .bind(&envelope_json)
                .bind(envelope_created_at_ms)
                .execute(&mut *tx)
                .await?;

                if update_last_output_at && assistant_text.is_some() {
                    sqlx::query(
                        "UPDATE sessions \
                         SET last_output_at_ms = CASE \
                           WHEN last_output_at_ms IS NULL OR last_output_at_ms < ?1 THEN ?1 \
                           ELSE last_output_at_ms END \
                         WHERE session_id = ?2",
                    )
                    .bind(updated_at)
                    .bind(&session_id)
                    .execute(&mut *tx)
                    .await?;
                }

                let updated_summary = match (clear_match.as_deref(), status_upd) {
                    (Some(match_tid), Some((next_status, next_error))) => {
                        let row: Option<SessionRow> = sqlx::query_as(
                            "UPDATE sessions \
                             SET active_turn_id = CASE WHEN active_turn_id = ?1 THEN NULL ELSE active_turn_id END, \
                                 status = ?2, last_error = ?3, updated_at_ms = ?4 \
                             WHERE session_id = ?5 \
                             RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                                       title, status, target_json, worktree_path, model_override, reasoning_effort, \
                                       permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                                       last_turn_started_at_ms, last_output_at_ms, harness_name, \
                                       harness_role, workflow_run_id, workflow_stage_id, last_error, \
                                       created_at_ms, updated_at_ms",
                        )
                        .bind(match_tid)
                        .bind(next_status)
                        .bind(next_error.as_deref())
                        .bind(updated_at)
                        .bind(&session_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                        row.map(TryInto::try_into).transpose()?
                    }
                    (Some(match_tid), None) => {
                        sqlx::query(
                            "UPDATE sessions \
                             SET active_turn_id = CASE WHEN active_turn_id = ?1 THEN NULL ELSE active_turn_id END, \
                                 updated_at_ms = ?2 \
                             WHERE session_id = ?3",
                        )
                        .bind(match_tid)
                        .bind(updated_at)
                        .bind(&session_id)
                        .execute(&mut *tx)
                        .await?;
                        None
                    }
                    (None, Some((next_status, next_error))) => {
                        let row: Option<SessionRow> = sqlx::query_as(
                            "UPDATE sessions \
                             SET status = ?1, last_error = ?2, updated_at_ms = ?3 \
                             WHERE session_id = ?4 \
                             RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                                       title, status, target_json, worktree_path, model_override, reasoning_effort, \
                                       permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                                       last_turn_started_at_ms, last_output_at_ms, harness_name, \
                                       harness_role, workflow_run_id, workflow_stage_id, last_error, \
                                       created_at_ms, updated_at_ms",
                        )
                        .bind(next_status)
                        .bind(next_error.as_deref())
                        .bind(updated_at)
                        .bind(&session_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                        row.map(TryInto::try_into).transpose()?
                    }
                    (None, None) => None,
                };

                tx.commit().await?;
                Ok(updated_summary)
            }
        })
        .await
    }

    /// 単一 `BEGIN IMMEDIATE ... COMMIT` トランザクションでワーカー経路の `TurnFinished` 永続化・
    /// 任意の assistant メッセージ冪等保存・`last_acked_worker_seq` 更新・条件付き `active_turn_id = NULL`・
    /// `status`/`last_error` 更新を一括実行する。
    ///
    /// - 対象セッションが存在しない場合は `StorageError::NotFound`。
    /// - `active_worker_id != Some(worker_id)` の場合は `StorageError::Conflict`。
    /// - `worker_seq <= last_acked_worker_seq` の重複リプレイ時は `inserted = false` を返す。
    /// - SQLite の一時ロック競合は `retry_sqlite_busy` で自動再試行する。
    #[allow(clippy::too_many_arguments)]
    pub async fn finalize_worker_turn_atomic(
        &self,
        worker_id: &str,
        worker_seq: u64,
        event: &PersistedSessionEvent,
        envelope: &WsServerEnvelope,
        clear_active_turn_if_matches: Option<&str>,
        status_update: Option<(SessionStatus, Option<&str>)>,
        assistant_content: Option<&str>,
        update_last_output_at: bool,
        updated_at_ms: u64,
    ) -> Result<FinalizeWorkerTurnOutcome, StorageError> {
        if worker_id.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "worker_id must not be empty".to_owned(),
            ));
        }
        if worker_seq == 0 {
            return Err(StorageError::InvalidData(
                "worker_seq must be positive".to_owned(),
            ));
        }
        if event.seq_id == 0 || envelope.seq_id == 0 || event.seq_id != envelope.seq_id {
            return Err(StorageError::InvalidData(format!(
                "event.seq_id ({}) and envelope.seq_id ({}) must be positive and equal",
                event.seq_id, envelope.seq_id
            )));
        }

        let worker_seq_i64 = u64_to_i64(worker_seq, "worker_seq")?;
        let event_seq_id = u64_to_i64(event.seq_id, "event.seq_id")?;
        let event_created_at_ms = u64_to_i64(event.created_at_ms, "event.created_at_ms")?;
        let event_kind = event.event.kind_name();
        let event_turn_id = event.turn_id.as_deref().or_else(|| event.event.turn_id());
        let event_json = serde_json::to_string(&event.event)?;

        let envelope_seq_id = u64_to_i64(envelope.seq_id, "envelope.seq_id")?;
        let envelope_created_at_ms = u64_to_i64(envelope.timestamp_ms, "envelope.timestamp_ms")?;
        let envelope_json = serde_json::to_string(envelope)?;
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let assistant_text = assistant_content
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        retry_sqlite_busy(|| {
            let pool = self.pool.clone();
            let worker_id = worker_id.to_owned();
            let session_id = event.session_id.clone();
            let event_turn_id = event_turn_id.map(str::to_owned);
            let event_json = event_json.clone();
            let envelope_json = envelope_json.clone();
            let clear_match = clear_active_turn_if_matches.map(str::to_owned);
            let status_upd =
                status_update.map(|(st, err)| (session_status_to_str(st), err.map(str::to_owned)));
            let assistant_text = assistant_text.clone();
            async move {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

                let cursor_row: Option<(Option<String>, i64)> = sqlx::query_as(
                    "SELECT active_worker_id, last_acked_worker_seq \
                     FROM sessions WHERE session_id = ?1",
                )
                .bind(&session_id)
                .fetch_optional(&mut *tx)
                .await?;

                let Some((active_worker_id, last_acked_i64)) = cursor_row else {
                    let _ = tx.rollback().await;
                    return Err(StorageError::NotFound(format!(
                        "session not found: {session_id}"
                    )));
                };

                if active_worker_id.as_deref() != Some(worker_id.as_str()) {
                    let _ = tx.rollback().await;
                    return Err(StorageError::Conflict(format!(
                        "session {session_id} is bound to worker {active_worker_id:?}, not {worker_id}"
                    )));
                }

                let last_acked_worker_seq =
                    match i64_to_u64(last_acked_i64, "sessions.last_acked_worker_seq") {
                        Ok(seq) => seq,
                        Err(err) => {
                            let _ = tx.rollback().await;
                            return Err(err);
                        }
                    };
                if worker_seq <= last_acked_worker_seq {
                    tx.rollback().await?;
                    return Ok(FinalizeWorkerTurnOutcome {
                        inserted: false,
                        updated_summary: None,
                    });
                }

                if let (Some(tid), Some(content)) =
                    (event_turn_id.as_deref(), assistant_text.as_deref())
                {
                    sqlx::query(
                        "INSERT INTO session_messages (session_id, turn_id, role, content, seq_id, created_at_ms) \
                         SELECT ?1, ?2, 'assistant', ?3, ?4, ?5 \
                         WHERE NOT EXISTS ( \
                           SELECT 1 FROM session_messages \
                           WHERE session_id = ?1 AND turn_id = ?2 AND role = 'assistant' \
                         )",
                    )
                    .bind(&session_id)
                    .bind(tid)
                    .bind(content)
                    .bind(event_seq_id)
                    .bind(updated_at)
                    .execute(&mut *tx)
                    .await?;
                }

                sqlx::query(
                    "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(event_seq_id)
                .bind(&session_id)
                .bind(event_turn_id.as_deref())
                .bind(event_kind)
                .bind(&event_json)
                .bind(event_created_at_ms)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "INSERT INTO ws_replay_log (seq_id, session_id, envelope_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(envelope_seq_id)
                .bind(Some(session_id.as_str()))
                .bind(&envelope_json)
                .bind(envelope_created_at_ms)
                .execute(&mut *tx)
                .await?;

                if update_last_output_at && assistant_text.is_some() {
                    sqlx::query(
                        "UPDATE sessions \
                         SET last_output_at_ms = CASE \
                           WHEN last_output_at_ms IS NULL OR last_output_at_ms < ?1 THEN ?1 \
                           ELSE last_output_at_ms END \
                         WHERE session_id = ?2",
                    )
                    .bind(updated_at)
                    .bind(&session_id)
                    .execute(&mut *tx)
                    .await?;
                }

                let updated_summary = match (clear_match.as_deref(), status_upd) {
                    (Some(match_tid), Some((next_status, next_error))) => {
                        let row: Option<SessionRow> = sqlx::query_as(
                            "UPDATE sessions \
                             SET last_acked_worker_seq = ?1, \
                                 active_turn_id = CASE WHEN active_turn_id = ?2 THEN NULL ELSE active_turn_id END, \
                                 status = ?3, last_error = ?4, updated_at_ms = ?5 \
                             WHERE session_id = ?6 \
                             RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                                       title, status, target_json, worktree_path, model_override, reasoning_effort, \
                                       permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                                       last_turn_started_at_ms, last_output_at_ms, harness_name, \
                                       harness_role, workflow_run_id, workflow_stage_id, last_error, \
                                       created_at_ms, updated_at_ms",
                        )
                        .bind(worker_seq_i64)
                        .bind(match_tid)
                        .bind(next_status)
                        .bind(next_error.as_deref())
                        .bind(updated_at)
                        .bind(&session_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                        row.map(TryInto::try_into).transpose()?
                    }
                    (Some(match_tid), None) => {
                        sqlx::query(
                            "UPDATE sessions \
                             SET last_acked_worker_seq = ?1, \
                                 active_turn_id = CASE WHEN active_turn_id = ?2 THEN NULL ELSE active_turn_id END, \
                                 updated_at_ms = ?3 \
                             WHERE session_id = ?4",
                        )
                        .bind(worker_seq_i64)
                        .bind(match_tid)
                        .bind(updated_at)
                        .bind(&session_id)
                        .execute(&mut *tx)
                        .await?;
                        None
                    }
                    (None, Some((next_status, next_error))) => {
                        let row: Option<SessionRow> = sqlx::query_as(
                            "UPDATE sessions \
                             SET last_acked_worker_seq = ?1, \
                                 status = ?2, last_error = ?3, updated_at_ms = ?4 \
                             WHERE session_id = ?5 \
                             RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                                       title, status, target_json, worktree_path, model_override, reasoning_effort, \
                                       permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                                       last_turn_started_at_ms, last_output_at_ms, harness_name, \
                                       harness_role, workflow_run_id, workflow_stage_id, last_error, \
                                       created_at_ms, updated_at_ms",
                        )
                        .bind(worker_seq_i64)
                        .bind(next_status)
                        .bind(next_error.as_deref())
                        .bind(updated_at)
                        .bind(&session_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                        row.map(TryInto::try_into).transpose()?
                    }
                    (None, None) => {
                        sqlx::query(
                            "UPDATE sessions \
                             SET last_acked_worker_seq = ?1, updated_at_ms = ?2 \
                             WHERE session_id = ?3",
                        )
                        .bind(worker_seq_i64)
                        .bind(updated_at)
                        .bind(&session_id)
                        .execute(&mut *tx)
                        .await?;
                        None
                    }
                };

                tx.commit().await?;
                Ok(FinalizeWorkerTurnOutcome {
                    inserted: true,
                    updated_summary,
                })
            }
        })
        .await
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
        let is_collapsed = i64::from(record.is_collapsed);
        let is_scratch_bool = record.is_scratch_workspace();
        let is_scratch = i64::from(is_scratch_bool);

        sqlx::query(
            "INSERT INTO workspaces \
             (workspace_id, name, root_path, is_git_repo, dock_layout_json, sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(&record.workspace_id)
        .bind(&record.name)
        .bind(&record.root_path)
        .bind(is_git_repo)
        .bind(&record.dock_layout_json)
        .bind(record.sort_order)
        .bind(is_collapsed)
        .bind(is_scratch)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        let mut persisted = record.clone();
        persisted.is_scratch = Some(is_scratch_bool);
        Ok(persisted)
    }

    /// `workspace_id` でワークスペースを取得する。
    pub async fn get_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let row: Option<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms \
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
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms \
             FROM workspaces WHERE root_path = ?1",
        )
        .bind(root_path)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// Scratch（ワークスペースなし）用の一時ワークスペースを取得する（作成日時昇順の先頭 1 件）。
    pub async fn get_scratch_workspace(&self) -> Result<Option<WorkspaceRecord>, StorageError> {
        let row: Option<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms \
             FROM workspaces WHERE is_scratch = 1 ORDER BY created_at_ms ASC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 登録済みワークスペース一覧を表示順・更新日時降順で返す。
    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StorageError> {
        let rows: Vec<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms \
             FROM workspaces ORDER BY sort_order ASC, updated_at_ms DESC, workspace_id ASC",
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

    /// 消失したワークスペースのルートパスを `new_root_path` へ単一トランザクションで再紐づけする。
    ///
    /// 配下のローカル実行セッションは `working_dir` を新ルート配下へ付け替え、
    /// 付け替え先が存在しない場合は新ルートへ戻す。非 Git 化または実体が消えた
    /// `worktree_path` は解除する。SSH リース先セッションは変更しない。
    ///
    /// 書込みロック中にファイルシステムへ触れないよう、ディレクトリの実在判定は呼び出し側が
    /// 事前に行い `existing_dirs` で渡す。照合キーは [`rebased_working_dir`] の付け替え候補と
    /// `worktree_path` の文字列そのもの。
    ///
    /// # 戻り値
    /// 更新後のワークスペースと、変更したセッションの一覧。
    ///
    /// # エラー
    /// - ワークスペースが存在しない場合は `StorageError::NotFound`
    /// - 別ワークスペースが `new_root_path` を登録済みの場合は `StorageError::Conflict`
    pub async fn rebind_workspace(
        &self,
        workspace_id: &str,
        new_root_path: &str,
        is_git_repo: bool,
        new_name: Option<&str>,
        existing_dirs: &HashSet<String>,
        updated_at_ms: u64,
    ) -> Result<(WorkspaceRecord, Vec<SessionSummary>), StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let mut tx = self.pool.begin().await?;

        let row: Option<WorkspaceRow> = sqlx::query_as(
            "SELECT workspace_id, name, root_path, is_git_repo, dock_layout_json, sort_order, is_collapsed, is_scratch, created_at_ms, updated_at_ms \
             FROM workspaces WHERE workspace_id = ?1",
        )
        .bind(workspace_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(StorageError::NotFound(format!(
                "workspace not found: {workspace_id}"
            )));
        };
        let mut workspace = WorkspaceRecord::try_from(row)?;

        let owner: Option<String> = sqlx::query_scalar(
            "SELECT workspace_id FROM workspaces WHERE root_path = ?1 AND workspace_id <> ?2",
        )
        .bind(new_root_path)
        .bind(workspace_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(owner) = owner {
            return Err(StorageError::Conflict(format!(
                "root_path is already registered by workspace {owner}"
            )));
        }

        let old_root = std::mem::replace(&mut workspace.root_path, new_root_path.to_owned());
        workspace.is_git_repo = is_git_repo;
        if let Some(name) = new_name {
            workspace.name = name.to_owned();
        }
        workspace.root_missing = None;
        workspace.updated_at_ms = updated_at_ms;

        sqlx::query(
            "UPDATE workspaces SET root_path = ?1, is_git_repo = ?2, name = ?3, updated_at_ms = ?4 \
             WHERE workspace_id = ?5",
        )
        .bind(&workspace.root_path)
        .bind(i64::from(is_git_repo))
        .bind(&workspace.name)
        .bind(updated_at)
        .bind(workspace_id)
        .execute(&mut *tx)
        .await?;

        let rows: Vec<SessionRow> = sqlx::query_as(
            "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                    title, status, target_json, worktree_path, model_override, reasoning_effort, \
                    permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                    last_turn_started_at_ms, last_output_at_ms, harness_name, \
                    harness_role, workflow_run_id, workflow_stage_id, last_error, \
                    created_at_ms, updated_at_ms \
             FROM sessions WHERE workspace_id = ?1",
        )
        .bind(workspace_id)
        .fetch_all(&mut *tx)
        .await?;

        let mut updated_sessions = Vec::new();
        for row in rows {
            let mut session = SessionSummary::try_from(row)?;
            let ExecutionTarget::Local { working_dir } = &session.target else {
                continue;
            };
            let stale_worktree = session
                .worktree_path
                .as_ref()
                .is_some_and(|path| !is_git_repo || !existing_dirs.contains(path));
            let candidate = rebased_working_dir(working_dir, &old_root, new_root_path);
            let next_dir = if !stale_worktree && existing_dirs.contains(&candidate) {
                candidate
            } else {
                new_root_path.to_owned()
            };
            if !stale_worktree && &next_dir == working_dir {
                continue;
            }
            if stale_worktree {
                session.worktree_path = None;
            }
            session.target = ExecutionTarget::Local {
                working_dir: next_dir,
            };
            session.updated_at_ms = updated_at_ms;

            sqlx::query(
                "UPDATE sessions SET target_json = ?1, worktree_path = ?2, updated_at_ms = ?3 \
                 WHERE session_id = ?4",
            )
            .bind(serde_json::to_string(&session.target)?)
            .bind(&session.worktree_path)
            .bind(updated_at)
            .bind(&session.session_id)
            .execute(&mut *tx)
            .await?;
            updated_sessions.push(session);
        }

        tx.commit().await?;
        Ok((workspace, updated_sessions))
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
        let completed_at_ms = summary
            .completed_at_ms
            .map(|ts| u64_to_i64(ts, "session.completed_at_ms"))
            .transpose()?;
        let last_turn_started_at_ms = summary
            .last_turn_started_at_ms
            .map(|ts| u64_to_i64(ts, "session.last_turn_started_at_ms"))
            .transpose()?;
        let last_output_at_ms = summary
            .last_output_at_ms
            .map(|ts| u64_to_i64(ts, "session.last_output_at_ms"))
            .transpose()?;
        let effective_parent_session_id =
            parent_session_id.or(summary.parent_session_id.as_deref());
        let effective_model_override = model_override.or(summary.model_override.as_deref());
        let validated_reasoning_effort =
            validate_reasoning_effort(summary.reasoning_effort.as_deref())?;
        let effective_permission_mode = summary.effective_permission_mode();

        sqlx::query(
            "INSERT INTO sessions \
             (session_id, workspace_id, driver_id, external_session_id, parent_session_id, title, \
              status, target_json, worktree_path, model_override, reasoning_effort, permission_mode, \
              project_id, sort_order, project_sort_order, completed_at_ms, last_turn_started_at_ms, \
              last_output_at_ms, harness_name, harness_role, workflow_run_id, workflow_stage_id, \
              last_error, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
                     ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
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
        .bind(&validated_reasoning_effort)
        .bind(effective_permission_mode.as_str())
        .bind(&summary.project_id)
        .bind(summary.sort_order)
        .bind(summary.project_sort_order)
        .bind(completed_at_ms)
        .bind(last_turn_started_at_ms)
        .bind(last_output_at_ms)
        .bind(&summary.harness_name)
        .bind(&summary.harness_role)
        .bind(&summary.workflow_run_id)
        .bind(&summary.workflow_stage_id)
        .bind(&summary.last_error)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        let mut persisted = summary.clone();
        persisted.target = target.clone();
        persisted.parent_session_id = effective_parent_session_id.map(str::to_owned);
        persisted.model_override = effective_model_override.map(str::to_owned);
        persisted.permission_mode = Some(effective_permission_mode);
        Ok(persisted)
    }

    /// セッションに紐づく内蔵ハーネス・ワークフロー属性を更新する。
    pub async fn update_session_harness_metadata(
        &self,
        session_id: &str,
        harness_name: Option<&str>,
        harness_role: Option<&str>,
        workflow_run_id: Option<&str>,
        workflow_stage_id: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let result = sqlx::query(
            "UPDATE sessions \
             SET harness_name = ?1, harness_role = ?2, workflow_run_id = ?3, \
                 workflow_stage_id = ?4, updated_at_ms = ?5 \
             WHERE session_id = ?6",
        )
        .bind(harness_name)
        .bind(harness_role)
        .bind(workflow_run_id)
        .bind(workflow_stage_id)
        .bind(updated_at)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// `session_id` でセッション概要を取得する。
    pub async fn get_session(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionSummary>, StorageError> {
        let row: Option<SessionRow> = sqlx::query_as(
            "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                    title, status, target_json, worktree_path, model_override, reasoning_effort, \
                    permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                    last_turn_started_at_ms, last_output_at_ms, harness_name, \
                    harness_role, workflow_run_id, workflow_stage_id, last_error, \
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

    /// セッション一覧を表示順・更新日時降順で取得する（`workspace_id` 指定時は絞り込み）。
    pub async fn list_sessions(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let rows: Vec<SessionRow> = match workspace_id {
            Some(ws_id) => {
                sqlx::query_as(
                    "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                            title, status, target_json, worktree_path, model_override, reasoning_effort, \
                            permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                            last_turn_started_at_ms, last_output_at_ms, harness_name, \
                            harness_role, workflow_run_id, workflow_stage_id, last_error, \
                            created_at_ms, updated_at_ms \
                     FROM sessions WHERE workspace_id = ?1 \
                     ORDER BY sort_order ASC, updated_at_ms DESC, session_id ASC",
                )
                .bind(ws_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                            title, status, target_json, worktree_path, model_override, reasoning_effort, \
                            permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                            last_turn_started_at_ms, last_output_at_ms, harness_name, \
                            harness_role, workflow_run_id, workflow_stage_id, last_error, \
                            created_at_ms, updated_at_ms \
                     FROM sessions \
                     ORDER BY sort_order ASC, updated_at_ms DESC, session_id ASC",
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

    /// セッションへデタッチワーカー ID をバインドまたは解除する。
    ///
    /// バインド（`Some(...)`）・解除（`None`）のいずれでも `last_acked_worker_seq` を `0` へリセットする。
    pub async fn bind_session_worker(
        &self,
        session_id: &str,
        worker_id: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let result = match worker_id {
            Some(wid) => {
                if wid.trim().is_empty() {
                    return Err(StorageError::InvalidData(
                        "worker_id must not be empty".to_owned(),
                    ));
                }
                sqlx::query(
                    "UPDATE sessions \
                     SET active_worker_id = ?1, last_acked_worker_seq = 0, updated_at_ms = ?2 \
                     WHERE session_id = ?3",
                )
                .bind(wid)
                .bind(updated_at)
                .bind(session_id)
                .execute(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "UPDATE sessions \
                     SET active_worker_id = NULL, last_acked_worker_seq = 0, updated_at_ms = ?1 \
                     WHERE session_id = ?2",
                )
                .bind(updated_at)
                .bind(session_id)
                .execute(&self.pool)
                .await?
            }
        };

        Ok(result.rows_affected() > 0)
    }

    /// セッションの現在実行中ターン ID を設定またはクリアする。
    pub async fn set_session_active_turn(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;

        let result = sqlx::query(
            "UPDATE sessions \
             SET active_turn_id = ?1, updated_at_ms = ?2 \
             WHERE session_id = ?3",
        )
        .bind(turn_id)
        .bind(updated_at)
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// セッションに紐づくワーカー再送カーソル `(active_worker_id, last_acked_worker_seq, active_turn_id)` を取得する。
    pub async fn get_session_worker_cursor(
        &self,
        session_id: &str,
    ) -> Result<Option<(Option<String>, u64, Option<String>)>, StorageError> {
        let row: Option<(Option<String>, i64, Option<String>)> = sqlx::query_as(
            "SELECT active_worker_id, last_acked_worker_seq, active_turn_id \
             FROM sessions WHERE session_id = ?1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some((active_worker_id, last_acked_i64, active_turn_id)) = row else {
            return Ok(None);
        };
        let last_acked_worker_seq = i64_to_u64(last_acked_i64, "sessions.last_acked_worker_seq")?;
        Ok(Some((
            active_worker_id,
            last_acked_worker_seq,
            active_turn_id,
        )))
    }

    /// 起動時に前回異常終了で `running` のまま残っていたセッションを `idle` へ安全にリカバリする。
    pub async fn recover_running_sessions_on_startup(
        &self,
        updated_at_ms: u64,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        self.recover_unattached_running_sessions_on_startup(updated_at_ms, &HashSet::new())
            .await
    }

    /// 起動時に再アタッチ済みのセッション（`exclude_session_ids`）を除外し、
    /// 未アタッチ孤児の `running` セッションのみを `idle` へ選択的にリカバリする。
    pub async fn recover_unattached_running_sessions_on_startup(
        &self,
        updated_at_ms: u64,
        exclude_session_ids: &HashSet<String>,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "updated_at_ms")?;
        let exclude_sessions_json = serde_json::to_string(exclude_session_ids)?;

        let mut rows: Vec<SessionRow> = sqlx::query_as(
            "UPDATE sessions \
             SET status = 'idle', last_error = ?1, active_worker_id = NULL, \
                 last_acked_worker_seq = 0, active_turn_id = NULL, updated_at_ms = ?2 \
             WHERE status = 'running' \
               AND session_id NOT IN (SELECT value FROM json_each(?3)) \
             RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                       title, status, target_json, worktree_path, model_override, reasoning_effort, \
                       permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                       last_turn_started_at_ms, last_output_at_ms, harness_name, \
                       harness_role, workflow_run_id, workflow_stage_id, last_error, \
                       created_at_ms, updated_at_ms",
        )
        .bind(RECOVERY_REASON)
        .bind(updated_at)
        .bind(exclude_sessions_json)
        .fetch_all(&self.pool)
        .await?;
        rows.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 起動フェーズ②用: 再アタッチ済みセッションを除外した上で、`status = 'running'` または
    /// `active_turn_id IS NOT NULL` のセッションを列挙し、未終了ターン ID の有無を判定する。
    pub async fn list_unattached_sessions_for_startup_recovery(
        &self,
        exclude_session_ids: &HashSet<String>,
    ) -> Result<Vec<StartupRecoveryCandidate>, StorageError> {
        let exclude_sessions_json = serde_json::to_string(exclude_session_ids)?;
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT session_id, active_turn_id \
             FROM sessions \
             WHERE (status = 'running' OR active_turn_id IS NOT NULL) \
               AND session_id NOT IN (SELECT value FROM json_each(?1)) \
             ORDER BY session_id ASC",
        )
        .bind(exclude_sessions_json)
        .fetch_all(&self.pool)
        .await?;

        let mut candidates = Vec::with_capacity(rows.len());
        for (session_id, active_turn_id) in rows {
            let unfinished_turn_id = if let Some(tid) = active_turn_id {
                let already_finished: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM session_events \
                     WHERE session_id = ?1 AND turn_id = ?2 AND event_kind = 'turn_finished' \
                     LIMIT 1",
                )
                .bind(&session_id)
                .bind(&tid)
                .fetch_optional(&self.pool)
                .await?;
                if already_finished.is_none() {
                    Some(tid)
                } else {
                    None
                }
            } else {
                let latest_turn: Option<String> = sqlx::query_scalar(
                    "SELECT turn_id FROM session_events \
                     WHERE session_id = ?1 AND turn_id IS NOT NULL \
                     ORDER BY seq_id DESC LIMIT 1",
                )
                .bind(&session_id)
                .fetch_optional(&self.pool)
                .await?;
                if let Some(tid) = latest_turn {
                    let already_finished: Option<i64> = sqlx::query_scalar(
                        "SELECT 1 FROM session_events \
                         WHERE session_id = ?1 AND turn_id = ?2 AND event_kind = 'turn_finished' \
                         LIMIT 1",
                    )
                    .bind(&session_id)
                    .bind(&tid)
                    .fetch_optional(&self.pool)
                    .await?;
                    if already_finished.is_none() {
                        Some(tid)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            candidates.push(StartupRecoveryCandidate {
                session_id,
                unfinished_turn_id,
            });
        }

        Ok(candidates)
    }

    /// 指定セッション・ターンのアシスタントメッセージが既に `session_messages` に存在するか確認する。
    pub async fn has_assistant_message_for_turn(
        &self,
        session_id: &str,
        turn_id: &str,
    ) -> Result<bool, StorageError> {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM session_messages \
             WHERE session_id = ?1 AND turn_id = ?2 AND role = 'assistant' \
             LIMIT 1",
        )
        .bind(session_id)
        .bind(turn_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    /// 起動フェーズ②用: 未終了ターンが残る未アタッチセッションに対し、単一 `BEGIN IMMEDIATE ... COMMIT`
    /// トランザクションで `TurnFinished(Error)`（`turn_seq_id`）、`SessionStatus::Error` 更新、および
    /// `SessionUpdated` 封筒（`updated_seq_id = turn_seq_id + 1`）を原子補完する。
    pub async fn recover_unfinished_turn_on_startup_atomic(
        &self,
        session_id: &str,
        turn_id: &str,
        turn_seq_id: u64,
        updated_seq_id: u64,
        recovery_ts: u64,
    ) -> Result<(WsServerEnvelope, WsServerEnvelope), StorageError> {
        if turn_seq_id == 0 || updated_seq_id != turn_seq_id.saturating_add(1) {
            return Err(StorageError::InvalidData(format!(
                "invalid startup recovery seq_ids: turn={turn_seq_id}, updated={updated_seq_id}"
            )));
        }

        let turn_event = NormalizedAgentEvent::TurnFinished {
            turn_id: turn_id.to_owned(),
            stop_reason: nexum_contracts::TurnStopReason::Error,
        };
        let turn_envelope = WsServerEnvelope {
            seq_id: turn_seq_id,
            timestamp_ms: recovery_ts,
            event: DaemonEvent::AgentEvent {
                session_id: session_id.to_owned(),
                event: turn_event.clone(),
            },
        };

        let turn_seq_i64 = u64_to_i64(turn_seq_id, "turn_seq_id")?;
        let updated_seq_i64 = u64_to_i64(updated_seq_id, "updated_seq_id")?;
        let ts_i64 = u64_to_i64(recovery_ts, "recovery_ts")?;
        let event_kind = turn_event.kind_name();
        let event_json = serde_json::to_string(&turn_event)?;
        let turn_envelope_json = serde_json::to_string(&turn_envelope)?;

        retry_sqlite_busy(|| {
            let pool = self.pool.clone();
            let session_id = session_id.to_owned();
            let turn_id = turn_id.to_owned();
            let event_json = event_json.clone();
            let turn_envelope = turn_envelope.clone();
            let turn_envelope_json = turn_envelope_json.clone();
            async move {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

                sqlx::query(
                    "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .bind(turn_seq_i64)
                .bind(&session_id)
                .bind(&turn_id)
                .bind(event_kind)
                .bind(&event_json)
                .bind(ts_i64)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "INSERT INTO ws_replay_log (seq_id, session_id, envelope_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(turn_seq_i64)
                .bind(Some(session_id.as_str()))
                .bind(&turn_envelope_json)
                .bind(ts_i64)
                .execute(&mut *tx)
                .await?;

                let row: Option<SessionRow> = sqlx::query_as(
                    "UPDATE sessions \
                     SET status = 'error', last_error = ?1, active_worker_id = NULL, \
                         last_acked_worker_seq = 0, active_turn_id = NULL, updated_at_ms = ?2 \
                     WHERE session_id = ?3 \
                     RETURNING session_id, workspace_id, driver_id, external_session_id, parent_session_id, \
                               title, status, target_json, worktree_path, model_override, reasoning_effort, \
                               permission_mode, project_id, sort_order, project_sort_order, completed_at_ms, \
                               last_turn_started_at_ms, last_output_at_ms, harness_name, \
                               harness_role, workflow_run_id, workflow_stage_id, last_error, \
                               created_at_ms, updated_at_ms",
                )
                .bind(RECOVERY_REASON)
                .bind(ts_i64)
                .bind(&session_id)
                .fetch_optional(&mut *tx)
                .await?;

                let Some(row) = row else {
                    let _ = tx.rollback().await;
                    return Err(StorageError::NotFound(format!(
                        "session not found: {session_id}"
                    )));
                };
                let summary: SessionSummary = row.try_into()?;
                let updated_envelope = WsServerEnvelope {
                    seq_id: updated_seq_id,
                    timestamp_ms: recovery_ts,
                    event: DaemonEvent::SessionUpdated {
                        session: Box::new(summary),
                    },
                };
                let updated_envelope_json = serde_json::to_string(&updated_envelope)?;

                sqlx::query(
                    "INSERT INTO ws_replay_log (seq_id, session_id, envelope_json, created_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(updated_seq_i64)
                .bind(Some(session_id.as_str()))
                .bind(&updated_envelope_json)
                .bind(ts_i64)
                .execute(&mut *tx)
                .await?;

                tx.commit().await?;
                Ok((turn_envelope, updated_envelope))
            }
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Session Events 取得
    // -------------------------------------------------------------------------

    /// セッションイベントを `seq_id` 昇順でページング取得する。
    ///
    /// `limit` は `1..=4000` にクランプされ、`limit + 1` 件取得して `has_more` を正確に返す。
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

    /// セッションイベントを `RawValue` のまま取得する（末尾ターン境界スナップ & 連続デルタ集約 & 累積バイト上限対応）。
    ///
    /// - `tail_items: Some(n)`（`n >= 1`）かつ `after_seq_id.is_none()` の場合、`event_json` を読まずに
    ///   対象範囲を降順走査して末尾から `n` アイテム（ユニーク `turn_id` + タイムライン通知）を含む
    ///   ターン先頭境界へ開始位置を合わせ、`older_item_count` と `oldest_seq_id` を算出する。
    /// - ページ返却時に連続する同種デルタ（同一 `turn_id` の `text_delta` / `thought_delta`、
    ///   同一 `(turn_id, call_id)` の `tool_call_output_delta`）を結合し、非デルタは `RawValue` のまま通過させる。
    /// - 1 ページあたりの累積 `event_json` バイト数が `max_bytes` を超える手前（最低 1 件は必ず含める）または
    ///   有界走査上限・`limit` 到達で停止し、未消費の元イベントが残っていれば `has_more = true` を返す。
    pub async fn list_session_events_raw(
        &self,
        session_id: &str,
        after_seq_id: Option<u64>,
        before_seq_id: Option<u64>,
        tail_items: Option<u32>,
        limit: u32,
        max_bytes: usize,
    ) -> Result<RawSessionEventsPage, StorageError> {
        self.list_session_events_raw_with_scan_limit(
            session_id,
            after_seq_id,
            before_seq_id,
            tail_items,
            limit,
            max_bytes,
            MAX_SESSION_EVENTS_RAW_SCAN_ROWS,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn list_session_events_raw_with_scan_limit(
        &self,
        session_id: &str,
        after_seq_id: Option<u64>,
        before_seq_id: Option<u64>,
        tail_items: Option<u32>,
        limit: u32,
        max_bytes: usize,
        max_raw_scan_rows: usize,
    ) -> Result<RawSessionEventsPage, StorageError> {
        let clamped_limit = limit.clamp(1, MAX_SESSION_EVENTS_LIMIT) as usize;
        let max_scan_rows = max_raw_scan_rows.max(1);
        let before_i64 = before_seq_id
            .map(|b| u64_to_i64(b, "before_seq_id"))
            .transpose()?;

        let mut start_seq_id_inclusive: Option<i64> = None;
        let mut older_item_count: Option<u64> = None;
        let mut oldest_seq_id: Option<u64> = None;

        if after_seq_id.is_none()
            && let Some(target_items) = tail_items.filter(|&n| n >= 1)
        {
            let target_items = target_items as usize;
            let meta_rows: Vec<SessionEventMetaRow> = match before_i64 {
                Some(before) => {
                    sqlx::query_as(
                        "SELECT seq_id, turn_id, event_kind \
                         FROM session_events \
                         WHERE session_id = ?1 AND seq_id < ?2 \
                         ORDER BY seq_id DESC",
                    )
                    .bind(session_id)
                    .bind(before)
                    .fetch_all(&self.pool)
                    .await?
                }
                None => {
                    sqlx::query_as(
                        "SELECT seq_id, turn_id, event_kind \
                         FROM session_events \
                         WHERE session_id = ?1 \
                         ORDER BY seq_id DESC",
                    )
                    .bind(session_id)
                    .fetch_all(&self.pool)
                    .await?
                }
            };

            if meta_rows.is_empty() {
                return Ok(RawSessionEventsPage {
                    events: Vec::new(),
                    has_more: false,
                    older_item_count: Some(0),
                    oldest_seq_id: None,
                });
            }

            let mut included_turns: HashSet<&str> = HashSet::new();
            let mut item_count: usize = 0;
            let mut boundary_idx: usize = 0;

            for (idx, row) in meta_rows.iter().enumerate() {
                if let Some(turn_id) = row.turn_id.as_deref() {
                    if included_turns.contains(turn_id) {
                        boundary_idx = idx;
                    } else if item_count < target_items {
                        included_turns.insert(turn_id);
                        item_count += 1;
                        boundary_idx = idx;
                    }
                } else if is_timeline_notice_kind(&row.event_kind) {
                    if item_count < target_items {
                        item_count += 1;
                        boundary_idx = idx;
                    }
                } else if item_count < target_items {
                    boundary_idx = idx;
                }
            }

            // 境界内に含まれた turn_id が過去側へ再出現していれば境界を引き下げ、
            // older と current の turn_id 集合が確実に互いに素になるまで閉じる。
            let mut scanned_up_to = 0usize;
            loop {
                for row in &meta_rows[scanned_up_to..=boundary_idx] {
                    if let Some(turn_id) = row.turn_id.as_deref() {
                        included_turns.insert(turn_id);
                    }
                }
                scanned_up_to = boundary_idx + 1;
                let mut extended = boundary_idx;
                for (idx, row) in meta_rows.iter().enumerate().skip(scanned_up_to) {
                    if let Some(turn_id) = row.turn_id.as_deref()
                        && included_turns.contains(turn_id)
                    {
                        extended = idx;
                    }
                }
                if extended == boundary_idx {
                    break;
                }
                boundary_idx = extended;
            }

            let mut older_turns: HashSet<&str> = HashSet::new();
            let mut older_items: u64 = 0;
            for row in meta_rows.iter().skip(boundary_idx + 1) {
                if let Some(turn_id) = row.turn_id.as_deref() {
                    if older_turns.insert(turn_id) {
                        older_items += 1;
                    }
                } else if is_timeline_notice_kind(&row.event_kind) {
                    older_items += 1;
                }
            }

            older_item_count = Some(older_items);
            if older_items == 0 {
                start_seq_id_inclusive = Some(0);
                let earliest_seq = meta_rows.last().expect("meta_rows is non-empty").seq_id;
                oldest_seq_id = Some(i64_to_u64(earliest_seq, "session_events.seq_id")?);
            } else {
                let boundary_seq = meta_rows[boundary_idx].seq_id;
                start_seq_id_inclusive = Some(boundary_seq);
                oldest_seq_id = Some(i64_to_u64(boundary_seq, "session_events.seq_id")?);
            }
        }

        let initial_after_i64 = match (start_seq_id_inclusive, after_seq_id) {
            (Some(_), _) => None,
            (None, Some(after)) => Some(u64_to_i64(after, "after_seq_id")?),
            (None, None) => None,
        };

        let mut events = Vec::with_capacity(clamped_limit.min(SESSION_EVENTS_RAW_BATCH_SIZE));
        let mut total_bytes: usize = 0;
        let mut pending: Option<PendingDeltaGroup> = None;
        let mut has_more = false;
        let mut scanned_rows: usize = 0;
        let mut batch_after_seq_id: Option<i64> = initial_after_i64;
        let mut use_inclusive_start = start_seq_id_inclusive;

        'scan: loop {
            let remaining_scan = max_scan_rows.saturating_sub(scanned_rows);
            if remaining_scan == 0 {
                break;
            }
            let batch_limit = remaining_scan.min(SESSION_EVENTS_RAW_BATCH_SIZE);
            let fetch_limit = i64::try_from(batch_limit.saturating_add(1))
                .map_err(|_| StorageError::InvalidData("batch fetch limit overflow".to_owned()))?;

            let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
                "SELECT seq_id, session_id, turn_id, event_kind, event_json, created_at_ms \
                 FROM session_events \
                 WHERE session_id = ",
            );
            qb.push_bind(session_id);
            if let Some(start) = use_inclusive_start.take() {
                qb.push(" AND seq_id >= ");
                qb.push_bind(start);
            } else if let Some(after) = batch_after_seq_id {
                qb.push(" AND seq_id > ");
                qb.push_bind(after);
            }
            if let Some(before) = before_i64 {
                qb.push(" AND seq_id < ");
                qb.push_bind(before);
            }
            qb.push(" ORDER BY seq_id ASC LIMIT ");
            qb.push_bind(fetch_limit);

            let mut rows: Vec<SessionEventRawRow> =
                qb.build_query_as().fetch_all(&self.pool).await?;
            let db_has_more_after_batch = rows.len() > batch_limit;
            if db_has_more_after_batch {
                rows.truncate(batch_limit);
            }
            if rows.is_empty() {
                break;
            }

            let last_batch_seq_id = rows.last().expect("rows is non-empty").seq_id;

            for row in rows {
                let row_seq_id = i64_to_u64(row.seq_id, "session_events.seq_id")?;
                let row_created_at_ms =
                    i64_to_u64(row.created_at_ms, "session_events.created_at_ms")?;

                if let Some(parsed_delta) = parse_delta_row(&row.event_kind, &row.event_json)? {
                    let (key, delta_text) = parsed_delta.into_key_and_delta(row.turn_id.clone());
                    let delta_json_len = json_string_inner_len(&delta_text)?;

                    if let Some(group) = pending.as_mut()
                        && group.key == key
                    {
                        let (projected_count, projected_bytes) =
                            group.projected_after_append(row_created_at_ms, delta_json_len);
                        if events.len().saturating_add(projected_count) <= clamped_limit
                            && total_bytes.saturating_add(projected_bytes) <= max_bytes
                        {
                            group.append(row_seq_id, row_created_at_ms, delta_text, delta_json_len);
                            scanned_rows += 1;
                            continue;
                        }
                        // 現在のグループへ取り込むと上限を超えるため、ここまでのグループを確定し本行は次ページへ残す。
                        has_more = true;
                        break 'scan;
                    }

                    // 別グループまたは新規グループ開始前に既存 pending を確定する。
                    if let Some(group) = pending.take() {
                        group.flush_into(&mut events, &mut total_bytes)?;
                    }

                    let event_bytes = row.event_json.len();
                    if events.len() >= clamped_limit
                        || (!events.is_empty()
                            && total_bytes.saturating_add(event_bytes) > max_bytes)
                    {
                        has_more = true;
                        break 'scan;
                    }

                    pending = Some(PendingDeltaGroup::new(
                        key,
                        row.session_id,
                        row_seq_id,
                        row_created_at_ms,
                        delta_text,
                        delta_json_len,
                        row.event_json,
                    )?);
                    scanned_rows += 1;
                } else {
                    if let Some(group) = pending.take() {
                        group.flush_into(&mut events, &mut total_bytes)?;
                    }

                    let event_bytes = row.event_json.len();
                    if events.len() >= clamped_limit
                        || (!events.is_empty()
                            && total_bytes.saturating_add(event_bytes) > max_bytes)
                    {
                        has_more = true;
                        break 'scan;
                    }

                    let raw_event = RawValue::from_string(row.event_json)?;
                    total_bytes = total_bytes.saturating_add(raw_event.get().len());
                    events.push(RawPersistedSessionEvent {
                        seq_id: row_seq_id,
                        session_id: row.session_id,
                        turn_id: row.turn_id,
                        event: raw_event,
                        created_at_ms: row_created_at_ms,
                    });
                    scanned_rows += 1;
                }
            }

            if !db_has_more_after_batch {
                break;
            }
            if scanned_rows >= max_scan_rows {
                has_more = true;
                break;
            }
            batch_after_seq_id = Some(last_batch_seq_id);
        }

        if let Some(group) = pending.take() {
            group.flush_into(&mut events, &mut total_bytes)?;
        }

        Ok(RawSessionEventsPage {
            events,
            has_more,
            older_item_count,
            oldest_seq_id,
        })
    }

    /// 指定ターンの `text_delta` イベントからテキスト片を `seq_id` 昇順で取得する（再アタッチ時の `assistant_buffers` 復元用）。
    pub async fn list_session_text_deltas_for_turn(
        &self,
        session_id: &str,
        turn_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let raw_events: Vec<String> = sqlx::query_scalar(
            "SELECT event_json \
             FROM session_events \
             WHERE session_id = ?1 AND turn_id = ?2 AND event_kind = 'text_delta' \
             ORDER BY seq_id ASC",
        )
        .bind(session_id)
        .bind(turn_id)
        .fetch_all(&self.pool)
        .await?;

        let mut deltas = Vec::with_capacity(raw_events.len());
        for raw in raw_events {
            let parsed: NormalizedAgentEvent = serde_json::from_str(&raw)?;
            if let NormalizedAgentEvent::TextDelta { delta, .. } = parsed {
                deltas.push(delta);
            }
        }
        Ok(deltas)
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

    // -------------------------------------------------------------------------
    // Attention Inbox CRUD・優先度ソート・原子解決・リカバリ
    // -------------------------------------------------------------------------

    /// 注意項目を新規作成する（`SecretInput` の平文要約は拒否）。
    pub async fn create_attention_item(
        &self,
        item: &AttentionItem,
    ) -> Result<AttentionItem, StorageError> {
        validate_secret_summary(item.kind, item.resolution_summary.as_deref())?;
        let created_at_ms = u64_to_i64(item.created_at_ms, "attention.created_at_ms")?;
        let resolved_at_ms = item
            .resolved_at_ms
            .map(|ts| u64_to_i64(ts, "attention.resolved_at_ms"))
            .transpose()?;
        let kind = attention_kind_to_str(item.kind);
        let status = attention_status_to_str(item.status);
        let options_json = serde_json::to_string(&item.options)?;
        let blocked_downstream_count = i64::from(item.blocked_downstream_count);

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        ensure_session_in_workspace(
            &mut tx,
            &item.session_id,
            &item.workspace_id,
            "attention.session_id",
        )
        .await?;

        sqlx::query(
            "INSERT INTO attention_items \
             (attention_id, workspace_id, session_id, turn_id, kind, status, title, \
              description, payload_json, options_json, blocked_downstream_count, \
              resolution_summary, created_at_ms, resolved_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .bind(&item.attention_id)
        .bind(&item.workspace_id)
        .bind(&item.session_id)
        .bind(&item.turn_id)
        .bind(kind)
        .bind(status)
        .bind(&item.title)
        .bind(&item.description)
        .bind(&item.payload_json)
        .bind(options_json)
        .bind(blocked_downstream_count)
        .bind(&item.resolution_summary)
        .bind(created_at_ms)
        .bind(resolved_at_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(item.clone())
    }

    /// `attention_id` で注意項目を取得する。
    pub async fn get_attention_item(
        &self,
        attention_id: &str,
    ) -> Result<Option<AttentionItem>, StorageError> {
        let row: Option<AttentionItemRow> = sqlx::query_as(
            "SELECT attention_id, workspace_id, session_id, turn_id, kind, status, title, \
                    description, payload_json, options_json, blocked_downstream_count, \
                    resolution_summary, created_at_ms, resolved_at_ms \
             FROM attention_items WHERE attention_id = ?1",
        )
        .bind(attention_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 注意項目を優先度順（`pending` 優先 → `blocked_downstream_count DESC` → `created_at_ms ASC` → `attention_id ASC`）で一覧取得する。
    ///
    /// `limit` は `0` 指定時に既定 500 件、それ以外は `1..=1000` にクランプする。
    pub async fn list_attention_items(
        &self,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
        status: Option<AttentionStatus>,
        limit: u32,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        let effective_limit = if limit == 0 {
            DEFAULT_ATTENTION_LIST_LIMIT
        } else {
            limit.clamp(1, MAX_ATTENTION_LIST_LIMIT)
        };

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT attention_id, workspace_id, session_id, turn_id, kind, status, title, \
                    description, payload_json, options_json, blocked_downstream_count, \
                    resolution_summary, created_at_ms, resolved_at_ms \
             FROM attention_items",
        );

        let mut has_where = false;
        if let Some(ws_id) = workspace_id {
            qb.push(" WHERE workspace_id = ");
            qb.push_bind(ws_id);
            has_where = true;
        }
        if let Some(sid) = session_id {
            qb.push(if has_where {
                " AND session_id = "
            } else {
                " WHERE session_id = "
            });
            qb.push_bind(sid);
            has_where = true;
        }
        if let Some(st) = status {
            qb.push(if has_where {
                " AND status = "
            } else {
                " WHERE status = "
            });
            qb.push_bind(attention_status_to_str(st));
        }

        qb.push(
            " ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END ASC, \
              blocked_downstream_count DESC, created_at_ms ASC, attention_id ASC \
              LIMIT ",
        );
        qb.push_bind(i64::from(effective_limit));

        let rows: Vec<AttentionItemRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 未解決（`pending`）の注意項目を原子的に解決・却下・期限切れへ遷移させる。
    ///
    /// - `new_status` が `Pending` の場合は `StorageError::InvalidData`
    /// - 対象が存在しない場合は `StorageError::NotFound`
    /// - `SecretInput` に許可外の要約が指定された場合は `StorageError::InvalidData`
    /// - 既に解決済みなど二重解決となった場合は `StorageError::Conflict`
    pub async fn resolve_attention_item(
        &self,
        attention_id: &str,
        new_status: AttentionStatus,
        resolution_summary: Option<&str>,
        resolved_at_ms: u64,
    ) -> Result<AttentionItem, StorageError> {
        if new_status == AttentionStatus::Pending {
            return Err(StorageError::InvalidData(
                "cannot resolve attention item to pending status".to_owned(),
            ));
        }
        let resolved_at = u64_to_i64(resolved_at_ms, "attention.resolved_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing_kind: Option<String> =
            sqlx::query_scalar("SELECT kind FROM attention_items WHERE attention_id = ?1")
                .bind(attention_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(raw_kind) = existing_kind else {
            return Err(StorageError::NotFound(format!(
                "attention item not found: {attention_id}"
            )));
        };

        validate_secret_summary(parse_attention_kind(&raw_kind)?, resolution_summary)?;

        let row: Option<AttentionItemRow> = sqlx::query_as(
            "UPDATE attention_items \
             SET status = ?1, resolution_summary = ?2, resolved_at_ms = ?3 \
             WHERE attention_id = ?4 AND status = 'pending' \
             RETURNING attention_id, workspace_id, session_id, turn_id, kind, status, title, \
                       description, payload_json, options_json, blocked_downstream_count, \
                       resolution_summary, created_at_ms, resolved_at_ms",
        )
        .bind(attention_status_to_str(new_status))
        .bind(resolution_summary)
        .bind(resolved_at)
        .bind(attention_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(updated_row) = row else {
            return Err(StorageError::Conflict(format!(
                "attention item is already resolved: {attention_id}"
            )));
        };

        tx.commit().await?;
        updated_row.try_into()
    }

    /// 指定セッションの未解決（`pending`）注意項目を一括で `expired` 化する。
    ///
    /// `include_persistent_tasks == false` の場合、非ブロッキング起票された `agent_task`
    /// （`payload_json` の `non_blocking == true`）はターン終了・停止後も受信箱に残すため除外する。
    /// `secret_input` 項目の `resolution_summary` は常に `"[redacted]"` とし平文混入を防ぐ。
    pub async fn expire_pending_attentions_for_session(
        &self,
        session_id: &str,
        resolved_at_ms: u64,
        summary: &str,
        include_persistent_tasks: bool,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        self.expire_pending_attentions_with_policy(
            session_id,
            resolved_at_ms,
            summary,
            include_persistent_tasks,
            false,
        )
        .await
    }

    /// 指定セッションの未解決（`pending`）注意項目をポリシー付きで一括 `expired` 化する。
    ///
    /// - `include_persistent_tasks == false` の場合、非ブロッキング `agent_task` を除外する。
    /// - `keep_reply_as_turn == true` の場合、次ターン返信型の `clarification_question`
    ///   （`payload_json.reply_as_turn == true`）を除外する。
    pub async fn expire_pending_attentions_with_policy(
        &self,
        session_id: &str,
        resolved_at_ms: u64,
        summary: &str,
        include_persistent_tasks: bool,
        keep_reply_as_turn: bool,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        self.expire_pending_attentions_with_policy_and_turn(
            session_id,
            resolved_at_ms,
            summary,
            include_persistent_tasks,
            keep_reply_as_turn,
            None,
            true,
        )
        .await
    }

    /// 指定セッションの未解決（`pending`）注意項目をポリシーおよび対象 `turn_id` 条件付きで `expired` 化する。
    ///
    /// - `target_turn_id == Some(tid)` かつ `include_unscoped_turn == false`: `turn_id = tid` のみ対象（旧ターン遅延終了時）。
    /// - `target_turn_id == Some(tid)` かつ `include_unscoped_turn == true`: `turn_id = tid OR turn_id IS NULL` を対象。
    /// - `target_turn_id == None`: 全ターン対象。
    #[allow(clippy::too_many_arguments)]
    pub async fn expire_pending_attentions_with_policy_and_turn(
        &self,
        session_id: &str,
        resolved_at_ms: u64,
        summary: &str,
        include_persistent_tasks: bool,
        keep_reply_as_turn: bool,
        target_turn_id: Option<&str>,
        include_unscoped_turn: bool,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        let resolved_at = u64_to_i64(resolved_at_ms, "attention.resolved_at_ms")?;
        let include_persistent: i64 = if include_persistent_tasks { 1 } else { 0 };
        let keep_reply: i64 = if keep_reply_as_turn { 1 } else { 0 };
        let include_unscoped: i64 = if include_unscoped_turn { 1 } else { 0 };

        let mut rows: Vec<AttentionItemRow> = sqlx::query_as(
            "UPDATE attention_items \
             SET status = 'expired', \
                 resolution_summary = CASE WHEN kind = 'secret_input' THEN '[redacted]' ELSE ?1 END, \
                 resolved_at_ms = ?2 \
             WHERE session_id = ?3 AND status = 'pending' \
               AND (?4 = 1 OR NOT ( \
                 kind = 'agent_task' \
                 AND payload_json IS NOT NULL \
                 AND json_valid(payload_json) \
                 AND COALESCE(json_extract(payload_json, '$.non_blocking'), 0) = 1 \
               )) \
               AND (?5 = 0 OR NOT ( \
                 kind = 'clarification_question' \
                 AND payload_json IS NOT NULL \
                 AND json_valid(payload_json) \
                 AND COALESCE(json_extract(payload_json, '$.reply_as_turn'), 0) = 1 \
               )) \
               AND (?6 IS NULL OR turn_id = ?6 OR (?7 = 1 AND turn_id IS NULL)) \
             RETURNING attention_id, workspace_id, session_id, turn_id, kind, status, title, \
                       description, payload_json, options_json, blocked_downstream_count, \
                       resolution_summary, created_at_ms, resolved_at_ms",
        )
        .bind(summary)
        .bind(resolved_at)
        .bind(session_id)
        .bind(include_persistent)
        .bind(keep_reply)
        .bind(target_turn_id)
        .bind(include_unscoped)
        .fetch_all(&self.pool)
        .await?;

        sort_attention_rows_by_priority(&mut rows);
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 起動時に残存したすべての未解決（`pending`）注意項目を `expired` へ一括リカバリする。
    ///
    /// `secret_input` 項目の `resolution_summary` は常に `"[redacted]"` とし平文混入を防ぐ。
    pub async fn recover_pending_attentions_on_startup(
        &self,
        resolved_at_ms: u64,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        self.recover_unattached_pending_attentions_on_startup(
            resolved_at_ms,
            &HashSet::new(),
            &HashSet::new(),
        )
        .await
    }

    /// 起動時に再アタッチ済みセッションおよび保護対象ワークフローゲート注意項目を除外し、
    /// 未アタッチ孤児の `pending` 注意項目のみを `expired` へ選択的にリカバリする。
    ///
    /// `secret_input` 項目の `resolution_summary` は常に `"[redacted]"` とし平文混入を防ぐ。
    pub async fn recover_unattached_pending_attentions_on_startup(
        &self,
        resolved_at_ms: u64,
        exclude_session_ids: &HashSet<String>,
        exclude_attention_ids: &HashSet<String>,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        let resolved_at = u64_to_i64(resolved_at_ms, "attention.resolved_at_ms")?;
        let exclude_sessions_json = serde_json::to_string(exclude_session_ids)?;
        let exclude_attentions_json = serde_json::to_string(exclude_attention_ids)?;

        let mut rows: Vec<AttentionItemRow> = sqlx::query_as(
            "UPDATE attention_items \
             SET status = 'expired', \
                 resolution_summary = CASE WHEN kind = 'secret_input' THEN '[redacted]' ELSE ?1 END, \
                 resolved_at_ms = ?2 \
             WHERE status = 'pending' \
               AND session_id NOT IN (SELECT value FROM json_each(?3)) \
               AND attention_id NOT IN (SELECT value FROM json_each(?4)) \
               AND NOT ( \
                 kind = 'agent_task' \
                 AND payload_json IS NOT NULL \
                 AND json_valid(payload_json) \
                 AND COALESCE(json_extract(payload_json, '$.non_blocking'), 0) = 1 \
               ) \
               AND NOT ( \
                 kind = 'clarification_question' \
                 AND payload_json IS NOT NULL \
                 AND json_valid(payload_json) \
                 AND COALESCE(json_extract(payload_json, '$.reply_as_turn'), 0) = 1 \
                 AND EXISTS ( \
                   SELECT 1 FROM sessions s \
                   WHERE s.session_id = attention_items.session_id \
                     AND s.status != 'stopped' \
                 ) \
               ) \
             RETURNING attention_id, workspace_id, session_id, turn_id, kind, status, title, \
                       description, payload_json, options_json, blocked_downstream_count, \
                       resolution_summary, created_at_ms, resolved_at_ms",
        )
        .bind(ATTENTION_RECOVERY_REASON)
        .bind(resolved_at)
        .bind(exclude_sessions_json)
        .bind(exclude_attentions_json)
        .fetch_all(&self.pool)
        .await?;
        sort_attention_rows_by_priority(&mut rows);
        rows.into_iter().map(TryInto::try_into).collect()
    }

    // -------------------------------------------------------------------------
    // 下流ブロック数算出（循環耐性 BFS）
    // -------------------------------------------------------------------------

    /// 親子セッション関係と `workflow_edges` を合成した有向グラフ上で、
    /// `root_session_id` から到達可能な下流ノード総数（自分自身を除く）を返す。
    pub async fn count_downstream_dependents(
        &self,
        workspace_id: &str,
        root_session_id: &str,
    ) -> Result<u32, StorageError> {
        let mut conn = self.pool.acquire().await?;
        let adjacency = build_workspace_adjacency_on_conn(&mut conn, workspace_id).await?;
        Ok(count_reachable_downstream(&adjacency, root_session_id))
    }

    /// ワークスペース内の全 `pending` 注意項目について `blocked_downstream_count` を再計算し、
    /// 値が変化した項目のみ更新して返す。
    pub async fn recompute_pending_blocked_counts(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<AttentionItem>, StorageError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let adjacency = build_workspace_adjacency_on_conn(&mut tx, workspace_id).await?;
        let pending_rows: Vec<AttentionItemRow> = sqlx::query_as(
            "SELECT attention_id, workspace_id, session_id, turn_id, kind, status, title, \
                    description, payload_json, options_json, blocked_downstream_count, \
                    resolution_summary, created_at_ms, resolved_at_ms \
             FROM attention_items \
             WHERE workspace_id = ?1 AND status = 'pending' \
             ORDER BY blocked_downstream_count DESC, created_at_ms ASC, attention_id ASC",
        )
        .bind(workspace_id)
        .fetch_all(&mut *tx)
        .await?;

        let mut changed = Vec::new();
        for row in pending_rows {
            let mut item: AttentionItem = row.try_into()?;
            let computed = count_reachable_downstream(&adjacency, &item.session_id);
            if computed != item.blocked_downstream_count {
                let result = sqlx::query(
                    "UPDATE attention_items \
                     SET blocked_downstream_count = ?1 \
                     WHERE attention_id = ?2 AND status = 'pending'",
                )
                .bind(i64::from(computed))
                .bind(&item.attention_id)
                .execute(&mut *tx)
                .await?;
                if result.rows_affected() > 0 {
                    item.blocked_downstream_count = computed;
                    changed.push(item);
                }
            }
        }
        tx.commit().await?;

        Ok(changed)
    }

    // -------------------------------------------------------------------------
    // Workflow Edges & Canvas Layouts
    // -------------------------------------------------------------------------

    /// ワークフローエッジを冪等に保存する（自己ループ・空 ID・別ワークスペース参照は `StorageError::InvalidData` で拒否）。
    pub async fn upsert_workflow_edge(
        &self,
        edge: &WorkflowEdge,
        source_session_id: Option<&str>,
        target_session_id: Option<&str>,
    ) -> Result<WorkflowEdge, StorageError> {
        if edge.edge_id.trim().is_empty()
            || edge.source_node_id.trim().is_empty()
            || edge.target_node_id.trim().is_empty()
        {
            return Err(StorageError::InvalidData(
                "workflow edge IDs must not be empty".to_owned(),
            ));
        }
        if edge.source_node_id == edge.target_node_id {
            return Err(StorageError::InvalidData(
                "workflow edge cannot be a self-loop".to_owned(),
            ));
        }

        let created_at_ms = u64_to_i64(edge.created_at_ms, "workflow_edge.created_at_ms")?;
        let edge_kind = workflow_edge_kind_to_str(edge.kind);

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(src_sid) = source_session_id {
            ensure_session_in_workspace(
                &mut tx,
                src_sid,
                &edge.workspace_id,
                "workflow_edge.source_session_id",
            )
            .await?;
        }
        if let Some(dst_sid) = target_session_id {
            ensure_session_in_workspace(
                &mut tx,
                dst_sid,
                &edge.workspace_id,
                "workflow_edge.target_session_id",
            )
            .await?;
        }

        let row: WorkflowEdgeRow = sqlx::query_as(
            "INSERT INTO workflow_edges \
             (edge_id, workspace_id, source_node_id, target_node_id, \
              source_session_id, target_session_id, edge_kind, label, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(workspace_id, source_node_id, target_node_id, edge_kind) DO UPDATE SET \
                 label = excluded.label, \
                 source_session_id = excluded.source_session_id, \
                 target_session_id = excluded.target_session_id \
             RETURNING edge_id, workspace_id, source_node_id, target_node_id, \
                       edge_kind, label, created_at_ms",
        )
        .bind(&edge.edge_id)
        .bind(&edge.workspace_id)
        .bind(&edge.source_node_id)
        .bind(&edge.target_node_id)
        .bind(source_session_id)
        .bind(target_session_id)
        .bind(edge_kind)
        .bind(&edge.label)
        .bind(created_at_ms)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        row.try_into()
    }

    /// 指定ワークスペースのワークフローエッジを作成日時昇順で取得する。
    pub async fn list_workflow_edges(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<WorkflowEdge>, StorageError> {
        let rows: Vec<WorkflowEdgeRow> = sqlx::query_as(
            "SELECT edge_id, workspace_id, source_node_id, target_node_id, \
                    edge_kind, label, created_at_ms \
             FROM workflow_edges \
             WHERE workspace_id = ?1 \
             ORDER BY created_at_ms ASC, edge_id ASC",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 指定ワークスペースの Canvas レイアウトを取得する。
    pub async fn get_canvas_layout(
        &self,
        workspace_id: &str,
    ) -> Result<Option<CanvasLayout>, StorageError> {
        let row: Option<CanvasLayoutRow> = sqlx::query_as(
            "SELECT workspace_id, positions_json, viewport_json, updated_at_ms \
             FROM canvas_layouts \
             WHERE workspace_id = ?1",
        )
        .bind(workspace_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// Canvas レイアウトを検証のうえで保存（upsert）する。
    ///
    /// - すべての座標とビューポートは有限数値であり、`zoom > 0.0` でなければならない。
    /// - `positions_json` と `viewport_json` の合計サイズが 1 MiB を超える場合は拒否する。
    pub async fn upsert_canvas_layout(
        &self,
        layout: &CanvasLayout,
    ) -> Result<CanvasLayout, StorageError> {
        validate_canvas_layout(layout)?;
        let positions_json = serde_json::to_string(&layout.positions)?;
        let viewport_json = layout
            .viewport
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let total_bytes = positions_json.len() + viewport_json.as_deref().map_or(0, str::len);
        if total_bytes > MAX_CANVAS_LAYOUT_BYTES {
            return Err(StorageError::InvalidData(format!(
                "canvas layout exceeds maximum size of {MAX_CANVAS_LAYOUT_BYTES} bytes (got {total_bytes})"
            )));
        }
        let updated_at_ms = u64_to_i64(layout.updated_at_ms, "canvas_layout.updated_at_ms")?;

        sqlx::query(
            "INSERT INTO canvas_layouts (workspace_id, positions_json, viewport_json, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(workspace_id) DO UPDATE SET \
                 positions_json = excluded.positions_json, \
                 viewport_json = excluded.viewport_json, \
                 updated_at_ms = excluded.updated_at_ms",
        )
        .bind(&layout.workspace_id)
        .bind(positions_json)
        .bind(viewport_json)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(layout.clone())
    }

    // -------------------------------------------------------------------------
    // Workflow Runs & Stage Runs (M3-2)
    // -------------------------------------------------------------------------

    /// 単一トランザクションで `workflow_runs` と全 `workflow_stage_runs` を原子的に作成する。
    pub async fn create_workflow_run_with_stages(
        &self,
        run: &WorkflowRunDetail,
        dag_snapshot_json: &str,
    ) -> Result<WorkflowRunDetail, StorageError> {
        if run.workflow_run_id.trim().is_empty()
            || run.workspace_id.trim().is_empty()
            || run.harness_name.trim().is_empty()
            || run.workflow_id.trim().is_empty()
        {
            return Err(StorageError::InvalidData(
                "workflow run identifiers must not be empty".to_owned(),
            ));
        }

        let created_at_ms = u64_to_i64(run.created_at_ms, "workflow_run.created_at_ms")?;
        let updated_at_ms = u64_to_i64(run.updated_at_ms, "workflow_run.updated_at_ms")?;
        let finished_at_ms = run
            .finished_at_ms
            .map(|ts| u64_to_i64(ts, "workflow_run.finished_at_ms"))
            .transpose()?;
        let status = workflow_run_status_to_str(run.status);

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        sqlx::query(
            "INSERT INTO workflow_runs \
             (workflow_run_id, workspace_id, harness_name, workflow_id, display_name, \
              goal_prompt, status, dag_snapshot_json, last_error, created_at_ms, updated_at_ms, \
              finished_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )
        .bind(&run.workflow_run_id)
        .bind(&run.workspace_id)
        .bind(&run.harness_name)
        .bind(&run.workflow_id)
        .bind(&run.display_name)
        .bind(&run.goal_prompt)
        .bind(status)
        .bind(dag_snapshot_json)
        .bind(&run.last_error)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .bind(finished_at_ms)
        .execute(&mut *tx)
        .await?;

        for stage in &run.stages {
            if stage.stage_id.trim().is_empty() {
                return Err(StorageError::InvalidData(
                    "workflow stage_id must not be empty".to_owned(),
                ));
            }
            if let Some(sid) = stage.session_id.as_deref() {
                ensure_session_in_workspace(
                    &mut tx,
                    sid,
                    &run.workspace_id,
                    "workflow_stage_runs.session_id",
                )
                .await?;
            }
            let depends_on_json = serde_json::to_string(&stage.depends_on)?;
            let started_at_ms = stage
                .started_at_ms
                .map(|ts| u64_to_i64(ts, "workflow_stage.started_at_ms"))
                .transpose()?;
            let stage_finished_at_ms = stage
                .finished_at_ms
                .map(|ts| u64_to_i64(ts, "workflow_stage.finished_at_ms"))
                .transpose()?;
            let stage_updated_at_ms =
                u64_to_i64(stage.updated_at_ms, "workflow_stage.updated_at_ms")?;

            sqlx::query(
                "INSERT INTO workflow_stage_runs \
                 (workflow_run_id, stage_id, display_name, stage_kind, driver_id, harness_name, \
                  role, status, depends_on_json, session_id, worktree_path, active_attention_id, \
                  output_summary, last_error, started_at_ms, finished_at_ms, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            )
            .bind(&run.workflow_run_id)
            .bind(&stage.stage_id)
            .bind(&stage.display_name)
            .bind(workflow_stage_kind_to_str(stage.stage_kind))
            .bind(&stage.driver_id)
            .bind(&stage.harness_name)
            .bind(&stage.role)
            .bind(workflow_stage_run_status_to_str(stage.status))
            .bind(depends_on_json)
            .bind(&stage.session_id)
            .bind(&stage.worktree_path)
            .bind(&stage.active_attention_id)
            .bind(&stage.output_summary)
            .bind(&stage.last_error)
            .bind(started_at_ms)
            .bind(stage_finished_at_ms)
            .bind(stage_updated_at_ms)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(run.clone())
    }

    /// `workflow_run_id` でワークフロー実行詳細（全ステージ含む）を取得する。
    pub async fn get_workflow_run_detail(
        &self,
        workflow_run_id: &str,
    ) -> Result<Option<WorkflowRunDetail>, StorageError> {
        let row: Option<WorkflowRunRow> = sqlx::query_as(
            "SELECT workflow_run_id, workspace_id, harness_name, workflow_id, display_name, \
                    goal_prompt, status, last_error, created_at_ms, updated_at_ms, finished_at_ms \
             FROM workflow_runs \
             WHERE workflow_run_id = ?1",
        )
        .bind(workflow_run_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(run_row) = row else {
            return Ok(None);
        };

        let stage_rows: Vec<WorkflowStageRunRow> = sqlx::query_as(
            "SELECT workflow_run_id, stage_id, display_name, stage_kind, driver_id, harness_name, \
                    role, status, depends_on_json, session_id, worktree_path, active_attention_id, \
                    output_summary, last_error, started_at_ms, finished_at_ms, updated_at_ms \
             FROM workflow_stage_runs \
             WHERE workflow_run_id = ?1 \
             ORDER BY rowid ASC",
        )
        .bind(workflow_run_id)
        .fetch_all(&self.pool)
        .await?;

        let stages = stage_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        run_row.into_detail(stages).map(Some)
    }

    /// 指定ワークスペースのワークフロー実行一覧を更新日時降順で取得する。
    ///
    /// `limit` が `0` の場合は既定 100 件、それ以外は `1..=500` にクランプする。
    pub async fn list_workflow_runs(
        &self,
        workspace_id: &str,
        limit: u32,
    ) -> Result<Vec<WorkflowRunDetail>, StorageError> {
        let effective_limit = if limit == 0 {
            DEFAULT_WORKFLOW_LIST_LIMIT
        } else {
            limit.clamp(1, MAX_WORKFLOW_LIST_LIMIT)
        };

        let run_rows: Vec<WorkflowRunRow> = sqlx::query_as(
            "SELECT workflow_run_id, workspace_id, harness_name, workflow_id, display_name, \
                    goal_prompt, status, last_error, created_at_ms, updated_at_ms, finished_at_ms \
             FROM workflow_runs \
             WHERE workspace_id = ?1 \
             ORDER BY updated_at_ms DESC, workflow_run_id ASC \
             LIMIT ?2",
        )
        .bind(workspace_id)
        .bind(i64::from(effective_limit))
        .fetch_all(&self.pool)
        .await?;

        if run_rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT workflow_run_id, stage_id, display_name, stage_kind, driver_id, harness_name, \
                    role, status, depends_on_json, session_id, worktree_path, active_attention_id, \
                    output_summary, last_error, started_at_ms, finished_at_ms, updated_at_ms \
             FROM workflow_stage_runs \
             WHERE workflow_run_id IN (",
        );
        let mut separated = qb.separated(", ");
        for run in &run_rows {
            separated.push_bind(&run.workflow_run_id);
        }
        separated.push_unseparated(") ORDER BY rowid ASC");

        let stage_rows: Vec<WorkflowStageRunRow> =
            qb.build_query_as().fetch_all(&self.pool).await?;

        let mut stages_by_run: HashMap<String, Vec<WorkflowStageRunSummary>> = HashMap::new();
        for stage_row in stage_rows {
            let run_id = stage_row.workflow_run_id.clone();
            let summary: WorkflowStageRunSummary = stage_row.try_into()?;
            stages_by_run.entry(run_id).or_default().push(summary);
        }

        run_rows
            .into_iter()
            .map(|row| {
                let stages = stages_by_run
                    .remove(&row.workflow_run_id)
                    .unwrap_or_default();
                row.into_detail(stages)
            })
            .collect()
    }

    /// ステージの実行状態と付随メタデータを部分更新し、親 `workflow_runs.updated_at_ms` も逆行しないよう同一トランザクションで更新する。
    pub async fn update_workflow_stage_status(
        &self,
        workflow_run_id: &str,
        stage_id: &str,
        update: WorkflowStageStatusUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let updated_at_ms = u64_to_i64(update.updated_at_ms, "workflow_stage.updated_at_ms")?;
        let started_at_ms = match update.started_at_ms {
            Some(Some(ts)) => Some(Some(u64_to_i64(ts, "workflow_stage.started_at_ms")?)),
            Some(None) => Some(None),
            None => None,
        };
        let finished_at_ms = match update.finished_at_ms {
            Some(Some(ts)) => Some(Some(u64_to_i64(ts, "workflow_stage.finished_at_ms")?)),
            Some(None) => Some(None),
            None => None,
        };

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        if let Some(Some(sid)) = update.session_id {
            let workspace_id: Option<String> = sqlx::query_scalar(
                "SELECT workspace_id FROM workflow_runs WHERE workflow_run_id = ?1",
            )
            .bind(workflow_run_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(ws_id) = workspace_id {
                ensure_session_in_workspace(&mut tx, sid, &ws_id, "workflow_stage_runs.session_id")
                    .await?;
            }
        }

        let mut qb = QueryBuilder::<Sqlite>::new("UPDATE workflow_stage_runs SET status = ");
        qb.push_bind(workflow_stage_run_status_to_str(update.status));
        if let Some(session_id) = update.session_id {
            qb.push(", session_id = ");
            qb.push_bind(session_id);
        }
        if let Some(worktree_path) = update.worktree_path {
            qb.push(", worktree_path = ");
            qb.push_bind(worktree_path);
        }
        if let Some(active_attention_id) = update.active_attention_id {
            qb.push(", active_attention_id = ");
            qb.push_bind(active_attention_id);
        }
        if let Some(output_summary) = update.output_summary {
            qb.push(", output_summary = ");
            qb.push_bind(output_summary);
        }
        if let Some(last_error) = update.last_error {
            qb.push(", last_error = ");
            qb.push_bind(last_error);
        }
        if let Some(started_at) = started_at_ms {
            qb.push(", started_at_ms = ");
            qb.push_bind(started_at);
        }
        if let Some(finished_at) = finished_at_ms {
            qb.push(", finished_at_ms = ");
            qb.push_bind(finished_at);
        }
        qb.push(", updated_at_ms = ");
        qb.push_bind(updated_at_ms);
        qb.push(" WHERE workflow_run_id = ");
        qb.push_bind(workflow_run_id);
        qb.push(" AND stage_id = ");
        qb.push_bind(stage_id);

        let result = qb.build().execute(&mut *tx).await?;

        let updated = result.rows_affected() > 0;
        if updated {
            sqlx::query(
                "UPDATE workflow_runs \
                 SET updated_at_ms = MAX(updated_at_ms, ?1) \
                 WHERE workflow_run_id = ?2",
            )
            .bind(updated_at_ms)
            .bind(workflow_run_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(updated)
    }

    /// ワークフロー実行本体のステータス・エラー・終了日時を更新する。
    pub async fn update_workflow_run_status(
        &self,
        workflow_run_id: &str,
        status: WorkflowRunStatus,
        last_error: Option<&str>,
        updated_at_ms: u64,
        finished_at_ms: Option<u64>,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "workflow_run.updated_at_ms")?;
        let finished_at = finished_at_ms
            .map(|ts| u64_to_i64(ts, "workflow_run.finished_at_ms"))
            .transpose()?;

        let result = sqlx::query(
            "UPDATE workflow_runs \
             SET status = ?1, last_error = ?2, updated_at_ms = ?3, finished_at_ms = ?4 \
             WHERE workflow_run_id = ?5",
        )
        .bind(workflow_run_status_to_str(status))
        .bind(last_error)
        .bind(updated_at)
        .bind(finished_at)
        .bind(workflow_run_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// 起動時に前回異常終了で `running` / `waiting_gate` のまま残ったワークフローを安全に復旧する。
    ///
    /// - 対象ランを `failed` へ遷移させ、`running` / `waiting_gate` ステージを `failed`、
    ///   `pending` ステージを `cancelled` へ更新する。
    /// - 既に `completed` / `failed` / `cancelled` のランおよび完了済みステージには触れない。
    pub async fn recover_running_workflows_on_startup(
        &self,
        now_ms: u64,
        reason: &str,
    ) -> Result<u64, StorageError> {
        let now = u64_to_i64(now_ms, "workflow_recovery.now_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let run_ids: Vec<String> = sqlx::query_scalar(
            "UPDATE workflow_runs \
             SET status = 'failed', last_error = ?1, updated_at_ms = ?2, \
                 finished_at_ms = COALESCE(finished_at_ms, ?2) \
             WHERE status IN ('running', 'waiting_gate') \
             RETURNING workflow_run_id",
        )
        .bind(reason)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;

        if run_ids.is_empty() {
            tx.commit().await?;
            return Ok(0);
        }

        for chunk in run_ids.chunks(500) {
            let mut fail_qb = QueryBuilder::<Sqlite>::new(
                "UPDATE workflow_stage_runs \
                 SET status = 'failed', last_error = ",
            );
            fail_qb.push_bind(reason);
            fail_qb.push(", active_attention_id = NULL, updated_at_ms = ");
            fail_qb.push_bind(now);
            fail_qb.push(", finished_at_ms = COALESCE(finished_at_ms, ");
            fail_qb.push_bind(now);
            fail_qb.push(") WHERE status IN ('running', 'waiting_gate') AND workflow_run_id IN (");
            let mut sep = fail_qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            sep.push_unseparated(")");
            fail_qb.build().execute(&mut *tx).await?;

            let mut cancel_qb = QueryBuilder::<Sqlite>::new(
                "UPDATE workflow_stage_runs \
                 SET status = 'cancelled', active_attention_id = NULL, updated_at_ms = ",
            );
            cancel_qb.push_bind(now);
            cancel_qb.push(", finished_at_ms = COALESCE(finished_at_ms, ");
            cancel_qb.push_bind(now);
            cancel_qb.push(") WHERE status = 'pending' AND workflow_run_id IN (");
            let mut sep = cancel_qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            sep.push_unseparated(")");
            cancel_qb.build().execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(run_ids.len() as u64)
    }

    // -------------------------------------------------------------------------
    // Session Compactions (M3-2)
    // -------------------------------------------------------------------------

    /// セッションコンパクション履歴レコードを保存する。
    pub async fn insert_session_compaction(
        &self,
        record: &SessionCompactionRecord,
    ) -> Result<(), StorageError> {
        if record.compaction_id.trim().is_empty() || record.session_id.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "compaction_id and session_id must not be empty".to_owned(),
            ));
        }

        let tokens_before = u64_to_i64(record.tokens_before, "compaction.tokens_before")?;
        let tokens_after = u64_to_i64(record.tokens_after, "compaction.tokens_after")?;
        let evicted_messages_count = i64::from(record.evicted_messages_count);
        let pinned_files_json = serde_json::to_string(&record.pinned_files)?;
        let scratch_files_json = serde_json::to_string(&record.scratch_files)?;
        let seq_id = u64_to_i64(record.seq_id, "compaction.seq_id")?;
        let created_at_ms = u64_to_i64(record.created_at_ms, "compaction.created_at_ms")?;

        sqlx::query(
            "INSERT INTO session_compactions \
             (compaction_id, session_id, turn_id, trigger_kind, strategy, compactor_model, \
              tokens_before, tokens_after, evicted_messages_count, pinned_files_json, \
              scratch_files_json, summary_text, seq_id, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .bind(&record.compaction_id)
        .bind(&record.session_id)
        .bind(&record.turn_id)
        .bind(compaction_trigger_kind_to_str(record.trigger_kind))
        .bind(compaction_strategy_to_str(record.strategy))
        .bind(&record.compactor_model)
        .bind(tokens_before)
        .bind(tokens_after)
        .bind(evicted_messages_count)
        .bind(pinned_files_json)
        .bind(scratch_files_json)
        .bind(&record.summary_text)
        .bind(seq_id)
        .bind(created_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// 指定セッションのコンパクション履歴を作成日時昇順で取得する。
    pub async fn list_session_compactions(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionCompactionRecord>, StorageError> {
        let rows: Vec<SessionCompactionRow> = sqlx::query_as(
            "SELECT compaction_id, session_id, turn_id, trigger_kind, strategy, compactor_model, \
                    tokens_before, tokens_after, evicted_messages_count, pinned_files_json, \
                    scratch_files_json, summary_text, seq_id, created_at_ms \
             FROM session_compactions \
             WHERE session_id = ?1 \
             ORDER BY created_at_ms ASC, seq_id ASC, compaction_id ASC",
        )
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    // -------------------------------------------------------------------------
    // Provider Key Registry (M3-2: 公開メタデータのみ・秘密値は一切保持しない)
    // -------------------------------------------------------------------------

    /// プロバイダキー台帳に `provider_id` と更新日時を upsert する（秘密値は受け取らない）。
    pub async fn upsert_provider_key_registry(
        &self,
        provider_id: &str,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        nexum_core::secrets::validate_provider_id(provider_id)
            .map_err(|err| StorageError::InvalidData(err.to_string()))?;
        let updated_at = u64_to_i64(updated_at_ms, "provider_key_registry.updated_at_ms")?;

        sqlx::query(
            "INSERT INTO provider_key_registry (provider_id, updated_at_ms) \
             VALUES (?1, ?2) \
             ON CONFLICT(provider_id) DO UPDATE SET updated_at_ms = excluded.updated_at_ms",
        )
        .bind(provider_id)
        .bind(updated_at)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// プロバイダキー台帳から `provider_id` を削除する。
    pub async fn delete_provider_key_registry(
        &self,
        provider_id: &str,
    ) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM provider_key_registry WHERE provider_id = ?1")
            .bind(provider_id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }

    /// 登録済みプロバイダキー台帳を `provider_id` 昇順で返す。
    pub async fn list_provider_key_registry(&self) -> Result<Vec<(String, u64)>, StorageError> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT provider_id, updated_at_ms \
             FROM provider_key_registry \
             ORDER BY provider_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|(provider_id, ts)| {
                let updated_at_ms = i64_to_u64(ts, "provider_key_registry.updated_at_ms")?;
                Ok((provider_id, updated_at_ms))
            })
            .collect()
    }
}

// -----------------------------------------------------------------------------
// 内部行マッピング型・変換ヘルパー
// -----------------------------------------------------------------------------

#[derive(FromRow)]
pub(crate) struct WorkspaceRow {
    workspace_id: String,
    name: String,
    root_path: String,
    is_git_repo: i64,
    dock_layout_json: Option<String>,
    sort_order: i64,
    is_collapsed: i64,
    is_scratch: i64,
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
            sort_order: row.sort_order,
            is_collapsed: row.is_collapsed != 0,
            is_scratch: Some(row.is_scratch != 0),
            root_missing: None,
            created_at_ms: i64_to_u64(row.created_at_ms, "workspaces.created_at_ms")?,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "workspaces.updated_at_ms")?,
        })
    }
}

#[derive(FromRow)]
pub(crate) struct SessionRow {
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
    reasoning_effort: Option<String>,
    permission_mode: String,
    project_id: Option<String>,
    sort_order: i64,
    project_sort_order: i64,
    completed_at_ms: Option<i64>,
    last_turn_started_at_ms: Option<i64>,
    last_output_at_ms: Option<i64>,
    harness_name: Option<String>,
    harness_role: Option<String>,
    workflow_run_id: Option<String>,
    workflow_stage_id: Option<String>,
    last_error: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<SessionRow> for SessionSummary {
    type Error = StorageError;

    fn try_from(row: SessionRow) -> Result<Self, Self::Error> {
        let status = parse_session_status(&row.status)?;
        let target: ExecutionTarget = serde_json::from_str(&row.target_json)?;
        let permission_mode = PermissionMode::from_db_str(&row.permission_mode);
        let completed_at_ms = row
            .completed_at_ms
            .map(|ts| i64_to_u64(ts, "sessions.completed_at_ms"))
            .transpose()?;
        let last_turn_started_at_ms = row
            .last_turn_started_at_ms
            .map(|ts| i64_to_u64(ts, "sessions.last_turn_started_at_ms"))
            .transpose()?;
        let last_output_at_ms = row
            .last_output_at_ms
            .map(|ts| i64_to_u64(ts, "sessions.last_output_at_ms"))
            .transpose()?;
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
            reasoning_effort: row.reasoning_effort,
            permission_mode: Some(permission_mode),
            project_id: row.project_id,
            sort_order: row.sort_order,
            project_sort_order: row.project_sort_order,
            completed_at_ms,
            last_turn_started_at_ms,
            last_output_at_ms,
            harness_name: row.harness_name,
            harness_role: row.harness_role,
            workflow_run_id: row.workflow_run_id,
            workflow_stage_id: row.workflow_stage_id,
            last_error: row.last_error,
            created_at_ms: i64_to_u64(row.created_at_ms, "sessions.created_at_ms")?,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "sessions.updated_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct SessionEventMetaRow {
    seq_id: i64,
    turn_id: Option<String>,
    event_kind: String,
}

#[derive(FromRow)]
struct SessionEventRawRow {
    seq_id: i64,
    session_id: String,
    turn_id: Option<String>,
    event_kind: String,
    event_json: String,
    created_at_ms: i64,
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_string_inner_len(s: &str) -> Result<usize, StorageError> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, s)?;
    Ok(counter.0.saturating_sub(2))
}

#[derive(Deserialize)]
struct TextOrThoughtDeltaPayload {
    turn_id: String,
    delta: String,
}

#[derive(Deserialize)]
struct ToolCallOutputDeltaPayload {
    turn_id: String,
    call_id: String,
    delta: String,
}

#[derive(Serialize)]
struct SerializedTextOrThoughtDelta<'a> {
    kind: &'static str,
    turn_id: &'a str,
    delta: &'a str,
}

#[derive(Serialize)]
struct SerializedToolCallOutputDelta<'a> {
    kind: &'static str,
    turn_id: &'a str,
    call_id: &'a str,
    delta: &'a str,
}

enum ParsedDelta {
    Text {
        turn_id: String,
        delta: String,
    },
    Thought {
        turn_id: String,
        delta: String,
    },
    ToolCallOutput {
        turn_id: String,
        call_id: String,
        delta: String,
    },
}

impl ParsedDelta {
    fn into_key_and_delta(self, row_turn_id: Option<String>) -> (DeltaGroupKey, String) {
        match self {
            Self::Text { turn_id, delta } => (
                DeltaGroupKey::Text {
                    turn_id,
                    row_turn_id,
                },
                delta,
            ),
            Self::Thought { turn_id, delta } => (
                DeltaGroupKey::Thought {
                    turn_id,
                    row_turn_id,
                },
                delta,
            ),
            Self::ToolCallOutput {
                turn_id,
                call_id,
                delta,
            } => (
                DeltaGroupKey::ToolCallOutput {
                    turn_id,
                    call_id,
                    row_turn_id,
                },
                delta,
            ),
        }
    }
}

fn parse_delta_row(
    event_kind: &str,
    event_json: &str,
) -> Result<Option<ParsedDelta>, StorageError> {
    match event_kind {
        "text_delta" => {
            let payload: TextOrThoughtDeltaPayload = serde_json::from_str(event_json)?;
            Ok(Some(ParsedDelta::Text {
                turn_id: payload.turn_id,
                delta: payload.delta,
            }))
        }
        "thought_delta" => {
            let payload: TextOrThoughtDeltaPayload = serde_json::from_str(event_json)?;
            Ok(Some(ParsedDelta::Thought {
                turn_id: payload.turn_id,
                delta: payload.delta,
            }))
        }
        "tool_call_output_delta" => {
            let payload: ToolCallOutputDeltaPayload = serde_json::from_str(event_json)?;
            Ok(Some(ParsedDelta::ToolCallOutput {
                turn_id: payload.turn_id,
                call_id: payload.call_id,
                delta: payload.delta,
            }))
        }
        _ => Ok(None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeltaGroupKey {
    Text {
        turn_id: String,
        row_turn_id: Option<String>,
    },
    Thought {
        turn_id: String,
        row_turn_id: Option<String>,
    },
    ToolCallOutput {
        turn_id: String,
        call_id: String,
        row_turn_id: Option<String>,
    },
}

impl DeltaGroupKey {
    fn row_turn_id(&self) -> Option<String> {
        match self {
            Self::Text { row_turn_id, .. }
            | Self::Thought { row_turn_id, .. }
            | Self::ToolCallOutput { row_turn_id, .. } => row_turn_id.clone(),
        }
    }

    fn envelope_overhead(&self) -> Result<usize, StorageError> {
        let mut counter = ByteCounter(0);
        match self {
            Self::Text { turn_id, .. } => {
                serde_json::to_writer(
                    &mut counter,
                    &SerializedTextOrThoughtDelta {
                        kind: "text_delta",
                        turn_id,
                        delta: "",
                    },
                )?;
            }
            Self::Thought { turn_id, .. } => {
                serde_json::to_writer(
                    &mut counter,
                    &SerializedTextOrThoughtDelta {
                        kind: "thought_delta",
                        turn_id,
                        delta: "",
                    },
                )?;
            }
            Self::ToolCallOutput {
                turn_id, call_id, ..
            } => {
                serde_json::to_writer(
                    &mut counter,
                    &SerializedToolCallOutputDelta {
                        kind: "tool_call_output_delta",
                        turn_id,
                        call_id,
                        delta: "",
                    },
                )?;
            }
        }
        Ok(counter.0)
    }

    fn serialize_event(&self, delta: &str) -> Result<Box<RawValue>, StorageError> {
        let json = match self {
            Self::Text { turn_id, .. } => serde_json::to_string(&SerializedTextOrThoughtDelta {
                kind: "text_delta",
                turn_id,
                delta,
            })?,
            Self::Thought { turn_id, .. } => {
                serde_json::to_string(&SerializedTextOrThoughtDelta {
                    kind: "thought_delta",
                    turn_id,
                    delta,
                })?
            }
            Self::ToolCallOutput {
                turn_id, call_id, ..
            } => serde_json::to_string(&SerializedToolCallOutputDelta {
                kind: "tool_call_output_delta",
                turn_id,
                call_id,
                delta,
            })?,
        };
        Ok(RawValue::from_string(json)?)
    }
}

struct PendingDeltaTail {
    last_seq_id: u64,
    last_created_at_ms: u64,
    delta: String,
    delta_json_len: usize,
}

struct PendingDeltaGroup {
    key: DeltaGroupKey,
    session_id: String,
    envelope_overhead: usize,
    first_seq_id: u64,
    first_created_at_ms: u64,
    first_delta: String,
    first_delta_json_len: usize,
    first_raw_json: String,
    tail: Option<PendingDeltaTail>,
}

impl PendingDeltaGroup {
    #[allow(clippy::too_many_arguments)]
    fn new(
        key: DeltaGroupKey,
        session_id: String,
        first_seq_id: u64,
        first_created_at_ms: u64,
        first_delta: String,
        first_delta_json_len: usize,
        first_raw_json: String,
    ) -> Result<Self, StorageError> {
        let envelope_overhead = key.envelope_overhead()?;
        Ok(Self {
            key,
            session_id,
            envelope_overhead,
            first_seq_id,
            first_created_at_ms,
            first_delta,
            first_delta_json_len,
            first_raw_json,
            tail: None,
        })
    }

    fn projected_after_append(
        &self,
        next_created_at_ms: u64,
        next_delta_json_len: usize,
    ) -> (usize, usize) {
        let existing_tail_len = self.tail.as_ref().map_or(0, |t| t.delta_json_len);
        match self.key {
            DeltaGroupKey::ToolCallOutput { .. } => {
                let total_delta_len = self
                    .first_delta_json_len
                    .saturating_add(existing_tail_len)
                    .saturating_add(next_delta_json_len);
                (1, self.envelope_overhead.saturating_add(total_delta_len))
            }
            DeltaGroupKey::Text { .. } | DeltaGroupKey::Thought { .. } => {
                if next_created_at_ms == self.first_created_at_ms {
                    let total_delta_len = self
                        .first_delta_json_len
                        .saturating_add(existing_tail_len)
                        .saturating_add(next_delta_json_len);
                    (1, self.envelope_overhead.saturating_add(total_delta_len))
                } else {
                    let tail_delta_len = existing_tail_len.saturating_add(next_delta_json_len);
                    let tail_event_bytes = self.envelope_overhead.saturating_add(tail_delta_len);
                    (
                        2,
                        self.first_raw_json.len().saturating_add(tail_event_bytes),
                    )
                }
            }
        }
    }

    fn append(&mut self, seq_id: u64, created_at_ms: u64, delta: String, delta_json_len: usize) {
        if let Some(tail) = self.tail.as_mut() {
            tail.last_seq_id = seq_id;
            tail.last_created_at_ms = created_at_ms;
            tail.delta.push_str(&delta);
            tail.delta_json_len = tail.delta_json_len.saturating_add(delta_json_len);
        } else {
            self.tail = Some(PendingDeltaTail {
                last_seq_id: seq_id,
                last_created_at_ms: created_at_ms,
                delta,
                delta_json_len,
            });
        }
    }

    fn flush_into(
        self,
        events: &mut Vec<RawPersistedSessionEvent>,
        total_bytes: &mut usize,
    ) -> Result<(), StorageError> {
        let row_turn_id = self.key.row_turn_id();
        let Some(tail) = self.tail else {
            let raw_event = RawValue::from_string(self.first_raw_json)?;
            *total_bytes = total_bytes.saturating_add(raw_event.get().len());
            events.push(RawPersistedSessionEvent {
                seq_id: self.first_seq_id,
                session_id: self.session_id,
                turn_id: row_turn_id,
                event: raw_event,
                created_at_ms: self.first_created_at_ms,
            });
            return Ok(());
        };

        let merge_into_single = matches!(self.key, DeltaGroupKey::ToolCallOutput { .. })
            || tail.last_created_at_ms == self.first_created_at_ms;

        if merge_into_single {
            let mut combined =
                String::with_capacity(self.first_delta.len().saturating_add(tail.delta.len()));
            combined.push_str(&self.first_delta);
            combined.push_str(&tail.delta);
            let raw_event = self.key.serialize_event(&combined)?;
            *total_bytes = total_bytes.saturating_add(raw_event.get().len());
            events.push(RawPersistedSessionEvent {
                seq_id: tail.last_seq_id,
                session_id: self.session_id,
                turn_id: row_turn_id,
                event: raw_event,
                created_at_ms: tail.last_created_at_ms,
            });
        } else {
            let first_raw = RawValue::from_string(self.first_raw_json)?;
            *total_bytes = total_bytes.saturating_add(first_raw.get().len());
            events.push(RawPersistedSessionEvent {
                seq_id: self.first_seq_id,
                session_id: self.session_id.clone(),
                turn_id: row_turn_id.clone(),
                event: first_raw,
                created_at_ms: self.first_created_at_ms,
            });

            let tail_raw = self.key.serialize_event(&tail.delta)?;
            *total_bytes = total_bytes.saturating_add(tail_raw.get().len());
            events.push(RawPersistedSessionEvent {
                seq_id: tail.last_seq_id,
                session_id: self.session_id,
                turn_id: row_turn_id,
                event: tail_raw,
                created_at_ms: tail.last_created_at_ms,
            });
        }

        Ok(())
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

#[derive(FromRow)]
struct AttentionItemRow {
    attention_id: String,
    workspace_id: String,
    session_id: String,
    turn_id: Option<String>,
    kind: String,
    status: String,
    title: String,
    description: Option<String>,
    payload_json: Option<String>,
    options_json: String,
    blocked_downstream_count: i64,
    resolution_summary: Option<String>,
    created_at_ms: i64,
    resolved_at_ms: Option<i64>,
}

impl TryFrom<AttentionItemRow> for AttentionItem {
    type Error = StorageError;

    fn try_from(row: AttentionItemRow) -> Result<Self, Self::Error> {
        let kind = parse_attention_kind(&row.kind)?;
        let status = parse_attention_status(&row.status)?;
        let options: Vec<AttentionOption> = serde_json::from_str(&row.options_json)?;
        let blocked_downstream_count =
            u32::try_from(row.blocked_downstream_count).map_err(|_| {
                StorageError::InvalidData(format!(
                    "attention_items.blocked_downstream_count out of u32 range: {}",
                    row.blocked_downstream_count
                ))
            })?;
        let created_at_ms = i64_to_u64(row.created_at_ms, "attention_items.created_at_ms")?;
        let resolved_at_ms = row
            .resolved_at_ms
            .map(|ts| i64_to_u64(ts, "attention_items.resolved_at_ms"))
            .transpose()?;

        Ok(Self {
            attention_id: row.attention_id,
            workspace_id: row.workspace_id,
            session_id: row.session_id,
            turn_id: row.turn_id,
            kind,
            status,
            title: row.title,
            description: row.description,
            payload_json: row.payload_json,
            options,
            blocked_downstream_count,
            resolution_summary: row.resolution_summary,
            created_at_ms,
            resolved_at_ms,
        })
    }
}

#[derive(FromRow)]
struct WorkflowEdgeRow {
    edge_id: String,
    workspace_id: String,
    source_node_id: String,
    target_node_id: String,
    edge_kind: String,
    label: Option<String>,
    created_at_ms: i64,
}

impl TryFrom<WorkflowEdgeRow> for WorkflowEdge {
    type Error = StorageError;

    fn try_from(row: WorkflowEdgeRow) -> Result<Self, Self::Error> {
        Ok(Self {
            edge_id: row.edge_id,
            workspace_id: row.workspace_id,
            source_node_id: row.source_node_id,
            target_node_id: row.target_node_id,
            kind: parse_workflow_edge_kind(&row.edge_kind)?,
            label: row.label,
            created_at_ms: i64_to_u64(row.created_at_ms, "workflow_edges.created_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct CanvasLayoutRow {
    workspace_id: String,
    positions_json: String,
    viewport_json: Option<String>,
    updated_at_ms: i64,
}

impl TryFrom<CanvasLayoutRow> for CanvasLayout {
    type Error = StorageError;

    fn try_from(row: CanvasLayoutRow) -> Result<Self, Self::Error> {
        let positions: BTreeMap<String, CanvasPosition> =
            serde_json::from_str(&row.positions_json)?;
        let viewport: Option<CanvasViewport> = row
            .viewport_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let updated_at_ms = i64_to_u64(row.updated_at_ms, "canvas_layouts.updated_at_ms")?;

        Ok(Self {
            workspace_id: row.workspace_id,
            positions,
            viewport,
            updated_at_ms,
        })
    }
}

#[derive(FromRow)]
struct WorkflowRunRow {
    workflow_run_id: String,
    workspace_id: String,
    harness_name: String,
    workflow_id: String,
    display_name: String,
    goal_prompt: String,
    status: String,
    last_error: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
    finished_at_ms: Option<i64>,
}

impl WorkflowRunRow {
    fn into_detail(
        self,
        stages: Vec<WorkflowStageRunSummary>,
    ) -> Result<WorkflowRunDetail, StorageError> {
        let status = parse_workflow_run_status(&self.status)?;
        let created_at_ms = i64_to_u64(self.created_at_ms, "workflow_runs.created_at_ms")?;
        let updated_at_ms = i64_to_u64(self.updated_at_ms, "workflow_runs.updated_at_ms")?;
        let finished_at_ms = self
            .finished_at_ms
            .map(|ts| i64_to_u64(ts, "workflow_runs.finished_at_ms"))
            .transpose()?;

        Ok(WorkflowRunDetail {
            workflow_run_id: self.workflow_run_id,
            workspace_id: self.workspace_id,
            harness_name: self.harness_name,
            workflow_id: self.workflow_id,
            display_name: self.display_name,
            goal_prompt: self.goal_prompt,
            status,
            last_error: self.last_error,
            stages,
            created_at_ms,
            updated_at_ms,
            finished_at_ms,
        })
    }
}

#[derive(FromRow)]
struct WorkflowStageRunRow {
    workflow_run_id: String,
    stage_id: String,
    display_name: String,
    stage_kind: String,
    driver_id: String,
    harness_name: Option<String>,
    role: Option<String>,
    status: String,
    depends_on_json: String,
    session_id: Option<String>,
    worktree_path: Option<String>,
    active_attention_id: Option<String>,
    output_summary: Option<String>,
    last_error: Option<String>,
    started_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    updated_at_ms: i64,
}

impl TryFrom<WorkflowStageRunRow> for WorkflowStageRunSummary {
    type Error = StorageError;

    fn try_from(row: WorkflowStageRunRow) -> Result<Self, Self::Error> {
        let stage_kind = parse_workflow_stage_kind(&row.stage_kind)?;
        let status = parse_workflow_stage_run_status(&row.status)?;
        let depends_on: Vec<String> = serde_json::from_str(&row.depends_on_json)?;
        let started_at_ms = row
            .started_at_ms
            .map(|ts| i64_to_u64(ts, "workflow_stage_runs.started_at_ms"))
            .transpose()?;
        let finished_at_ms = row
            .finished_at_ms
            .map(|ts| i64_to_u64(ts, "workflow_stage_runs.finished_at_ms"))
            .transpose()?;
        let updated_at_ms = i64_to_u64(row.updated_at_ms, "workflow_stage_runs.updated_at_ms")?;

        Ok(Self {
            stage_id: row.stage_id,
            display_name: row.display_name,
            stage_kind,
            driver_id: row.driver_id,
            harness_name: row.harness_name,
            role: row.role,
            status,
            depends_on,
            session_id: row.session_id,
            worktree_path: row.worktree_path,
            active_attention_id: row.active_attention_id,
            output_summary: row.output_summary,
            last_error: row.last_error,
            started_at_ms,
            finished_at_ms,
            updated_at_ms,
        })
    }
}

#[derive(FromRow)]
struct SessionCompactionRow {
    compaction_id: String,
    session_id: String,
    turn_id: Option<String>,
    trigger_kind: String,
    strategy: String,
    compactor_model: Option<String>,
    tokens_before: i64,
    tokens_after: i64,
    evicted_messages_count: i64,
    pinned_files_json: String,
    scratch_files_json: String,
    summary_text: String,
    seq_id: i64,
    created_at_ms: i64,
}

impl TryFrom<SessionCompactionRow> for SessionCompactionRecord {
    type Error = StorageError;

    fn try_from(row: SessionCompactionRow) -> Result<Self, Self::Error> {
        let trigger_kind = parse_compaction_trigger_kind(&row.trigger_kind)?;
        let strategy = parse_compaction_strategy(&row.strategy)?;
        let tokens_before = i64_to_u64(row.tokens_before, "session_compactions.tokens_before")?;
        let tokens_after = i64_to_u64(row.tokens_after, "session_compactions.tokens_after")?;
        let evicted_messages_count = u32::try_from(row.evicted_messages_count).map_err(|_| {
            StorageError::InvalidData(format!(
                "session_compactions.evicted_messages_count out of u32 range: {}",
                row.evicted_messages_count
            ))
        })?;
        let pinned_files: Vec<String> = serde_json::from_str(&row.pinned_files_json)?;
        let scratch_files: Vec<ScratchFileRef> = serde_json::from_str(&row.scratch_files_json)?;
        let seq_id = i64_to_u64(row.seq_id, "session_compactions.seq_id")?;
        let created_at_ms = i64_to_u64(row.created_at_ms, "session_compactions.created_at_ms")?;

        Ok(Self {
            compaction_id: row.compaction_id,
            session_id: row.session_id,
            turn_id: row.turn_id,
            trigger_kind,
            strategy,
            compactor_model: row.compactor_model,
            tokens_before,
            tokens_after,
            evicted_messages_count,
            pinned_files,
            scratch_files,
            summary_text: row.summary_text,
            seq_id,
            created_at_ms,
        })
    }
}

fn workflow_run_status_to_str(status: WorkflowRunStatus) -> &'static str {
    match status {
        WorkflowRunStatus::Running => "running",
        WorkflowRunStatus::WaitingGate => "waiting_gate",
        WorkflowRunStatus::Completed => "completed",
        WorkflowRunStatus::Failed => "failed",
        WorkflowRunStatus::Cancelled => "cancelled",
    }
}

fn parse_workflow_run_status(raw: &str) -> Result<WorkflowRunStatus, StorageError> {
    match raw {
        "running" => Ok(WorkflowRunStatus::Running),
        "waiting_gate" => Ok(WorkflowRunStatus::WaitingGate),
        "completed" => Ok(WorkflowRunStatus::Completed),
        "failed" => Ok(WorkflowRunStatus::Failed),
        "cancelled" => Ok(WorkflowRunStatus::Cancelled),
        _ => Err(StorageError::InvalidData(format!(
            "unknown workflow run status: {raw}"
        ))),
    }
}

fn workflow_stage_kind_to_str(kind: WorkflowStageKind) -> &'static str {
    match kind {
        WorkflowStageKind::Agent => "agent",
        WorkflowStageKind::HumanGate => "human_gate",
    }
}

fn parse_workflow_stage_kind(raw: &str) -> Result<WorkflowStageKind, StorageError> {
    match raw {
        "agent" => Ok(WorkflowStageKind::Agent),
        "human_gate" => Ok(WorkflowStageKind::HumanGate),
        _ => Err(StorageError::InvalidData(format!(
            "unknown workflow stage kind: {raw}"
        ))),
    }
}

fn workflow_stage_run_status_to_str(status: WorkflowStageRunStatus) -> &'static str {
    match status {
        WorkflowStageRunStatus::Pending => "pending",
        WorkflowStageRunStatus::Running => "running",
        WorkflowStageRunStatus::WaitingGate => "waiting_gate",
        WorkflowStageRunStatus::Completed => "completed",
        WorkflowStageRunStatus::Failed => "failed",
        WorkflowStageRunStatus::Skipped => "skipped",
        WorkflowStageRunStatus::Cancelled => "cancelled",
    }
}

fn parse_workflow_stage_run_status(raw: &str) -> Result<WorkflowStageRunStatus, StorageError> {
    match raw {
        "pending" => Ok(WorkflowStageRunStatus::Pending),
        "running" => Ok(WorkflowStageRunStatus::Running),
        "waiting_gate" => Ok(WorkflowStageRunStatus::WaitingGate),
        "completed" => Ok(WorkflowStageRunStatus::Completed),
        "failed" => Ok(WorkflowStageRunStatus::Failed),
        "skipped" => Ok(WorkflowStageRunStatus::Skipped),
        "cancelled" => Ok(WorkflowStageRunStatus::Cancelled),
        _ => Err(StorageError::InvalidData(format!(
            "unknown workflow stage run status: {raw}"
        ))),
    }
}

fn compaction_trigger_kind_to_str(kind: CompactionTriggerKind) -> &'static str {
    match kind {
        CompactionTriggerKind::AutoThreshold => "auto_threshold",
        CompactionTriggerKind::Manual => "manual",
    }
}

fn parse_compaction_trigger_kind(raw: &str) -> Result<CompactionTriggerKind, StorageError> {
    match raw {
        "auto_threshold" => Ok(CompactionTriggerKind::AutoThreshold),
        "manual" => Ok(CompactionTriggerKind::Manual),
        _ => Err(StorageError::InvalidData(format!(
            "unknown compaction trigger kind: {raw}"
        ))),
    }
}

fn compaction_strategy_to_str(strategy: CompactionStrategy) -> &'static str {
    match strategy {
        CompactionStrategy::SlidingWindow => "sliding_window",
        CompactionStrategy::StructuredSummary => "structured_summary",
    }
}

fn parse_compaction_strategy(raw: &str) -> Result<CompactionStrategy, StorageError> {
    match raw {
        "sliding_window" => Ok(CompactionStrategy::SlidingWindow),
        "structured_summary" => Ok(CompactionStrategy::StructuredSummary),
        _ => Err(StorageError::InvalidData(format!(
            "unknown compaction strategy: {raw}"
        ))),
    }
}

fn validate_secret_summary(kind: AttentionKind, summary: Option<&str>) -> Result<(), StorageError> {
    if kind == AttentionKind::SecretInput {
        match summary {
            None | Some("[redacted]") | Some("denied") => Ok(()),
            Some(_) => Err(StorageError::InvalidData(
                "secret_input resolution_summary must be None, \"[redacted]\", or \"denied\""
                    .to_owned(),
            )),
        }
    } else {
        Ok(())
    }
}

async fn ensure_session_in_workspace(
    conn: &mut SqliteConnection,
    session_id: &str,
    workspace_id: &str,
    field: &str,
) -> Result<(), StorageError> {
    let session_ws: Option<String> =
        sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE session_id = ?1")
            .bind(session_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(ws) = session_ws
        && ws != workspace_id
    {
        return Err(StorageError::InvalidData(format!(
            "{field} '{session_id}' belongs to workspace '{ws}', not '{workspace_id}'"
        )));
    }
    Ok(())
}

async fn build_workspace_adjacency_on_conn(
    conn: &mut SqliteConnection,
    workspace_id: &str,
) -> Result<HashMap<String, Vec<String>>, StorageError> {
    let mut adjacency: HashMap<String, Vec<String>> = HashMap::new();

    let parent_child_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.parent_session_id, c.session_id \
         FROM sessions c \
         JOIN sessions p ON p.session_id = c.parent_session_id \
         WHERE c.workspace_id = ?1 AND p.workspace_id = ?1",
    )
    .bind(workspace_id)
    .fetch_all(&mut *conn)
    .await?;
    for (parent_id, child_id) in parent_child_rows {
        adjacency.entry(parent_id).or_default().push(child_id);
    }

    let edge_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT COALESCE(e.source_session_id, e.source_node_id), \
                COALESCE(e.target_session_id, e.target_node_id) \
         FROM workflow_edges e \
         LEFT JOIN sessions s_src ON s_src.session_id = e.source_session_id \
         LEFT JOIN sessions s_dst ON s_dst.session_id = e.target_session_id \
         WHERE e.workspace_id = ?1 \
           AND (e.source_session_id IS NULL OR s_src.workspace_id = e.workspace_id) \
           AND (e.target_session_id IS NULL OR s_dst.workspace_id = e.workspace_id)",
    )
    .bind(workspace_id)
    .fetch_all(&mut *conn)
    .await?;
    for (source_id, target_id) in edge_rows {
        adjacency.entry(source_id).or_default().push(target_id);
    }

    Ok(adjacency)
}

fn validate_canvas_layout(layout: &CanvasLayout) -> Result<(), StorageError> {
    if layout.positions.len() > MAX_CANVAS_LAYOUT_ENTRIES {
        return Err(StorageError::InvalidData(format!(
            "canvas layout exceeds maximum entry count of {MAX_CANVAS_LAYOUT_ENTRIES} (got {})",
            layout.positions.len()
        )));
    }
    for (node_id, pos) in &layout.positions {
        if node_id.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "canvas position node_id must not be empty".to_owned(),
            ));
        }
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return Err(StorageError::InvalidData(format!(
                "canvas position for node '{node_id}' must have finite coordinates"
            )));
        }
    }
    if let Some(viewport) = layout.viewport
        && (!viewport.x.is_finite()
            || !viewport.y.is_finite()
            || !viewport.zoom.is_finite()
            || viewport.zoom <= 0.0)
    {
        return Err(StorageError::InvalidData(
            "canvas viewport must have finite coordinates and positive finite zoom".to_owned(),
        ));
    }
    Ok(())
}

fn count_reachable_downstream(adjacency: &HashMap<String, Vec<String>>, root: &str) -> u32 {
    let mut visited = HashSet::<&str>::new();
    let mut queue = VecDeque::<&str>::new();
    visited.insert(root);
    queue.push_back(root);

    let mut count: u32 = 0;
    while let Some(current) = queue.pop_front() {
        if let Some(neighbors) = adjacency.get(current) {
            for next in neighbors {
                if visited.insert(next.as_str()) {
                    count = count.saturating_add(1);
                    queue.push_back(next.as_str());
                }
            }
        }
    }

    count
}

fn sort_attention_rows_by_priority(rows: &mut [AttentionItemRow]) {
    rows.sort_by(|a, b| {
        b.blocked_downstream_count
            .cmp(&a.blocked_downstream_count)
            .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
            .then_with(|| a.attention_id.cmp(&b.attention_id))
    });
}

fn attention_kind_to_str(kind: AttentionKind) -> &'static str {
    match kind {
        AttentionKind::ToolApproval => "tool_approval",
        AttentionKind::ClarificationQuestion => "clarification_question",
        AttentionKind::LeaseConflict => "lease_conflict",
        AttentionKind::SecretInput => "secret_input",
        AttentionKind::StageOrBudgetGate => "stage_or_budget_gate",
        AttentionKind::AgentTask => "agent_task",
    }
}

fn parse_attention_kind(raw: &str) -> Result<AttentionKind, StorageError> {
    match raw {
        "tool_approval" => Ok(AttentionKind::ToolApproval),
        "clarification_question" => Ok(AttentionKind::ClarificationQuestion),
        "lease_conflict" => Ok(AttentionKind::LeaseConflict),
        "secret_input" => Ok(AttentionKind::SecretInput),
        "stage_or_budget_gate" => Ok(AttentionKind::StageOrBudgetGate),
        "agent_task" => Ok(AttentionKind::AgentTask),
        _ => Err(StorageError::InvalidData(format!(
            "unknown attention kind: {raw}"
        ))),
    }
}

fn attention_status_to_str(status: AttentionStatus) -> &'static str {
    match status {
        AttentionStatus::Pending => "pending",
        AttentionStatus::Resolved => "resolved",
        AttentionStatus::Dismissed => "dismissed",
        AttentionStatus::Expired => "expired",
    }
}

fn parse_attention_status(raw: &str) -> Result<AttentionStatus, StorageError> {
    match raw {
        "pending" => Ok(AttentionStatus::Pending),
        "resolved" => Ok(AttentionStatus::Resolved),
        "dismissed" => Ok(AttentionStatus::Dismissed),
        "expired" => Ok(AttentionStatus::Expired),
        _ => Err(StorageError::InvalidData(format!(
            "unknown attention status: {raw}"
        ))),
    }
}

fn workflow_edge_kind_to_str(kind: WorkflowEdgeKind) -> &'static str {
    match kind {
        WorkflowEdgeKind::ParentChild => "parent_child",
        WorkflowEdgeKind::StageDependency => "stage_dependency",
    }
}

fn parse_workflow_edge_kind(raw: &str) -> Result<WorkflowEdgeKind, StorageError> {
    match raw {
        "parent_child" => Ok(WorkflowEdgeKind::ParentChild),
        "stage_dependency" => Ok(WorkflowEdgeKind::StageDependency),
        _ => Err(StorageError::InvalidData(format!(
            "unknown workflow edge kind: {raw}"
        ))),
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

/// 旧ルート配下の作業ディレクトリを新ルート配下へ付け替えた候補パスを返す。
///
/// 旧ルート配下にない場合は `working_dir` をそのまま返し、ファイルシステムには触れない。
/// Windows では `\\?\` 接頭辞と区切り文字の違いを吸収し、大文字小文字を区別せずに
/// パス要素単位で比較する（`C:\a\b2` を `C:\a\b` 配下と判定しない）。
pub fn rebased_working_dir(working_dir: &str, old_root: &str, new_root: &str) -> String {
    match relative_components(working_dir, old_root, cfg!(windows)) {
        Some(relative) if relative.is_empty() => new_root.to_owned(),
        Some(relative) => {
            let mut rebased = PathBuf::from(new_root);
            rebased.extend(relative);
            rebased.to_string_lossy().into_owned()
        }
        None => working_dir.to_owned(),
    }
}

fn relative_components<'a>(path: &'a str, root: &str, windows: bool) -> Option<Vec<&'a str>> {
    let path = path_components(path, windows);
    let root = path_components(root, windows);
    if path.len() < root.len() {
        return None;
    }
    let matches = path.iter().zip(&root).all(|(a, b)| {
        if windows {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        }
    });
    matches.then(|| path[root.len()..].to_vec())
}

fn path_components(path: &str, windows: bool) -> Vec<&str> {
    if !windows {
        return path
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
    }
    let path = path
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| path.strip_prefix(r"\\?\"))
        .unwrap_or(path);
    path.split(['\\', '/'])
        .filter(|c| !c.is_empty() && *c != ".")
        .collect()
}

pub(crate) fn u64_to_i64(value: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(value)
        .map_err(|_| StorageError::InvalidData(format!("{field} overflows i64: {value}")))
}

pub(crate) fn i64_to_u64(value: i64, field: &str) -> Result<u64, StorageError> {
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
            sort_order: 0,
            is_collapsed: false,
            is_scratch: None,
            root_missing: None,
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
            reasoning_effort: None,
            permission_mode: None,
            project_id: None,
            sort_order: 0,
            project_sort_order: 0,
            completed_at_ms: None,
            last_turn_started_at_ms: None,
            last_output_at_ms: None,
            harness_name: None,
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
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

    #[tokio::test]
    async fn rc4マイグレーション0010のpermission_modeとscratchワークスペース永続化が動作する() {
        let storage = SqliteStorage::open_in_memory().await.expect("open memory");

        assert!(
            storage
                .get_scratch_workspace()
                .await
                .expect("empty scratch")
                .is_none()
        );

        let normal_ws = WorkspaceRecord {
            workspace_id: "ws_normal".to_owned(),
            name: "Normal".to_owned(),
            root_path: "/repos/normal".to_owned(),
            is_git_repo: true,
            dock_layout_json: None,
            sort_order: 0,
            is_collapsed: false,
            is_scratch: Some(false),
            root_missing: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        storage
            .create_workspace(&normal_ws)
            .await
            .expect("create normal ws");
        assert!(
            storage
                .get_scratch_workspace()
                .await
                .expect("still no scratch")
                .is_none()
        );

        let scratch_ws = WorkspaceRecord {
            workspace_id: "ws_scratch_1".to_owned(),
            name: "Scratch".to_owned(),
            root_path: "/tmp/nexum-scratch".to_owned(),
            is_git_repo: false,
            dock_layout_json: None,
            sort_order: 0,
            is_collapsed: false,
            is_scratch: Some(true),
            root_missing: None,
            created_at_ms: 200,
            updated_at_ms: 200,
        };
        let created_scratch = storage
            .create_workspace(&scratch_ws)
            .await
            .expect("create scratch ws");
        assert_eq!(created_scratch.is_scratch, Some(true));
        assert!(created_scratch.is_scratch_workspace());

        let fetched_scratch = storage
            .get_scratch_workspace()
            .await
            .expect("get scratch ws")
            .expect("scratch ws exists");
        assert_eq!(fetched_scratch, created_scratch);

        let target = ExecutionTarget::Local {
            working_dir: "/tmp/nexum-scratch".to_owned(),
        };
        let session = SessionSummary {
            session_id: "ses_perm".to_owned(),
            workspace_id: "ws_scratch_1".to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Permission Test".to_owned(),
            status: SessionStatus::Idle,
            target: target.clone(),
            worktree_path: None,
            model_override: None,
            reasoning_effort: None,
            permission_mode: Some(PermissionMode::AutoEdit),
            project_id: None,
            sort_order: 0,
            project_sort_order: 0,
            completed_at_ms: None,
            last_turn_started_at_ms: None,
            last_output_at_ms: None,
            harness_name: None,
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            last_error: None,
            created_at_ms: 300,
            updated_at_ms: 300,
        };
        let created_session = storage
            .create_session(&session, &target, None, None)
            .await
            .expect("create session");
        assert_eq!(
            created_session.effective_permission_mode(),
            PermissionMode::AutoEdit
        );

        let fetched_session = storage
            .get_session("ses_perm")
            .await
            .expect("get session")
            .expect("session exists");
        assert_eq!(
            fetched_session.permission_mode,
            Some(PermissionMode::AutoEdit)
        );

        let updated = storage
            .update_session(
                &nexum_contracts::SessionUpdateParams {
                    session_id: "ses_perm".to_owned(),
                    title: None,
                    update_project: false,
                    project_id: None,
                    update_model: false,
                    model_override: None,
                    update_reasoning_effort: false,
                    reasoning_effort: None,
                    update_permission_mode: Some(true),
                    permission_mode: Some(PermissionMode::Plan),
                    clear_worktree_path: None,
                    driver_id: None,
                },
                400,
            )
            .await
            .expect("update session")
            .expect("updated session");
        assert_eq!(updated.permission_mode, Some(PermissionMode::Plan));
        assert_eq!(updated.effective_permission_mode(), PermissionMode::Plan);

        // update_permission_mode 未指定時は既存値を保持する
        let kept = storage
            .update_session(
                &nexum_contracts::SessionUpdateParams {
                    session_id: "ses_perm".to_owned(),
                    title: Some("Renamed".to_owned()),
                    update_project: false,
                    project_id: None,
                    update_model: false,
                    model_override: None,
                    update_reasoning_effort: false,
                    reasoning_effort: None,
                    update_permission_mode: None,
                    permission_mode: None,
                    clear_worktree_path: None,
                    driver_id: None,
                },
                500,
            )
            .await
            .expect("keep permission_mode")
            .expect("session exists");
        assert_eq!(kept.title, "Renamed");
        assert_eq!(kept.permission_mode, Some(PermissionMode::Plan));

        storage.close().await;
    }

    fn rebind_test_workspace(id: &str, root: &str, is_git_repo: bool) -> WorkspaceRecord {
        WorkspaceRecord {
            workspace_id: id.to_owned(),
            name: id.to_owned(),
            root_path: root.to_owned(),
            is_git_repo,
            dock_layout_json: None,
            sort_order: 0,
            is_collapsed: false,
            is_scratch: Some(false),
            root_missing: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    fn rebind_test_session(
        id: &str,
        workspace_id: &str,
        target: ExecutionTarget,
        worktree_path: Option<String>,
    ) -> SessionSummary {
        SessionSummary {
            session_id: id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: id.to_owned(),
            status: SessionStatus::Idle,
            target,
            worktree_path,
            model_override: None,
            reasoning_effort: None,
            permission_mode: None,
            project_id: None,
            sort_order: 0,
            project_sort_order: 0,
            completed_at_ms: None,
            last_turn_started_at_ms: None,
            last_output_at_ms: None,
            harness_name: None,
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            last_error: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    fn local(dir: &Path) -> ExecutionTarget {
        ExecutionTarget::Local {
            working_dir: dir.to_string_lossy().into_owned(),
        }
    }

    #[tokio::test]
    async fn rebind_workspaceはセッション作業ディレクトリを付け替え消失ワークツリーを解除する() {
        let storage = SqliteStorage::open_in_memory().await.expect("open memory");
        let tmp = tempfile::tempdir().expect("tempdir");
        let old_root = tmp.path().join("old-repo");
        let new_root = tmp.path().join("new-repo");
        fs::create_dir_all(new_root.join("src")).expect("create new root");
        let live_worktree = tmp.path().join("live-wt");
        fs::create_dir_all(&live_worktree).expect("create live worktree");
        let new_root_str = new_root.to_string_lossy().into_owned();

        storage
            .create_workspace(&rebind_test_workspace(
                "ws_rebind",
                &old_root.to_string_lossy(),
                true,
            ))
            .await
            .expect("create ws");
        let sessions = [
            rebind_test_session("ses_root", "ws_rebind", local(&old_root), None),
            rebind_test_session("ses_sub", "ws_rebind", local(&old_root.join("src")), None),
            rebind_test_session(
                "ses_gone_sub",
                "ws_rebind",
                local(&old_root.join("docs")),
                None,
            ),
            rebind_test_session(
                "ses_stale_wt",
                "ws_rebind",
                local(&tmp.path().join("gone-wt")),
                Some(tmp.path().join("gone-wt").to_string_lossy().into_owned()),
            ),
            rebind_test_session(
                "ses_live_wt",
                "ws_rebind",
                local(&live_worktree),
                Some(live_worktree.to_string_lossy().into_owned()),
            ),
        ];
        for session in &sessions {
            storage
                .create_session(session, &session.target, None, None)
                .await
                .expect("create session");
        }

        let existing_dirs: HashSet<String> = [
            new_root_str.clone(),
            new_root.join("src").to_string_lossy().into_owned(),
            live_worktree.to_string_lossy().into_owned(),
        ]
        .into();
        let (workspace, updated) = storage
            .rebind_workspace(
                "ws_rebind",
                &new_root_str,
                true,
                Some("new-repo"),
                &existing_dirs,
                500,
            )
            .await
            .expect("rebind");
        assert_eq!(workspace.root_path, new_root_str);
        assert_eq!(workspace.name, "new-repo");
        assert!(workspace.is_git_repo);
        assert_eq!(workspace.updated_at_ms, 500);
        assert_eq!(
            storage.get_workspace("ws_rebind").await.unwrap(),
            Some(workspace.clone())
        );

        let mut updated_ids: Vec<_> = updated.iter().map(|s| s.session_id.as_str()).collect();
        updated_ids.sort_unstable();
        assert_eq!(
            updated_ids,
            ["ses_gone_sub", "ses_root", "ses_stale_wt", "ses_sub"]
        );

        let fetch = |id: &'static str| {
            let storage = &storage;
            async move { storage.get_session(id).await.unwrap().unwrap() }
        };
        assert_eq!(fetch("ses_root").await.target, local(&new_root));
        assert_eq!(fetch("ses_sub").await.target, local(&new_root.join("src")));
        assert_eq!(fetch("ses_gone_sub").await.target, local(&new_root));
        let stale = fetch("ses_stale_wt").await;
        assert_eq!(stale.target, local(&new_root));
        assert_eq!(stale.worktree_path, None);
        assert_eq!(stale.updated_at_ms, 500);
        let live = fetch("ses_live_wt").await;
        assert_eq!(live.target, local(&live_worktree));
        assert!(live.worktree_path.is_some());
        assert_eq!(live.updated_at_ms, 100);

        storage.close().await;
    }

    #[tokio::test]
    async fn rebind_workspaceは非git化でワークツリーを解除し重複パスと未登録を拒否する() {
        let storage = SqliteStorage::open_in_memory().await.expect("open memory");
        let tmp = tempfile::tempdir().expect("tempdir");
        let live_worktree = tmp.path().join("live-wt");
        fs::create_dir_all(&live_worktree).expect("create live worktree");
        let plain = tmp.path().join("plain");
        fs::create_dir_all(&plain).expect("create plain");

        storage
            .create_workspace(&rebind_test_workspace("ws_a", "/repos/a", true))
            .await
            .expect("create ws_a");
        storage
            .create_workspace(&rebind_test_workspace("ws_b", "/repos/b", true))
            .await
            .expect("create ws_b");
        let session = rebind_test_session(
            "ses_wt",
            "ws_a",
            local(&live_worktree),
            Some(live_worktree.to_string_lossy().into_owned()),
        );
        storage
            .create_session(&session, &session.target, None, None)
            .await
            .expect("create session");

        let conflict = storage
            .rebind_workspace("ws_a", "/repos/b", true, None, &HashSet::new(), 200)
            .await
            .expect_err("duplicate root must conflict");
        assert!(matches!(conflict, StorageError::Conflict(_)));
        assert_eq!(
            storage
                .get_workspace("ws_a")
                .await
                .unwrap()
                .unwrap()
                .root_path,
            "/repos/a"
        );

        let missing = storage
            .rebind_workspace("ws_none", "/repos/c", true, None, &HashSet::new(), 200)
            .await
            .expect_err("missing workspace");
        assert!(matches!(missing, StorageError::NotFound(_)));

        let plain_str = plain.to_string_lossy().into_owned();
        let existing_dirs: HashSet<String> = [
            plain_str.clone(),
            live_worktree.to_string_lossy().into_owned(),
        ]
        .into();
        let (workspace, updated) = storage
            .rebind_workspace("ws_a", &plain_str, false, None, &existing_dirs, 300)
            .await
            .expect("rebind to non-git");
        assert!(!workspace.is_git_repo);
        assert_eq!(workspace.name, "ws_a");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].worktree_path, None);
        assert_eq!(updated[0].target, local(&plain));

        storage.close().await;
    }

    #[test]
    fn windowsパスは接頭辞_区切り_大文字小文字を吸収して要素単位で付け替え元を判定する() {
        let rel = |path, root| relative_components(path, root, true);
        assert_eq!(
            rel(r"C:\Repo\Src\lib", r"c:\repo"),
            Some(vec!["Src", "lib"])
        );
        assert_eq!(rel(r"C:/Repo/src", r"C:\repo\"), Some(vec!["src"]));
        assert_eq!(rel(r"\\?\C:\Repo\src", r"C:\REPO"), Some(vec!["src"]));
        assert_eq!(rel(r"C:\Repo", r"\\?\c:\repo"), Some(vec![]));
        assert_eq!(
            rel(r"\\?\UNC\server\share\repo\a", r"\\Server\Share\Repo"),
            Some(vec!["a"])
        );
        assert_eq!(rel(r"C:\a\b2", r"C:\a\b"), None);
        assert_eq!(rel(r"C:\a\b2\c", r"C:\a\b"), None);
        assert_eq!(rel(r"C:\a", r"C:\a\b"), None);
        assert_eq!(rel(r"D:\a\b", r"C:\a\b"), None);
    }

    #[test]
    fn unixパスは大文字小文字を区別し兄弟接頭辞を付け替え元と判定しない() {
        let rel = |path, root| relative_components(path, root, false);
        assert_eq!(rel("/a/b/c", "/a/b"), Some(vec!["c"]));
        assert_eq!(rel("/a/b/", "/a/b"), Some(vec![]));
        assert_eq!(rel("/a/b2", "/a/b"), None);
        assert_eq!(rel("/a/B/c", "/a/b"), None);
    }

    #[test]
    fn rebased_working_dirは新ルート配下へ付け替え配下外はそのまま返す() {
        let old_root = std::env::temp_dir().join("nexum-old-root");
        let new_root = std::env::temp_dir().join("nexum-new-root");
        let old = old_root.to_string_lossy();
        let new = new_root.to_string_lossy();
        assert_eq!(
            rebased_working_dir(&old_root.join("src").to_string_lossy(), &old, &new),
            new_root.join("src").to_string_lossy()
        );
        assert_eq!(rebased_working_dir(&old, &old, &new), new);
        let sibling = format!("{old}2");
        assert_eq!(rebased_working_dir(&sibling, &old, &new), sibling);
    }

    #[tokio::test]
    async fn list_session_eventsは引き上げ後の上限で1000件超を1ページで取得できる() {
        assert_eq!(MAX_SESSION_EVENTS_LIMIT, 4000);
        let storage = SqliteStorage::open_in_memory().await.expect("open memory");
        let ws = rebind_test_workspace("ws_ev", "/repos/ev", false);
        storage.create_workspace(&ws).await.expect("create ws");
        let session = rebind_test_session(
            "ses_ev",
            "ws_ev",
            ExecutionTarget::Local {
                working_dir: "/repos/ev".to_owned(),
            },
            None,
        );
        storage
            .create_session(&session, &session.target, None, None)
            .await
            .expect("create session");

        for seq in 1..=1200_u64 {
            let ev = NormalizedAgentEvent::TextDelta {
                turn_id: "t1".to_owned(),
                delta: "x".to_owned(),
            };
            let persisted = PersistedSessionEvent {
                seq_id: seq,
                session_id: "ses_ev".to_owned(),
                turn_id: Some("t1".to_owned()),
                event: ev.clone(),
                created_at_ms: seq * 10,
            };
            let envelope = WsServerEnvelope {
                seq_id: seq,
                timestamp_ms: seq * 10,
                event: nexum_contracts::DaemonEvent::AgentEvent {
                    session_id: "ses_ev".to_owned(),
                    event: ev,
                },
            };
            storage
                .append_session_event_with_replay(&persisted, &envelope)
                .await
                .expect("append event");
        }

        let (events, has_more) = storage
            .list_session_events("ses_ev", None, 2000)
            .await
            .expect("list 2000");
        assert_eq!(events.len(), 1200);
        assert!(!has_more);

        let (partial, has_more_partial) = storage
            .list_session_events("ses_ev", None, 1000)
            .await
            .expect("list 1000");
        assert_eq!(partial.len(), 1000);
        assert!(has_more_partial);

        storage.close().await;
    }

    #[tokio::test]
    async fn attention_agent_taskがsqliteへラウンドトリップし解決できる() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");

        let ws = rebind_test_workspace("ws_att", "/repos/att", true);
        storage.create_workspace(&ws).await.expect("create ws");

        let ses = rebind_test_session(
            "ses_att",
            "ws_att",
            ExecutionTarget::Local {
                working_dir: "/repos/att".to_owned(),
            },
            None,
        );
        storage
            .create_session(&ses, &ses.target, None, None)
            .await
            .expect("create session");

        let item = AttentionItem {
            attention_id: "att_task_1".to_owned(),
            workspace_id: "ws_att".to_owned(),
            session_id: "ses_att".to_owned(),
            turn_id: Some("turn_1".to_owned()),
            kind: AttentionKind::AgentTask,
            status: AttentionStatus::Pending,
            title: "レビュー確認".to_owned(),
            description: Some("PR 差分を確認してください".to_owned()),
            payload_json: None,
            options: vec![AttentionOption {
                option_id: "acknowledge".to_owned(),
                label: "確認済み".to_owned(),
                description: None,
                tone: nexum_contracts::AttentionOptionTone::ApproveOnce,
            }],
            blocked_downstream_count: 0,
            resolution_summary: None,
            created_at_ms: 200,
            resolved_at_ms: None,
        };
        let created = storage
            .create_attention_item(&item)
            .await
            .expect("create agent_task attention");
        assert_eq!(created.kind, AttentionKind::AgentTask);

        let fetched = storage
            .get_attention_item("att_task_1")
            .await
            .expect("get attention")
            .expect("attention exists");
        assert_eq!(fetched.kind, AttentionKind::AgentTask);
        assert_eq!(fetched.title, "レビュー確認");

        let resolved = storage
            .resolve_attention_item(
                "att_task_1",
                AttentionStatus::Resolved,
                Some("selected:acknowledge"),
                300,
            )
            .await
            .expect("resolve agent_task attention");
        assert_eq!(resolved.status, AttentionStatus::Resolved);
        assert_eq!(
            resolved.resolution_summary.as_deref(),
            Some("selected:acknowledge")
        );

        storage.close().await;
    }

    #[tokio::test]
    async fn reply_as_turn質問がkeepポリシーと起動時リカバリで適切に保持・失効される() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");

        let ws = rebind_test_workspace("ws_rat", "/repos/rat", true);
        storage.create_workspace(&ws).await.expect("create ws");

        let ses_idle = rebind_test_session(
            "ses_idle",
            "ws_rat",
            ExecutionTarget::Local {
                working_dir: "/repos/rat".to_owned(),
            },
            None,
        );
        storage
            .create_session(&ses_idle, &ses_idle.target, None, None)
            .await
            .expect("create idle session");

        let mut ses_stopped = rebind_test_session(
            "ses_stopped",
            "ws_rat",
            ExecutionTarget::Local {
                working_dir: "/repos/rat".to_owned(),
            },
            None,
        );
        ses_stopped.status = SessionStatus::Stopped;
        storage
            .create_session(&ses_stopped, &ses_stopped.target, None, None)
            .await
            .expect("create stopped session");

        let reply_payload =
            Some(r#"{"source":"acp_ask_question","reply_as_turn":true}"#.to_owned());

        let att_idle = AttentionItem {
            attention_id: "att_rat_idle".to_owned(),
            workspace_id: "ws_rat".to_owned(),
            session_id: "ses_idle".to_owned(),
            turn_id: Some("turn_1".to_owned()),
            kind: AttentionKind::ClarificationQuestion,
            status: AttentionStatus::Pending,
            title: "続行しますか？".to_owned(),
            description: None,
            payload_json: reply_payload.clone(),
            options: Vec::new(),
            blocked_downstream_count: 0,
            resolution_summary: None,
            created_at_ms: 100,
            resolved_at_ms: None,
        };
        let att_stopped = AttentionItem {
            attention_id: "att_rat_stopped".to_owned(),
            session_id: "ses_stopped".to_owned(),
            ..att_idle.clone()
        };
        storage
            .create_attention_item(&att_idle)
            .await
            .expect("create att_idle");
        storage
            .create_attention_item(&att_stopped)
            .await
            .expect("create att_stopped");

        // 1. keep_reply_as_turn = true のとき Pending のまま残る
        let expired_keep = storage
            .expire_pending_attentions_with_policy("ses_idle", 200, "turn finished", false, true)
            .await
            .expect("expire with keep=true");
        assert!(expired_keep.is_empty());
        assert_eq!(
            storage
                .get_attention_item("att_rat_idle")
                .await
                .unwrap()
                .unwrap()
                .status,
            AttentionStatus::Pending
        );

        // 2. 起動時リカバリでは status != 'stopped' の reply_as_turn は保持され、stopped 側は失効する
        let recovered = storage
            .recover_pending_attentions_on_startup(300)
            .await
            .expect("recover on startup");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].attention_id, "att_rat_stopped");
        assert_eq!(
            storage
                .get_attention_item("att_rat_idle")
                .await
                .unwrap()
                .unwrap()
                .status,
            AttentionStatus::Pending
        );

        // 3. keep_reply_as_turn = false のときは失効する
        let expired_drop = storage
            .expire_pending_attentions_with_policy("ses_idle", 400, "session stopped", false, false)
            .await
            .expect("expire with keep=false");
        assert_eq!(expired_drop.len(), 1);
        assert_eq!(expired_drop[0].attention_id, "att_rat_idle");

        storage.close().await;
    }

    #[tokio::test]
    async fn session_events降順メタ探索sqlはカバリングインデックスを使用する() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");

        let plan_all: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN \
             SELECT seq_id, turn_id, event_kind \
             FROM session_events \
             WHERE session_id = ?1 \
             ORDER BY seq_id DESC",
        )
        .bind("ses_plan")
        .fetch_all(&storage.pool)
        .await
        .expect("explain query plan without before_seq_id");
        assert!(
            plan_all.iter().any(|(_, _, _, detail)| detail
                .contains("USING COVERING INDEX idx_session_events_meta_desc")),
            "expected covering index in plan_all, got: {plan_all:?}"
        );

        let plan_before: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN \
             SELECT seq_id, turn_id, event_kind \
             FROM session_events \
             WHERE session_id = ?1 AND seq_id < ?2 \
             ORDER BY seq_id DESC",
        )
        .bind("ses_plan")
        .bind(100_i64)
        .fetch_all(&storage.pool)
        .await
        .expect("explain query plan with before_seq_id");
        assert!(
            plan_before.iter().any(|(_, _, _, detail)| detail
                .contains("USING COVERING INDEX idx_session_events_meta_desc")),
            "expected covering index in plan_before, got: {plan_before:?}"
        );

        storage.close().await;
    }

    #[tokio::test]
    async fn list_session_events_rawは数万件の連続デルタを集約し時刻境界を保全する() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let ws = rebind_test_workspace("ws_bulk_delta", "/repos/bulk-delta", true);
        storage.create_workspace(&ws).await.expect("create ws");
        let ses = rebind_test_session(
            "ses_bulk_delta",
            "ws_bulk_delta",
            ExecutionTarget::Local {
                working_dir: "/repos/bulk-delta".to_owned(),
            },
            None,
        );
        storage
            .create_session(&ses, &ses.target, None, None)
            .await
            .expect("create session");

        // 20,000 件の連続 text_delta（先頭・末尾で時刻が異なる）を単一トランザクションで一括投入
        const DELTA_COUNT: u64 = 20_000;
        let mut tx = storage
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect("begin tx");
        for i in 1..=DELTA_COUNT {
            let chunk = format!("{:02}", i % 100);
            let event_json =
                format!("{{\"kind\":\"text_delta\",\"turn_id\":\"t_bulk\",\"delta\":\"{chunk}\"}}");
            sqlx::query(
                "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
                 VALUES (?1, ?2, ?3, 'text_delta', ?4, ?5)",
            )
            .bind(i as i64)
            .bind("ses_bulk_delta")
            .bind("t_bulk")
            .bind(event_json)
            .bind((10_000 + i) as i64)
            .execute(&mut *tx)
            .await
            .expect("insert bulk delta");
        }
        tx.commit().await.expect("commit bulk delta");

        let page = storage
            .list_session_events_raw(
                "ses_bulk_delta",
                None,
                None,
                Some(1),
                100,
                DEFAULT_SESSION_EVENTS_MAX_BYTES,
            )
            .await
            .expect("list bulk page");

        assert!(!page.has_more);
        assert_eq!(page.older_item_count, Some(0));
        assert_eq!(page.oldest_seq_id, Some(1));
        assert_eq!(page.events.len(), 2);

        assert_eq!(page.events[0].seq_id, 1);
        assert_eq!(page.events[0].created_at_ms, 10_001);
        assert_eq!(page.events[1].seq_id, DELTA_COUNT);
        assert_eq!(page.events[1].created_at_ms, 10_000 + DELTA_COUNT);

        let decoded: nexum_contracts::SessionEventsResult =
            serde_json::from_str(&serde_json::to_string(&page).expect("serialize page"))
                .expect("decode SessionEventsResult");
        let mut reconstructed = String::new();
        for ev in decoded.events {
            match ev.event {
                NormalizedAgentEvent::TextDelta { turn_id, delta } => {
                    assert_eq!(turn_id, "t_bulk");
                    reconstructed.push_str(&delta);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        let expected: String = (1..=DELTA_COUNT)
            .map(|i| format!("{:02}", i % 100))
            .collect();
        assert_eq!(reconstructed, expected);

        storage.close().await;
    }

    #[tokio::test]
    async fn list_session_events_rawは有界走査上限到達時に正確に次ページへ継続する() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let ws = rebind_test_workspace("ws_scan_bound", "/repos/scan-bound", true);
        storage.create_workspace(&ws).await.expect("create ws");
        let ses = rebind_test_session(
            "ses_scan_bound",
            "ws_scan_bound",
            ExecutionTarget::Local {
                working_dir: "/repos/scan-bound".to_owned(),
            },
            None,
        );
        storage
            .create_session(&ses, &ses.target, None, None)
            .await
            .expect("create session");

        // 1,250 件の同一時刻 text_delta を投入し、scan_limit = 500 で 3 ページに分割されることを検証
        let mut tx = storage
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect("begin tx");
        for i in 1..=1_250_u64 {
            let ch = ((b'a' + (i % 26) as u8) as char).to_string();
            let event_json =
                format!("{{\"kind\":\"text_delta\",\"turn_id\":\"t1\",\"delta\":\"{ch}\"}}");
            sqlx::query(
                "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
                 VALUES (?1, ?2, 't1', 'text_delta', ?3, 5000)",
            )
            .bind(i as i64)
            .bind("ses_scan_bound")
            .bind(event_json)
            .execute(&mut *tx)
            .await
            .expect("insert scan bound delta");
        }
        tx.commit().await.expect("commit");

        let mut after: Option<u64> = None;
        let mut page_count = 0usize;
        let mut collected = String::new();
        let mut last_seqs = Vec::new();
        loop {
            let page = storage
                .list_session_events_raw_with_scan_limit(
                    "ses_scan_bound",
                    after,
                    None,
                    None,
                    100,
                    DEFAULT_SESSION_EVENTS_MAX_BYTES,
                    500,
                )
                .await
                .expect("scan page");
            page_count += 1;
            assert_eq!(page.events.len(), 1);
            let last_seq = page.events.last().unwrap().seq_id;
            last_seqs.push(last_seq);

            let decoded: nexum_contracts::SessionEventsResult =
                serde_json::from_str(&serde_json::to_string(&page).expect("serialize"))
                    .expect("decode");
            if let NormalizedAgentEvent::TextDelta { delta, .. } = &decoded.events[0].event {
                collected.push_str(delta);
            } else {
                panic!("expected text_delta");
            }

            if !page.has_more {
                break;
            }
            after = Some(last_seq);
        }

        assert_eq!(page_count, 3);
        assert_eq!(last_seqs, vec![500, 1000, 1250]);
        let expected: String = (1..=1_250_u64)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        assert_eq!(collected, expected);

        // ちょうど走査上限ぴったりの件数（残り 250 件を scan_limit = 250 で取得）なら has_more = false
        let exact_page = storage
            .list_session_events_raw_with_scan_limit(
                "ses_scan_bound",
                Some(1000),
                None,
                None,
                100,
                DEFAULT_SESSION_EVENTS_MAX_BYTES,
                250,
            )
            .await
            .expect("exact scan page");
        assert!(!exact_page.has_more);
        assert_eq!(exact_page.events.len(), 1);
        assert_eq!(exact_page.events[0].seq_id, 1250);

        storage.close().await;
    }
}

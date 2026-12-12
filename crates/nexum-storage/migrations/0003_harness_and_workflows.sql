-- Nexum M3-2 スキーマ: 内蔵ハーネス属性・ステージ DAG ワークフロー・コンパクション履歴

ALTER TABLE sessions ADD COLUMN harness_name TEXT;
ALTER TABLE sessions ADD COLUMN harness_role TEXT;
ALTER TABLE sessions ADD COLUMN workflow_run_id TEXT;
ALTER TABLE sessions ADD COLUMN workflow_stage_id TEXT;

CREATE INDEX IF NOT EXISTS idx_sessions_workflow_run
    ON sessions(workflow_run_id);

CREATE TABLE IF NOT EXISTS workflow_runs (
    workflow_run_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    harness_name TEXT NOT NULL,
    workflow_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    goal_prompt TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('running', 'waiting_gate', 'completed', 'failed', 'cancelled')),
    dag_snapshot_json TEXT NOT NULL,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_workflow_runs_workspace_updated
    ON workflow_runs(workspace_id, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS workflow_stage_runs (
    workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(workflow_run_id) ON DELETE CASCADE,
    stage_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    stage_kind TEXT NOT NULL CHECK (stage_kind IN ('agent', 'human_gate')),
    driver_id TEXT NOT NULL,
    harness_name TEXT,
    role TEXT,
    status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'waiting_gate', 'completed', 'failed', 'skipped', 'cancelled')),
    depends_on_json TEXT NOT NULL,
    session_id TEXT REFERENCES sessions(session_id) ON DELETE SET NULL,
    worktree_path TEXT,
    active_attention_id TEXT,
    output_summary TEXT,
    last_error TEXT,
    started_at_ms INTEGER,
    finished_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (workflow_run_id, stage_id)
);

CREATE INDEX IF NOT EXISTS idx_workflow_stage_runs_session
    ON workflow_stage_runs(session_id);

CREATE TABLE IF NOT EXISTS session_compactions (
    compaction_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    turn_id TEXT,
    trigger_kind TEXT NOT NULL CHECK (trigger_kind IN ('auto_threshold', 'manual')),
    strategy TEXT NOT NULL CHECK (strategy IN ('sliding_window', 'structured_summary')),
    compactor_model TEXT,
    tokens_before INTEGER NOT NULL,
    tokens_after INTEGER NOT NULL,
    evicted_messages_count INTEGER NOT NULL,
    pinned_files_json TEXT NOT NULL,
    scratch_files_json TEXT NOT NULL,
    summary_text TEXT NOT NULL,
    seq_id INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_session_compactions_session_created
    ON session_compactions(session_id, created_at_ms ASC);

-- OS キーリングに登録されたカスタムプロバイダ識別子の公開メタデータ台帳（秘密値は一切保存しない）
CREATE TABLE IF NOT EXISTS provider_key_registry (
    provider_id TEXT PRIMARY KEY NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 64),
    updated_at_ms INTEGER NOT NULL
);

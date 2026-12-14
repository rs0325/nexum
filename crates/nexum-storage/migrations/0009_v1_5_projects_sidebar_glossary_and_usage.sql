-- Nexum v1.5 (M11): 論理プロジェクト・サイドバー順序/折り畳み・手動完了タブ・4スコープ辞書・使用量集計インデックス・思考レベル/稼働時刻

-- 1. ワークスペース横断の論理プロジェクト台帳
CREATE TABLE IF NOT EXISTS projects (
    project_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    color TEXT,
    description TEXT,
    sort_order INTEGER NOT NULL DEFAULT 0,
    is_collapsed INTEGER NOT NULL DEFAULT 0 CHECK (is_collapsed IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_projects_sort_order
    ON projects(sort_order ASC, created_at_ms ASC, project_id ASC);

-- 2. workspaces: サイドバー表示順と折り畳み状態（初期値 sort_order = 0 で v1.4 表示順と 100% 互換）
ALTER TABLE workspaces ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
ALTER TABLE workspaces ADD COLUMN is_collapsed INTEGER NOT NULL DEFAULT 0
    CHECK (is_collapsed IN (0, 1));

CREATE INDEX IF NOT EXISTS idx_workspaces_sort_order
    ON workspaces(sort_order ASC, updated_at_ms DESC, workspace_id ASC);

-- 3. sessions: 論理プロジェクト割当（プロジェクト削除時は NULL 退避）、スコープ別順序、手動完了日時、思考レベル、ターン稼働時刻
-- 注: model_override カラムは 0001_init.sql で既に定義済み。
ALTER TABLE sessions ADD COLUMN project_id TEXT
    REFERENCES projects(project_id) ON DELETE SET NULL;
ALTER TABLE sessions ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN project_sort_order INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN completed_at_ms INTEGER;
ALTER TABLE sessions ADD COLUMN reasoning_effort TEXT;
ALTER TABLE sessions ADD COLUMN last_turn_started_at_ms INTEGER;
ALTER TABLE sessions ADD COLUMN last_output_at_ms INTEGER;

CREATE INDEX IF NOT EXISTS idx_sessions_workspace_active_order
    ON sessions(workspace_id, completed_at_ms, sort_order ASC, updated_at_ms DESC, session_id ASC);

CREATE INDEX IF NOT EXISTS idx_sessions_project_active_order
    ON sessions(project_id, completed_at_ms, project_sort_order ASC, updated_at_ms DESC, session_id ASC);

-- 4. glossary_entries: 2 スコープ (global / workspace) から 4 スコープ (global / project / workspace / session) へ拡張
CREATE TABLE glossary_entries_v15 (
    entry_id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT REFERENCES projects(project_id) ON DELETE CASCADE,
    workspace_id TEXT REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    session_id TEXT REFERENCES sessions(session_id) ON DELETE CASCADE,
    scope_key TEXT NOT NULL,
    term TEXT NOT NULL,
    term_key TEXT NOT NULL,
    aliases_json TEXT NOT NULL DEFAULT '[]',
    expansion TEXT,
    summary TEXT NOT NULL,
    context_note TEXT,
    category TEXT NOT NULL DEFAULT 'custom',
    extra_senses_json TEXT NOT NULL DEFAULT '[]',
    source TEXT NOT NULL CHECK (source IN ('manual', 'agent_cache', 'imported')),
    agent_driver_id TEXT,
    agent_model TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    CHECK (
        (project_id IS NULL AND workspace_id IS NULL AND session_id IS NULL AND scope_key = 'global')
        OR (project_id IS NOT NULL AND workspace_id IS NULL AND session_id IS NULL AND scope_key = 'proj:' || project_id)
        OR (project_id IS NULL AND workspace_id IS NOT NULL AND session_id IS NULL AND scope_key = 'ws:' || workspace_id)
        OR (project_id IS NULL AND workspace_id IS NULL AND session_id IS NOT NULL AND scope_key = 'sess:' || session_id)
    ),
    UNIQUE (scope_key, term_key)
);

INSERT INTO glossary_entries_v15 (
    entry_id, project_id, workspace_id, session_id, scope_key, term, term_key,
    aliases_json, expansion, summary, context_note, category, extra_senses_json,
    source, agent_driver_id, agent_model, created_at_ms, updated_at_ms
)
SELECT
    entry_id, NULL, workspace_id, NULL, scope_key, term, term_key,
    aliases_json, expansion, summary, context_note, category, extra_senses_json,
    source, agent_driver_id, agent_model, created_at_ms, updated_at_ms
FROM glossary_entries;

DROP TABLE glossary_entries;
ALTER TABLE glossary_entries_v15 RENAME TO glossary_entries;

CREATE INDEX IF NOT EXISTS idx_glossary_entries_scope_updated
    ON glossary_entries(scope_key, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_glossary_entries_project
    ON glossary_entries(project_id) WHERE project_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_glossary_entries_workspace
    ON glossary_entries(workspace_id) WHERE workspace_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_glossary_entries_session
    ON glossary_entries(session_id) WHERE session_id IS NOT NULL;

-- 5. session_events: 使用量・コスト・ターン数集計用部分インデックス（v1.0〜v1.4 既存履歴も即時高速集計）
CREATE INDEX IF NOT EXISTS idx_session_events_usage_reported
    ON session_events(created_at_ms ASC, session_id ASC)
    WHERE event_kind = 'usage_reported';

CREATE INDEX IF NOT EXISTS idx_session_events_turn_started
    ON session_events(session_id ASC, created_at_ms ASC)
    WHERE event_kind = 'turn_started';

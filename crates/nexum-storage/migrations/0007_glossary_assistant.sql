-- Nexum v1.2 (Feature 2): 略語・専門用語ハイブリッドアシスト（カスタム辞書・AI調査キャッシュ・専用エージェント設定）

-- 1. グローバル辞書 (workspace_id IS NULL, scope_key = 'global') および
--    ワークスペース辞書 / AI調査キャッシュ (workspace_id = '<ws_id>', scope_key = 'ws:<ws_id>')
CREATE TABLE IF NOT EXISTS glossary_entries (
    entry_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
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
        (workspace_id IS NULL AND scope_key = 'global')
        OR (workspace_id IS NOT NULL AND scope_key = 'ws:' || workspace_id)
    ),
    UNIQUE (scope_key, term_key)
);

CREATE INDEX IF NOT EXISTS idx_glossary_entries_scope_updated
    ON glossary_entries(scope_key, updated_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_glossary_entries_workspace
    ON glossary_entries(workspace_id);

-- 2. 略語アシスト表示設定 & 任意クリック起動の専用調査エージェント設定（単一行）
CREATE TABLE IF NOT EXISTS glossary_settings (
    singleton_id INTEGER PRIMARY KEY NOT NULL CHECK (singleton_id = 1),
    annotations_enabled INTEGER NOT NULL DEFAULT 1,
    highlight_unknown_acronyms INTEGER NOT NULL DEFAULT 1,
    auto_extract_conversation INTEGER NOT NULL DEFAULT 1,
    agent_enabled INTEGER NOT NULL DEFAULT 0,
    driver_id TEXT,
    model_override TEXT,
    harness_name TEXT,
    auto_cache INTEGER NOT NULL DEFAULT 1,
    max_context_chars INTEGER NOT NULL DEFAULT 300
        CHECK (max_context_chars BETWEEN 80 AND 400),
    timeout_secs INTEGER NOT NULL DEFAULT 25
        CHECK (timeout_secs BETWEEN 5 AND 60),
    updated_at_ms INTEGER NOT NULL
);

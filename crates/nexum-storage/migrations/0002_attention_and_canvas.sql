-- Nexum M2-2 Attention Inbox・Workflow Edges・Canvas Layouts スキーマ

CREATE TABLE IF NOT EXISTS attention_items (
    attention_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    turn_id TEXT,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    title TEXT NOT NULL,
    description TEXT,
    payload_json TEXT,
    options_json TEXT NOT NULL DEFAULT '[]',
    blocked_downstream_count INTEGER NOT NULL DEFAULT 0,
    resolution_summary TEXT,
    created_at_ms INTEGER NOT NULL,
    resolved_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_attention_priority
    ON attention_items(status, blocked_downstream_count DESC, created_at_ms ASC, attention_id ASC);

CREATE INDEX IF NOT EXISTS idx_attention_workspace_priority
    ON attention_items(workspace_id, status, blocked_downstream_count DESC, created_at_ms ASC, attention_id ASC);

CREATE INDEX IF NOT EXISTS idx_attention_session_status
    ON attention_items(session_id, status);

CREATE TABLE IF NOT EXISTS workflow_edges (
    edge_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    source_node_id TEXT NOT NULL,
    target_node_id TEXT NOT NULL,
    source_session_id TEXT REFERENCES sessions(session_id) ON DELETE CASCADE,
    target_session_id TEXT REFERENCES sessions(session_id) ON DELETE CASCADE,
    edge_kind TEXT NOT NULL,
    label TEXT,
    created_at_ms INTEGER NOT NULL,
    CHECK (source_node_id <> target_node_id),
    UNIQUE (workspace_id, source_node_id, target_node_id, edge_kind)
);

CREATE INDEX IF NOT EXISTS idx_workflow_edges_workspace
    ON workflow_edges(workspace_id, created_at_ms ASC, edge_id ASC);

CREATE TABLE IF NOT EXISTS canvas_layouts (
    workspace_id TEXT PRIMARY KEY NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    positions_json TEXT NOT NULL DEFAULT '{}',
    viewport_json TEXT,
    updated_at_ms INTEGER NOT NULL
);

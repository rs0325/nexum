-- Nexum M1-2 初期スキーマ（SQLite WAL + FTS5 + seq_id イベントログ）

CREATE TABLE IF NOT EXISTS workspaces (
    workspace_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    root_path TEXT NOT NULL UNIQUE,
    is_git_repo INTEGER NOT NULL DEFAULT 0,
    dock_layout_json TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    driver_id TEXT NOT NULL,
    external_session_id TEXT,
    parent_session_id TEXT REFERENCES sessions(session_id) ON DELETE SET NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    target_json TEXT NOT NULL,
    worktree_path TEXT,
    model_override TEXT,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sessions_workspace_updated
    ON sessions(workspace_id, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS session_events (
    seq_id INTEGER PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    turn_id TEXT,
    event_kind TEXT NOT NULL,
    event_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_session_events_session_seq
    ON session_events(session_id, seq_id ASC);

-- セッション・ワークスペース削除（ON DELETE CASCADE）後も MAX(seq_id) 水位が
-- 逆行しないよう、ws_replay_log にはあえて外部キー制約を設けない。
CREATE TABLE IF NOT EXISTS ws_replay_log (
    seq_id INTEGER PRIMARY KEY NOT NULL,
    session_id TEXT,
    envelope_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS session_messages (
    message_id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    seq_id INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_session_messages_session_seq
    ON session_messages(session_id, seq_id ASC);

CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts USING fts5(
    content,
    session_id UNINDEXED,
    turn_id UNINDEXED,
    role UNINDEXED,
    content='session_messages',
    content_rowid='message_id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS trg_session_messages_ai
AFTER INSERT ON session_messages
BEGIN
    INSERT INTO session_messages_fts(rowid, content, session_id, turn_id, role)
    VALUES (new.message_id, new.content, new.session_id, new.turn_id, new.role);
END;

CREATE TRIGGER IF NOT EXISTS trg_session_messages_ad
AFTER DELETE ON session_messages
BEGIN
    INSERT INTO session_messages_fts(session_messages_fts, rowid, content, session_id, turn_id, role)
    VALUES ('delete', old.message_id, old.content, old.session_id, old.turn_id, old.role);
END;

CREATE TRIGGER IF NOT EXISTS trg_session_messages_au
AFTER UPDATE ON session_messages
BEGIN
    INSERT INTO session_messages_fts(session_messages_fts, rowid, content, session_id, turn_id, role)
    VALUES ('delete', old.message_id, old.content, old.session_id, old.turn_id, old.role);
    INSERT INTO session_messages_fts(rowid, content, session_id, turn_id, role)
    VALUES (new.message_id, new.content, new.session_id, new.turn_id, new.role);
END;

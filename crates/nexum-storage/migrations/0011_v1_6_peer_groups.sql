-- Nexum v1.6 デスクトップ PC グループ接続スキーマ

CREATE TABLE IF NOT EXISTS peer_local_identity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    peer_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS peer_groups (
    group_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'member')),
    coordinator_url TEXT NOT NULL,
    public_url TEXT,
    lan_enabled INTEGER NOT NULL DEFAULT 0,
    lan_port INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS peer_group_members (
    group_id TEXT NOT NULL REFERENCES peer_groups(group_id) ON DELETE CASCADE,
    peer_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'member')),
    token_hash TEXT,
    revoked_at_ms INTEGER,
    last_seen_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (group_id, peer_id)
);

CREATE INDEX IF NOT EXISTS idx_peer_group_members_token_hash
    ON peer_group_members(group_id, token_hash)
    WHERE token_hash IS NOT NULL AND revoked_at_ms IS NULL;

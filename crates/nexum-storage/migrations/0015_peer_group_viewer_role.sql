-- Peer Group メンバーへ読み取り専用 Viewer ロールを追加する（peer_groups.role は据え置き）。

CREATE TABLE peer_group_members_v15 (
    group_id TEXT NOT NULL REFERENCES peer_groups(group_id) ON DELETE CASCADE,
    peer_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'member', 'viewer')),
    token_hash TEXT,
    revoked_at_ms INTEGER,
    last_seen_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (group_id, peer_id)
);

INSERT INTO peer_group_members_v15 (
    group_id, peer_id, display_name, role, token_hash,
    revoked_at_ms, last_seen_at_ms, created_at_ms
)
SELECT
    group_id, peer_id, display_name, role, token_hash,
    revoked_at_ms, last_seen_at_ms, created_at_ms
FROM peer_group_members;

DROP TABLE peer_group_members;

ALTER TABLE peer_group_members_v15 RENAME TO peer_group_members;

CREATE INDEX IF NOT EXISTS idx_peer_group_members_token_hash
    ON peer_group_members(group_id, token_hash)
    WHERE token_hash IS NOT NULL AND revoked_at_ms IS NULL;

-- v1.2: nexum-worker デタッチ分離・欠損ゼロ再送カーソル管理

ALTER TABLE sessions ADD COLUMN active_worker_id TEXT;
ALTER TABLE sessions ADD COLUMN last_acked_worker_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN active_turn_id TEXT;

CREATE INDEX IF NOT EXISTS idx_sessions_active_worker_id
    ON sessions(active_worker_id)
    WHERE active_worker_id IS NOT NULL;

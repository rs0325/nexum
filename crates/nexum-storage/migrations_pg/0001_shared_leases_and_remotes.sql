-- Nexum M4 (0.5): PostgreSQL 共有台帳モード用 DDL（自己完結・PostgreSqlDialect 準拠）
-- ローカル SQLite の workspaces / sessions テーブルへは外部キー参照せず、nullable TEXT として保持する。

CREATE TABLE IF NOT EXISTS remote_targets (
    target_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT,
    name TEXT NOT NULL,
    transport_kind TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL DEFAULT 22,
    default_os_user TEXT NOT NULL,
    allow_subscopes INTEGER NOT NULL DEFAULT 0,
    default_conflict_policy TEXT NOT NULL DEFAULT 'auto_queue',
    default_ttl_ms BIGINT NOT NULL DEFAULT 1800000,
    default_grace_period_ms BIGINT NOT NULL DEFAULT 30000,
    auth_config_json TEXT NOT NULL,
    host_key_policy_json TEXT NOT NULL,
    jump_target_id TEXT REFERENCES remote_targets(target_id) ON DELETE SET NULL,
    proxy_command_json TEXT NOT NULL DEFAULT '[]',
    cloud_preset_id TEXT,
    cloud_params_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    CHECK (port BETWEEN 1 AND 65535),
    CHECK (allow_subscopes IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_remote_targets_workspace
    ON remote_targets(workspace_id, updated_at_ms DESC, target_id ASC);

-- (target_id, os_user) 単位の単調増加フェンシングエポック正本 兼 SELECT ... FOR UPDATE 行ロックアンカー
CREATE TABLE IF NOT EXISTS lease_fencing_counters (
    target_id TEXT NOT NULL REFERENCES remote_targets(target_id) ON DELETE CASCADE,
    os_user TEXT NOT NULL,
    last_epoch BIGINT NOT NULL DEFAULT 0,
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (target_id, os_user),
    CHECK (last_epoch >= 0)
);

CREATE TABLE IF NOT EXISTS leases (
    lease_id TEXT PRIMARY KEY NOT NULL,
    target_id TEXT NOT NULL REFERENCES remote_targets(target_id) ON DELETE CASCADE,
    os_user TEXT NOT NULL,
    scope TEXT NOT NULL,
    state TEXT NOT NULL,
    lease_epoch BIGINT NOT NULL DEFAULT 0,
    queue_order BIGINT NOT NULL,
    owner_daemon_id TEXT NOT NULL,
    workspace_id TEXT,
    session_id TEXT,
    holder_label TEXT NOT NULL,
    conflict_policy TEXT NOT NULL,
    conflict_attention_id TEXT,
    ttl_ms BIGINT NOT NULL,
    grace_period_ms BIGINT NOT NULL,
    acquired_at_ms BIGINT,
    heartbeat_at_ms BIGINT,
    expires_at_ms BIGINT,
    grace_until_ms BIGINT,
    ended_at_ms BIGINT,
    end_reason TEXT,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    CHECK (state IN ('queued', 'active', 'grace_period', 'expired', 'released', 'revoked'))
);

CREATE INDEX IF NOT EXISTS idx_leases_principal_state_queue
    ON leases(target_id, os_user, state, queue_order ASC, lease_id ASC);

CREATE INDEX IF NOT EXISTS idx_leases_expiry_watch
    ON leases(state, expires_at_ms ASC, grace_until_ms ASC);

CREATE INDEX IF NOT EXISTS idx_leases_session
    ON leases(session_id, state);

-- ターゲット削除後も監査証跡を保持できるよう target_id に ON DELETE CASCADE は付けない
CREATE TABLE IF NOT EXISTS remote_audit_logs (
    audit_id TEXT PRIMARY KEY NOT NULL,
    target_id TEXT NOT NULL,
    os_user TEXT NOT NULL,
    scope TEXT NOT NULL,
    lease_id TEXT,
    lease_epoch BIGINT,
    workspace_id TEXT,
    session_id TEXT,
    action TEXT NOT NULL,
    summary_masked TEXT NOT NULL,
    outcome TEXT NOT NULL,
    duration_ms BIGINT,
    created_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_remote_audit_target_time
    ON remote_audit_logs(target_id, created_at_ms DESC, audit_id ASC);

CREATE INDEX IF NOT EXISTS idx_remote_audit_lease_time
    ON remote_audit_logs(lease_id, created_at_ms DESC);

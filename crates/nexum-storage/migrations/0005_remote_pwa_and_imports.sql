-- Nexum M5 (0.6): スマホ遠隔 PWA・QR ペアリング・WebAuthn Passkey・VAPID Web Push・セッション移植

-- 1. ワンタイム QR ペアリング台帳（60 秒有効・単回使用・CSPRNG 256-bit トークンの SHA-256 のみ保存）
CREATE TABLE IF NOT EXISTS remote_pairing_tokens (
    pairing_id TEXT PRIMARY KEY NOT NULL,
    token_sha256 TEXT NOT NULL UNIQUE,
    rp_id TEXT NOT NULL,
    rp_origin TEXT NOT NULL,
    device_label_hint TEXT,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    redeemed_at_ms INTEGER,
    registration_ticket_sha256 TEXT UNIQUE,
    ticket_expires_at_ms INTEGER,
    ticket_consumed_at_ms INTEGER,
    completed_device_id TEXT
);

CREATE INDEX IF NOT EXISTS idx_remote_pairing_expires
    ON remote_pairing_tokens(expires_at_ms);

-- 2. WebAuthn ワンタイム Challenge 台帳（登録・ログイン共通、原子的単回消費）
CREATE TABLE IF NOT EXISTS webauthn_challenges (
    challenge_id TEXT PRIMARY KEY NOT NULL,
    ceremony_kind TEXT NOT NULL CHECK (ceremony_kind IN ('register', 'login')),
    challenge_b64url TEXT NOT NULL UNIQUE,
    rp_id TEXT NOT NULL,
    rp_origin TEXT NOT NULL,
    pairing_id TEXT REFERENCES remote_pairing_tokens(pairing_id) ON DELETE CASCADE,
    user_handle TEXT NOT NULL,
    device_name TEXT,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    consumed_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_webauthn_challenges_expires
    ON webauthn_challenges(expires_at_ms);

-- 3. 登録済み Passkey 端末台帳
CREATE TABLE IF NOT EXISTS passkey_credentials (
    device_id TEXT PRIMARY KEY NOT NULL,
    credential_id TEXT NOT NULL UNIQUE,
    user_handle TEXT NOT NULL,
    public_key_cose BLOB NOT NULL,
    public_key_sec1 BLOB NOT NULL,
    sign_count INTEGER NOT NULL DEFAULT 0,
    aaguid TEXT NOT NULL,
    transports_json TEXT NOT NULL DEFAULT '[]',
    device_name TEXT NOT NULL,
    rp_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    last_used_at_ms INTEGER,
    revoked_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_passkey_credentials_active
    ON passkey_credentials(revoked_at_ms, created_at_ms DESC);

-- 4. リモート HttpOnly Cookie セッション台帳（端末失効時に即時無効化）
CREATE TABLE IF NOT EXISTS remote_sessions (
    remote_session_id TEXT PRIMARY KEY NOT NULL,
    session_token_sha256 TEXT NOT NULL UNIQUE,
    device_id TEXT NOT NULL REFERENCES passkey_credentials(device_id) ON DELETE CASCADE,
    created_at_ms INTEGER NOT NULL,
    last_seen_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    revoked_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_remote_sessions_device_active
    ON remote_sessions(device_id, revoked_at_ms);

-- 5. VAPID 公開メタデータ（単一行、秘密鍵は SecretStore / 0o600 ファイルに分離保存）
CREATE TABLE IF NOT EXISTS push_vapid_meta (
    singleton_id INTEGER PRIMARY KEY NOT NULL CHECK (singleton_id = 1),
    public_key_b64url TEXT NOT NULL,
    subject TEXT NOT NULL,
    secret_storage_kind TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    rotated_at_ms INTEGER NOT NULL
);

-- 6. Web Push 購読台帳（410 Gone / 404 Not Found 自動削除、端末失効時連動削除）
CREATE TABLE IF NOT EXISTS push_subscriptions (
    subscription_id TEXT PRIMARY KEY NOT NULL,
    device_id TEXT REFERENCES passkey_credentials(device_id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL UNIQUE,
    p256dh_b64url TEXT NOT NULL,
    auth_b64url TEXT NOT NULL,
    enabled_kinds_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    last_success_at_ms INTEGER,
    last_failure_reason TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_push_subscriptions_device
    ON push_subscriptions(device_id);

-- 7. 補助 Webhook 設定台帳（生 URL / トークンは SecretStore に保持し、DB にはマスク済み URL のみ保持）
CREATE TABLE IF NOT EXISTS push_webhooks (
    webhook_id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('discord', 'slack', 'ntfy')),
    name TEXT NOT NULL,
    masked_url TEXT NOT NULL,
    secret_ref TEXT NOT NULL UNIQUE,
    enabled INTEGER NOT NULL DEFAULT 1,
    enabled_kinds_json TEXT NOT NULL,
    last_status_code INTEGER,
    last_delivery_at_ms INTEGER,
    last_error_redacted TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

-- 8. セッション移植（インポート）履歴・重複防止・ネイティブ再開メタデータ
CREATE TABLE IF NOT EXISTS imported_sessions (
    import_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL UNIQUE REFERENCES sessions(session_id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    source_kind TEXT NOT NULL,
    source_session_key TEXT NOT NULL,
    source_file_sha256 TEXT NOT NULL,
    source_display_hint TEXT NOT NULL,
    upstream_session_id TEXT,
    native_resume_supported INTEGER NOT NULL DEFAULT 0,
    native_resume_driver_id TEXT,
    imported_turn_count INTEGER NOT NULL,
    imported_message_count INTEGER NOT NULL,
    imported_event_count INTEGER NOT NULL,
    imported_at_ms INTEGER NOT NULL,
    UNIQUE (workspace_id, source_session_key)
);

CREATE INDEX IF NOT EXISTS idx_imported_sessions_workspace
    ON imported_sessions(workspace_id, imported_at_ms DESC);

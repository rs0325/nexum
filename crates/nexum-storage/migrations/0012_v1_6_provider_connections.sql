-- Nexum v1.6 プロバイダー接続設定スキーマ

CREATE TABLE IF NOT EXISTS provider_connections (
    provider_id TEXT PRIMARY KEY NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    display_name TEXT,
    binary_path TEXT,
    home_dir TEXT,
    usage_access_enabled INTEGER NOT NULL DEFAULT 1,
    endpoint_override TEXT,
    updated_at_ms INTEGER NOT NULL
);

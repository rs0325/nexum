-- クライアント専用 Member 端末を識別するフラグを追加する（既存行は既定値 0 = false）。
ALTER TABLE peer_group_members ADD COLUMN is_client_only INTEGER NOT NULL DEFAULT 0;

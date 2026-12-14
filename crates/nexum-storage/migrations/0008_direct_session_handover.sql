-- Nexum v1.3: ダイレクトセッション自己引継ぎ (Direct Self-Handover) 永続化・インポート継続メタデータ拡張

-- 1. sessions: 初回ターン送信時に自身のインポート済み履歴 (seq_id <= self_handover_upto_seq_id) を
--    最大 32 KiB 前置注入するための水位カーソル（NULL = 非対象または注入完了済み）
ALTER TABLE sessions ADD COLUMN self_handover_upto_seq_id INTEGER;

-- 2. imported_sessions: 選択された継続方式と元プロバイダヒント・全体重複照会インデックス
ALTER TABLE imported_sessions ADD COLUMN continuation_mode TEXT NOT NULL DEFAULT 'read_only_archive'
    CHECK (continuation_mode IN ('native_resume', 'direct_handover', 'read_only_archive'));
ALTER TABLE imported_sessions ADD COLUMN source_provider_hint TEXT;

CREATE INDEX IF NOT EXISTS idx_imported_sessions_session_key
    ON imported_sessions(source_session_key);

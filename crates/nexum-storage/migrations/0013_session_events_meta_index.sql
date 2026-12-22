-- session_events 降順メタデータ探索（list_session_events_raw の tail_items 境界計算）用カバリングインデックス
CREATE INDEX IF NOT EXISTS idx_session_events_meta_desc
    ON session_events(session_id, seq_id DESC, turn_id, event_kind);

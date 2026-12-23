-- v1.6 拡張: PC グループ接続のマルチエンドポイント候補 URL 永続化。
ALTER TABLE peer_groups ADD COLUMN candidate_urls_json TEXT NOT NULL DEFAULT '[]';

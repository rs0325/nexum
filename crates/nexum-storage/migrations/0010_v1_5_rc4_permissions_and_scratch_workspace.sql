-- v1.5 RC4: セッションアクセス権モードおよびワークスペースなし（Scratch）対応
ALTER TABLE sessions ADD COLUMN permission_mode TEXT NOT NULL DEFAULT 'approval_required';
ALTER TABLE workspaces ADD COLUMN is_scratch INTEGER NOT NULL DEFAULT 0;

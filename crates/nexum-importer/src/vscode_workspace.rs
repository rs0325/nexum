//! VS Code / Cursor ワークスペースストレージ共通補助骨格（Wave 2 で本実装）。

use std::path::{Path, PathBuf};

/// `workspace.json` の `folder` URI からローカルパスを解決する共通補助の予約エントリ。
pub fn resolve_vscode_workspace_folder(_workspace_dir: &Path) -> Option<PathBuf> {
    None
}

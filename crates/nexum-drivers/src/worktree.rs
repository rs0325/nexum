//! Git worktree 非同期ラッパーモジュール。
//!
//! `libgit2` を使用せず、システム `git` CLI をシェル非経由・非同期実行する。
//! すべての実行に対して `CREATE_NO_WINDOW`（Windows）・`kill_on_drop(true)`・
//! タイムアウト・`GIT_TERMINAL_PROMPT=0`・`LC_ALL=C` を強制し、
//! 引数分離（`--`）と `<worktrees_root>/<workspace_id>` へのパス閉じ込めを検証する。

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use nexum_contracts::{ErrorCode, WorktreeInfo};
use nexum_core::security::{strip_windows_verbatim_prefix, validate_git_branch_name};
use tokio::process::Command;

/// Git CLI 実行の既定タイムアウト（30 秒）。
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_WORKTREE_SLUG_LEN: usize = 64;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Git worktree 操作エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeError {
    InvalidBranchName(String),
    InvalidBaseRef(String),
    InvalidWorkspaceId(String),
    NotGitRepository(String),
    PathDenied(String),
    CannotRemoveMainWorktree(String),
    WorktreeNotFound(String),
    Timeout {
        command: String,
        timeout_secs: u64,
    },
    GitFailed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },
    Io(String),
}

impl WorktreeError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidBranchName(_)
            | Self::InvalidBaseRef(_)
            | Self::InvalidWorkspaceId(_)
            | Self::CannotRemoveMainWorktree(_) => ErrorCode::InvalidParams,
            Self::PathDenied(_) => ErrorCode::PathDenied,
            Self::WorktreeNotFound(_) => ErrorCode::NotFound,
            Self::NotGitRepository(_)
            | Self::Timeout { .. }
            | Self::GitFailed { .. }
            | Self::Io(_) => ErrorCode::GitOperationFailed,
        }
    }
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBranchName(name) => write!(f, "invalid git branch name: {name}"),
            Self::InvalidBaseRef(base_ref) => write!(f, "invalid git base_ref: {base_ref}"),
            Self::InvalidWorkspaceId(id) => write!(f, "invalid workspace_id: {id}"),
            Self::NotGitRepository(path) => write!(f, "not a git repository: {path}"),
            Self::PathDenied(path) => {
                write!(f, "worktree path is outside allowed boundary: {path}")
            }
            Self::CannotRemoveMainWorktree(path) => {
                write!(f, "cannot remove main git worktree: {path}")
            }
            Self::WorktreeNotFound(path) => write!(f, "git worktree not found: {path}"),
            Self::Timeout {
                command,
                timeout_secs,
            } => write!(f, "git command timed out after {timeout_secs}s: {command}"),
            Self::GitFailed {
                command,
                code,
                stderr,
            } => write!(
                f,
                "git command failed (code={code:?}): {command}: {}",
                stderr.trim()
            ),
            Self::Io(msg) => write!(f, "worktree I/O error: {msg}"),
        }
    }
}

impl std::error::Error for WorktreeError {}

/// システム `git` CLI を非同期ラップする worktree マネージャ。
#[derive(Debug, Clone)]
pub struct GitWorktreeManager {
    timeout: Duration,
}

impl Default for GitWorktreeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl GitWorktreeManager {
    /// 既定タイムアウト（30 秒）で `GitWorktreeManager` を生成する。
    pub fn new() -> Self {
        Self {
            timeout: DEFAULT_GIT_TIMEOUT,
        }
    }

    /// 任意のタイムアウトを指定して `GitWorktreeManager` を生成する。
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// 指定ディレクトリが Git リポジトリの作業ツリー内かどうかを判定する。
    pub async fn is_git_repository(&self, root: &Path) -> Result<bool, WorktreeError> {
        if root.as_os_str().is_empty() || !root.is_dir() {
            return Ok(false);
        }

        let output = self
            .run_git(
                root,
                &[OsStr::new("rev-parse"), OsStr::new("--is-inside-work-tree")],
            )
            .await?;

        if !output.status.success() {
            return Ok(false);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.trim() == "true")
    }

    /// リポジトリに紐づく全 worktree 一覧を取得する。
    pub async fn list_worktrees(
        &self,
        repo_root: &Path,
    ) -> Result<Vec<WorktreeInfo>, WorktreeError> {
        if !self.is_git_repository(repo_root).await? {
            return Err(WorktreeError::NotGitRepository(
                repo_root.to_string_lossy().into_owned(),
            ));
        }

        let output = self
            .run_git(
                repo_root,
                &[
                    OsStr::new("worktree"),
                    OsStr::new("list"),
                    OsStr::new("--porcelain"),
                ],
            )
            .await?;

        if !output.status.success() {
            return Err(git_failed_error("worktree list --porcelain", &output));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut worktrees = parse_worktree_porcelain(&stdout);
        for wt in &mut worktrees {
            wt.path = normalize_worktree_display_path(&wt.path);
        }
        Ok(worktrees)
    }

    /// `<worktrees_root>/<workspace_id>/<safe_slug>` に新しい Git worktree を作成する。
    pub async fn create_worktree(
        &self,
        repo_root: &Path,
        worktrees_root: &Path,
        workspace_id: &str,
        branch: &str,
        base_ref: Option<&str>,
        create_branch: bool,
    ) -> Result<WorktreeInfo, WorktreeError> {
        validate_workspace_id(workspace_id)?;
        validate_git_branch_name(branch)
            .map_err(|_| WorktreeError::InvalidBranchName(branch.to_owned()))?;
        if let Some(base) = base_ref {
            validate_base_ref(base)?;
        }

        if !self.is_git_repository(repo_root).await? {
            return Err(WorktreeError::NotGitRepository(
                repo_root.to_string_lossy().into_owned(),
            ));
        }

        let workspace_dir = prepare_confined_workspace_dir(worktrees_root, workspace_id)?;
        let slug = safe_worktree_slug(branch);
        let dest_path = choose_unique_dest_path(&workspace_dir, &slug)?;

        // 念のため生成先パスが workspace_dir 直下であることを最終確認
        if dest_path.parent() != Some(workspace_dir.as_path()) {
            return Err(WorktreeError::PathDenied(
                dest_path.to_string_lossy().into_owned(),
            ));
        }

        let mut args: Vec<&OsStr> = vec![OsStr::new("worktree"), OsStr::new("add")];
        if create_branch {
            args.push(OsStr::new("-b"));
            args.push(OsStr::new(branch));
            args.push(OsStr::new("--"));
            args.push(dest_path.as_os_str());
            if let Some(base) = base_ref {
                args.push(OsStr::new(base));
            }
        } else {
            args.push(OsStr::new("--"));
            args.push(dest_path.as_os_str());
            args.push(OsStr::new(branch));
        }

        let output = self.run_git(repo_root, &args).await?;
        if !output.status.success() {
            return Err(git_failed_error("worktree add", &output));
        }

        let canonical_dest =
            normalize_existing_path(&dest_path).unwrap_or_else(|_| dest_path.clone());
        let worktrees = self.list_worktrees(repo_root).await?;
        if let Some(mut found) = worktrees
            .into_iter()
            .find(|wt| paths_equivalent(Path::new(&wt.path), &canonical_dest))
        {
            found.path = canonical_dest.to_string_lossy().into_owned();
            return Ok(found);
        }

        Ok(WorktreeInfo {
            path: canonical_dest.to_string_lossy().into_owned(),
            branch: Some(branch.to_owned()),
            head_commit: None,
            is_main: false,
            is_bare: false,
            is_detached: false,
        })
    }

    /// `<worktrees_root>/<workspace_id>` 配下の管理下 worktree を安全に削除する。
    ///
    /// - `is_main == true` のメイン worktree は必ず拒否する。
    /// - `<worktrees_root>/<workspace_id>` の外側（他ワークスペース配下含む）は
    ///   `WorktreeError::PathDenied` で拒否する。
    pub async fn remove_worktree(
        &self,
        repo_root: &Path,
        worktrees_root: &Path,
        workspace_id: &str,
        worktree_path: &Path,
        force: bool,
    ) -> Result<(), WorktreeError> {
        validate_workspace_id(workspace_id)?;

        let worktrees = self.list_worktrees(repo_root).await?;

        // メイン worktree の削除要求は境界判定より先に明示拒否する
        if let Some(main_wt) = worktrees.iter().find(|wt| wt.is_main)
            && paths_equivalent(Path::new(&main_wt.path), worktree_path)
        {
            return Err(WorktreeError::CannotRemoveMainWorktree(
                worktree_path.to_string_lossy().into_owned(),
            ));
        }

        // 対象パスと許可ディレクトリを正規化し、<worktrees_root>/<workspace_id> 配下へ閉じ込め検証
        let canonical_target = normalize_existing_path(worktree_path)
            .map_err(|_| WorktreeError::PathDenied(worktree_path.to_string_lossy().into_owned()))?;
        let canonical_workspace_dir = resolve_confined_workspace_dir(worktrees_root, workspace_id)?;

        if !is_strictly_inside(&canonical_target, &canonical_workspace_dir) {
            return Err(WorktreeError::PathDenied(
                canonical_target.to_string_lossy().into_owned(),
            ));
        }

        let matched = worktrees
            .iter()
            .find(|wt| paths_equivalent(Path::new(&wt.path), &canonical_target))
            .ok_or_else(|| {
                WorktreeError::WorktreeNotFound(canonical_target.to_string_lossy().into_owned())
            })?;

        if matched.is_main {
            return Err(WorktreeError::CannotRemoveMainWorktree(
                canonical_target.to_string_lossy().into_owned(),
            ));
        }

        let mut args: Vec<&OsStr> = vec![OsStr::new("worktree"), OsStr::new("remove")];
        if force {
            args.push(OsStr::new("--force"));
        }
        args.push(OsStr::new("--"));
        args.push(canonical_target.as_os_str());

        let output = self.run_git(repo_root, &args).await?;
        if !output.status.success() {
            return Err(git_failed_error("worktree remove", &output));
        }

        Ok(())
    }

    async fn run_git(&self, repo_root: &Path, args: &[&OsStr]) -> Result<Output, WorktreeError> {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.quotePath=false"]);
        cmd.arg("-C").arg(repo_root);
        cmd.args(args);
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.env("LC_ALL", "C");
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let command_label = format!(
            "git {}",
            args.iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        );

        let output = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| WorktreeError::Timeout {
                command: command_label.clone(),
                timeout_secs: self.timeout.as_secs(),
            })?
            .map_err(|err| WorktreeError::Io(format!("{command_label}: {err}")))?;

        Ok(output)
    }
}

/// `git worktree list --porcelain` の標準出力を解析する純粋関数。
///
/// 空行区切りの各レコードから `worktree`, `HEAD`, `branch`, `detached`, `bare` を抽出し、
/// 先頭エントリを `is_main = true` として返す。`locked` / `prunable` 行やパス内空白にも対応する。
pub fn parse_worktree_porcelain(output: &str) -> Vec<WorktreeInfo> {
    let mut results = Vec::new();
    let mut current_path: Option<String> = None;
    let mut current_head: Option<String> = None;
    let mut current_branch: Option<String> = None;
    let mut is_bare = false;
    let mut is_detached = false;

    let flush = |results: &mut Vec<WorktreeInfo>,
                 path: &mut Option<String>,
                 head: &mut Option<String>,
                 branch: &mut Option<String>,
                 bare: &mut bool,
                 detached: &mut bool| {
        if let Some(p) = path.take() {
            let is_main = results.is_empty();
            results.push(WorktreeInfo {
                path: p,
                branch: branch.take(),
                head_commit: head.take(),
                is_main,
                is_bare: *bare,
                is_detached: *detached,
            });
            *bare = false;
            *detached = false;
        }
    };

    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            flush(
                &mut results,
                &mut current_path,
                &mut current_head,
                &mut current_branch,
                &mut is_bare,
                &mut is_detached,
            );
            continue;
        }

        if let Some(path) = line.strip_prefix("worktree ") {
            if current_path.is_some() {
                flush(
                    &mut results,
                    &mut current_path,
                    &mut current_head,
                    &mut current_branch,
                    &mut is_bare,
                    &mut is_detached,
                );
            }
            current_path = Some(path.to_owned());
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            let trimmed = head.trim();
            if !trimmed.is_empty() {
                current_head = Some(trimmed.to_owned());
            }
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            let trimmed = branch_ref.trim();
            let stripped = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
            if !stripped.is_empty() {
                current_branch = Some(stripped.to_owned());
            }
        } else if line == "detached" {
            is_detached = true;
        } else if line == "bare" {
            is_bare = true;
        }
        // `locked ...` や `prunable ...` などの追加属性行は安全にスキップする
    }

    flush(
        &mut results,
        &mut current_path,
        &mut current_head,
        &mut current_branch,
        &mut is_bare,
        &mut is_detached,
    );

    results
}

/// `workspace_id` がパストラバーサルや不正文字を含まない安全な識別子であることを検証する。
pub fn validate_workspace_id(workspace_id: &str) -> Result<(), WorktreeError> {
    if workspace_id.is_empty()
        || workspace_id == "."
        || workspace_id == ".."
        || workspace_id.contains("..")
        || workspace_id.contains('/')
        || workspace_id.contains('\\')
        || workspace_id.starts_with('.')
        || workspace_id.ends_with('.')
        || is_windows_reserved_device_name(workspace_id)
        || !workspace_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(WorktreeError::InvalidWorkspaceId(workspace_id.to_owned()));
    }
    Ok(())
}

/// `base_ref`（任意指定のベース参照）の安全性を検証する。
pub fn validate_base_ref(base_ref: &str) -> Result<(), WorktreeError> {
    if base_ref.is_empty()
        || base_ref.starts_with('-')
        || base_ref.starts_with('/')
        || base_ref.ends_with('/')
        || base_ref.starts_with('.')
        || base_ref.ends_with('.')
        || base_ref.ends_with(".lock")
        || base_ref.contains("..")
        || base_ref.contains("//")
        || base_ref.contains("@{")
    {
        return Err(WorktreeError::InvalidBaseRef(base_ref.to_owned()));
    }

    for ch in base_ref.chars() {
        if ch.is_whitespace()
            || ch.is_control()
            || ch == '\x7f'
            || matches!(ch, '\\' | '?' | '*' | '[' | ':' | '<' | '>' | '"' | '|')
        {
            return Err(WorktreeError::InvalidBaseRef(base_ref.to_owned()));
        }
    }

    Ok(())
}

/// ブランチ名から安全なディレクトリ名用の ASCII slug を生成する。
pub fn safe_worktree_slug(branch: &str) -> String {
    let mut slug = String::with_capacity(branch.len().min(MAX_WORKTREE_SLUG_LEN));
    let mut prev_dash = false;

    for ch in branch.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= MAX_WORKTREE_SLUG_LEN {
            break;
        }
    }

    let trimmed = slug.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() || is_windows_reserved_device_name(trimmed) {
        format!("wt-{trimmed}").trim_end_matches('-').to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn prepare_confined_workspace_dir(
    worktrees_root: &Path,
    workspace_id: &str,
) -> Result<PathBuf, WorktreeError> {
    fs::create_dir_all(worktrees_root).map_err(|err| {
        WorktreeError::Io(format!(
            "create worktrees_root {}: {err}",
            worktrees_root.to_string_lossy()
        ))
    })?;
    let canonical_root = normalize_existing_path(worktrees_root)?;

    let workspace_dir = canonical_root.join(workspace_id);
    fs::create_dir_all(&workspace_dir).map_err(|err| {
        WorktreeError::Io(format!(
            "create workspace worktree dir {}: {err}",
            workspace_dir.to_string_lossy()
        ))
    })?;
    let canonical_ws_dir = normalize_existing_path(&workspace_dir)?;

    if !is_strictly_inside(&canonical_ws_dir, &canonical_root) {
        return Err(WorktreeError::PathDenied(
            canonical_ws_dir.to_string_lossy().into_owned(),
        ));
    }

    Ok(canonical_ws_dir)
}

fn resolve_confined_workspace_dir(
    worktrees_root: &Path,
    workspace_id: &str,
) -> Result<PathBuf, WorktreeError> {
    let canonical_root = normalize_existing_path(worktrees_root)
        .map_err(|_| WorktreeError::PathDenied(worktrees_root.to_string_lossy().into_owned()))?;
    let workspace_dir = canonical_root.join(workspace_id);
    let canonical_ws_dir = normalize_existing_path(&workspace_dir)
        .map_err(|_| WorktreeError::PathDenied(workspace_dir.to_string_lossy().into_owned()))?;

    if !is_strictly_inside(&canonical_ws_dir, &canonical_root) {
        return Err(WorktreeError::PathDenied(
            canonical_ws_dir.to_string_lossy().into_owned(),
        ));
    }

    Ok(canonical_ws_dir)
}

fn choose_unique_dest_path(workspace_dir: &Path, slug: &str) -> Result<PathBuf, WorktreeError> {
    let base = workspace_dir.join(slug);
    if base.symlink_metadata().is_err() {
        return Ok(base);
    }

    for suffix in 2..=9999u32 {
        let candidate = workspace_dir.join(format!("{slug}-{suffix}"));
        if candidate.symlink_metadata().is_err() {
            return Ok(candidate);
        }
    }

    Err(WorktreeError::Io(format!(
        "could not allocate unique worktree directory under {}",
        workspace_dir.to_string_lossy()
    )))
}

fn normalize_worktree_display_path(raw: &str) -> String {
    let path = Path::new(raw);
    if let Ok(canonical) = normalize_existing_path(path) {
        return canonical.to_string_lossy().into_owned();
    }

    #[cfg(windows)]
    {
        strip_windows_verbatim_prefix(PathBuf::from(raw.replace('/', "\\")))
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(not(windows))]
    {
        raw.to_owned()
    }
}

fn normalize_existing_path(path: &Path) -> Result<PathBuf, WorktreeError> {
    let canonical = fs::canonicalize(path)
        .map_err(|err| WorktreeError::Io(format!("{}: {err}", path.to_string_lossy())))?;
    Ok(strip_windows_verbatim_prefix(canonical))
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        strip_windows_verbatim_prefix(canonical)
    } else {
        strip_windows_verbatim_prefix(path.to_path_buf())
    }
}

/// Windows パス比較専用の正規化キーを生成する。
///
/// `strip_windows_verbatim_prefix` の 260 文字閾値に依存せず、長さにかかわらず
/// `\\?\UNC\` → `\\`、`\\?\` → `""` を無条件除去し、`/` → `\`、末尾 `\` 除去
/// （ルート `c:\` は維持）、Unicode 小文字化を行う。
#[cfg(any(windows, test))]
fn windows_compare_key(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('/', "\\");
    let stripped = if let Some(rest) = normalized
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| normalized.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        normalized
    };

    let lowered = stripped.to_lowercase();
    let trimmed = lowered.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else if trimmed.is_empty() && lowered.starts_with('\\') {
        "\\".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(any(windows, test))]
fn is_strictly_inside_windows(candidate: &Path, root: &Path) -> bool {
    let cand_key = windows_compare_key(candidate);
    let root_key = windows_compare_key(root);
    if cand_key == root_key {
        return false;
    }

    if root_key.ends_with('\\') {
        cand_key.starts_with(&root_key)
    } else {
        let prefix = format!("{root_key}\\");
        cand_key.starts_with(&prefix)
    }
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    let norm_a = normalize_for_compare(a);
    let norm_b = normalize_for_compare(b);

    #[cfg(windows)]
    {
        windows_compare_key(&norm_a) == windows_compare_key(&norm_b)
    }

    #[cfg(not(windows))]
    {
        norm_a == norm_b
    }
}

fn is_strictly_inside(candidate: &Path, root: &Path) -> bool {
    let norm_candidate = normalize_for_compare(candidate);
    let norm_root = normalize_for_compare(root);

    #[cfg(windows)]
    {
        is_strictly_inside_windows(&norm_candidate, &norm_root)
    }

    #[cfg(not(windows))]
    {
        norm_candidate != norm_root && norm_candidate.starts_with(&norm_root)
    }
}

fn git_failed_error(command: &str, output: &Output) -> WorktreeError {
    WorktreeError::GitFailed {
        command: command.to_owned(),
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelainパーサーがメインとdetachedと空白パスとlockedとprunableを正確に解析する() {
        let sample = "\
worktree /repo/my main repo
HEAD 0123456789abcdef0123456789abcdef01234567
branch refs/heads/develop

worktree /repo/worktrees/ws_1/feat space
HEAD fedcba9876543210fedcba9876543210fedcba98
detached
locked maintenance in progress

worktree /repo/worktrees/ws_1/stale
HEAD 1111111111111111111111111111111111111111
branch refs/heads/feature/issue-14
prunable gitdir file points to non-existent location

worktree /repo/bare.git
bare
";

        let list = parse_worktree_porcelain(sample);
        assert_eq!(list.len(), 4);

        assert_eq!(list[0].path, "/repo/my main repo");
        assert_eq!(list[0].branch.as_deref(), Some("develop"));
        assert_eq!(
            list[0].head_commit.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert!(list[0].is_main);
        assert!(!list[0].is_detached);
        assert!(!list[0].is_bare);

        assert_eq!(list[1].path, "/repo/worktrees/ws_1/feat space");
        assert_eq!(list[1].branch, None);
        assert!(!list[1].is_main);
        assert!(list[1].is_detached);
        assert!(!list[1].is_bare);

        assert_eq!(list[2].path, "/repo/worktrees/ws_1/stale");
        assert_eq!(list[2].branch.as_deref(), Some("feature/issue-14"));
        assert!(!list[2].is_main);
        assert!(!list[2].is_detached);

        assert_eq!(list[3].path, "/repo/bare.git");
        assert!(!list[3].is_main);
        assert!(list[3].is_bare);
    }

    #[test]
    fn workspace_idとbase_refとslugの境界検証が正しく機能する() {
        assert!(validate_workspace_id("ws_abc123").is_ok());
        assert!(validate_workspace_id("ws-1").is_ok());
        for bad_ws in ["", "..", "../escape", "a/b", "a\\b", "ws name", "CON"] {
            assert!(
                matches!(
                    validate_workspace_id(bad_ws),
                    Err(WorktreeError::InvalidWorkspaceId(_))
                ),
                "expected InvalidWorkspaceId for {bad_ws:?}"
            );
        }

        assert!(validate_base_ref("HEAD").is_ok());
        assert!(validate_base_ref("origin/develop").is_ok());
        assert!(validate_base_ref("HEAD~1").is_ok());
        for bad_ref in [
            "",
            "-evil",
            "--upload-pack=x",
            "a..b",
            "HEAD@{0}",
            "bad space",
            "bad\\slash",
            "ref\nline",
        ] {
            assert!(
                matches!(
                    validate_base_ref(bad_ref),
                    Err(WorktreeError::InvalidBaseRef(_))
                ),
                "expected InvalidBaseRef for {bad_ref:?}"
            );
        }

        assert_eq!(safe_worktree_slug("feature/issue-14"), "feature-issue-14");
        assert_eq!(safe_worktree_slug("CON"), "wt-con");
        assert_eq!(safe_worktree_slug("..."), "wt");
    }

    #[test]
    fn windows_260文字境界のverbatimプレフィックス非対称でも比較と包含判定が正確である() {
        let short_parent = r"C:\Worktrees\ws_1";
        let long_segment = "a".repeat(260);
        let long_child_plain = format!(r"{short_parent}\{long_segment}\wt");
        let long_child_verbatim = format!(r"\\?\{long_child_plain}");
        assert!(short_parent.len() < 260);
        assert!(long_child_plain.len() > 260);

        // 親が 260 文字未満（プレフィックスなし）、子が 260 文字以上（\\?\ あり）
        assert!(is_strictly_inside_windows(
            Path::new(&long_child_verbatim),
            Path::new(short_parent),
        ));
        // 逆方向（親に \\?\ あり、子にプレフィックスなし）
        assert!(is_strictly_inside_windows(
            Path::new(&long_child_plain),
            Path::new(&format!(r"\\?\{short_parent}")),
        ));
        // 同一 260 文字超パスで \\?\ 有無が異なっても等価かつ strictly_inside は false
        assert_eq!(
            windows_compare_key(Path::new(&long_child_plain)),
            windows_compare_key(Path::new(&long_child_verbatim)),
        );
        assert!(!is_strictly_inside_windows(
            Path::new(&long_child_verbatim),
            Path::new(&long_child_plain),
        ));

        // 兄弟プレフィックス衝突（ws_1 vs ws_10）を誤って包含と判定しない
        assert!(!is_strictly_inside_windows(
            Path::new(r"\\?\C:\Worktrees\ws_10\wt"),
            Path::new(short_parent),
        ));

        // ルート c:\ と UNC パスとスラッシュ混在・Unicode 小文字化
        assert_eq!(windows_compare_key(Path::new(r"\\?\C:\")), r"c:\");
        assert_eq!(windows_compare_key(Path::new("C:///")), r"c:\");
        assert!(is_strictly_inside_windows(
            Path::new(r"\\?\C:\sub\dir"),
            Path::new(r"C:\"),
        ));
        assert_eq!(
            windows_compare_key(Path::new(r"\\?\UNC\Server\Share\Repo/")),
            r"\\server\share\repo",
        );
        assert_eq!(
            windows_compare_key(Path::new(r"\\?\C:\Übung\Dir/")),
            r"c:\übung\dir",
        );

        #[cfg(windows)]
        {
            assert!(paths_equivalent(
                Path::new(&long_child_plain),
                Path::new(&long_child_verbatim),
            ));
            assert!(is_strictly_inside(
                Path::new(&long_child_verbatim),
                Path::new(short_parent),
            ));
            assert!(!is_strictly_inside(
                Path::new(&long_child_verbatim),
                Path::new(&long_child_plain),
            ));
        }
    }
}

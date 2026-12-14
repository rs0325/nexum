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
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use nexum_contracts::{ErrorCode, WorktreeDiffFileStat, WorktreeDiffResult, WorktreeInfo};
use nexum_core::security::{strip_windows_verbatim_prefix, validate_git_branch_name};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Git CLI 実行の既定タイムアウト（30 秒）。
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// `diff_worktree` が返却する統一 diff テキストの最大バイト数（512 KiB）。
pub const MAX_WORKTREE_DIFF_BYTES: usize = 512 * 1024;

const MAX_WORKTREE_SLUG_LEN: usize = 64;
const MAX_DIFF_STDERR_BYTES: usize = 64 * 1024;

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

/// 指定パスの Git リポジトリ / リンクド worktree 構造の解決結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTopology {
    /// ワークスペース登録先となるメインリポジトリのルート（非 Git 時は対象ディレクトリ自身）。
    pub main_repo_root: PathBuf,
    /// リンクド外部 worktree 内のパスであった場合の worktree トップレベルパス。
    /// メインリポジトリ本体や非 Git ディレクトリの場合は `None`。
    pub worktree_path: Option<PathBuf>,
    /// 指定パスが Git リポジトリの作業ツリー内かどうか。
    pub is_git_repo: bool,
    /// 現在のブランチ名（detached HEAD・未コミット初期状態・非 Git 時は `None`）。
    pub current_branch: Option<String>,
}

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

    /// 指定パス（ファイル・サブディレクトリ・外部リンクド worktree・非 Git・未存在）の
    /// Git トポロジーを解決する。
    ///
    /// - リンクド外部 worktree（T3 Code などが作成する外部 worktree を含む）の場合は、
    ///   メインリポジトリを `main_repo_root`、当該 worktree トップレベルを `worktree_path = Some(...)`
    ///   として分離解決する。
    /// - Bare リポジトリ＋リンクド worktree の場合は bare `.git` を登録対象にせず、
    ///   当該 worktree トップレベルを `main_repo_root` とする。
    /// - 非 Git ディレクトリや未存在パスの場合はエラーにせず `is_git_repo = false` を返す。
    pub async fn resolve_git_topology(&self, path: &Path) -> Result<GitTopology, WorktreeError> {
        if path.as_os_str().is_empty() {
            return Ok(GitTopology {
                main_repo_root: PathBuf::new(),
                worktree_path: None,
                is_git_repo: false,
                current_branch: None,
            });
        }

        let target_dir = match fs::metadata(path) {
            Ok(meta) if meta.is_file() => match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => path.to_path_buf(),
            },
            Ok(meta) if meta.is_dir() => path.to_path_buf(),
            _ => {
                return Ok(GitTopology {
                    main_repo_root: strip_windows_verbatim_prefix(path.to_path_buf()),
                    worktree_path: None,
                    is_git_repo: false,
                    current_branch: None,
                });
            }
        };

        let canonical_dir = normalize_existing_path(&target_dir)
            .unwrap_or_else(|_| strip_windows_verbatim_prefix(target_dir));

        if let Some(fast) = try_resolve_git_topology_fast(&canonical_dir) {
            return Ok(fast);
        }

        self.resolve_git_topology_via_git(&canonical_dir).await
    }

    async fn resolve_git_topology_via_git(
        &self,
        canonical_dir: &Path,
    ) -> Result<GitTopology, WorktreeError> {
        if !self.is_git_repository(canonical_dir).await? {
            return Ok(GitTopology {
                main_repo_root: canonical_dir.to_path_buf(),
                worktree_path: None,
                is_git_repo: false,
                current_branch: None,
            });
        }

        let toplevel = self
            .resolve_toplevel(canonical_dir)
            .await
            .unwrap_or_else(|| canonical_dir.to_path_buf());
        let mut current_branch = self.resolve_current_branch(canonical_dir).await;

        if let Ok(worktrees) = self.list_worktrees(canonical_dir).await
            && !worktrees.is_empty()
        {
            if current_branch.is_none()
                && let Some(matched) = worktrees
                    .iter()
                    .find(|wt| paths_equivalent(Path::new(&wt.path), &toplevel))
            {
                current_branch = matched.branch.clone();
            }

            if let Some(main_wt) = worktrees.iter().find(|wt| wt.is_main) {
                let main_path = Path::new(&main_wt.path);
                if !main_wt.is_bare && main_path.is_dir() {
                    let main_root = normalize_existing_path(main_path)
                        .unwrap_or_else(|_| strip_windows_verbatim_prefix(main_path.to_path_buf()));
                    let worktree_path = if paths_equivalent(&main_root, &toplevel) {
                        None
                    } else {
                        Some(toplevel)
                    };
                    return Ok(GitTopology {
                        main_repo_root: main_root,
                        worktree_path,
                        is_git_repo: true,
                        current_branch,
                    });
                }
                // Bare リポジトリ＋リンクド worktree 構成: bare `.git` ではなく作業ツリーをルートにする
                return Ok(GitTopology {
                    main_repo_root: toplevel,
                    worktree_path: None,
                    is_git_repo: true,
                    current_branch,
                });
            }
        }

        // フォールバック: `git rev-parse --git-common-dir` の親ディレクトリからメインリポを推定
        if let Some(common_dir) = self.resolve_git_common_dir(canonical_dir).await
            && common_dir.file_name().and_then(OsStr::to_str) == Some(".git")
            && let Some(parent) = common_dir.parent()
            && parent.is_dir()
        {
            let main_root = normalize_existing_path(parent)
                .unwrap_or_else(|_| strip_windows_verbatim_prefix(parent.to_path_buf()));
            let worktree_path = if paths_equivalent(&main_root, &toplevel) {
                None
            } else {
                Some(toplevel)
            };
            return Ok(GitTopology {
                main_repo_root: main_root,
                worktree_path,
                is_git_repo: true,
                current_branch,
            });
        }

        Ok(GitTopology {
            main_repo_root: toplevel,
            worktree_path: None,
            is_git_repo: true,
            current_branch,
        })
    }

    async fn resolve_toplevel(&self, dir: &Path) -> Option<PathBuf> {
        let output = self
            .run_git(
                dir,
                &[OsStr::new("rev-parse"), OsStr::new("--show-toplevel")],
            )
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if raw.is_empty() {
            return None;
        }
        let p = PathBuf::from(&raw);
        Some(normalize_existing_path(&p).unwrap_or_else(|_| strip_windows_verbatim_prefix(p)))
    }

    async fn resolve_git_common_dir(&self, dir: &Path) -> Option<PathBuf> {
        let output = self
            .run_git(
                dir,
                &[OsStr::new("rev-parse"), OsStr::new("--git-common-dir")],
            )
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if raw.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(&raw);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            dir.join(candidate)
        };
        Some(
            normalize_existing_path(&resolved)
                .unwrap_or_else(|_| strip_windows_verbatim_prefix(resolved)),
        )
    }

    async fn resolve_current_branch(&self, dir: &Path) -> Option<String> {
        if let Ok(output) = self
            .run_git(
                dir,
                &[
                    OsStr::new("rev-parse"),
                    OsStr::new("--abbrev-ref"),
                    OsStr::new("HEAD"),
                ],
            )
            .await
            && output.status.success()
        {
            let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !branch.is_empty() && branch != "HEAD" {
                return Some(branch);
            }
        }
        if let Ok(output) = self
            .run_git(
                dir,
                &[
                    OsStr::new("symbolic-ref"),
                    OsStr::new("--short"),
                    OsStr::new("HEAD"),
                ],
            )
            .await
            && output.status.success()
        {
            let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !branch.is_empty() {
                return Some(branch);
            }
        }
        None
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

    /// 指定 worktree の差分統計および統一 diff テキスト（最大 512 KiB）を取得する。
    pub async fn diff_worktree(
        &self,
        worktree_path: &Path,
        staged: bool,
    ) -> Result<WorktreeDiffResult, WorktreeError> {
        if !self.is_git_repository(worktree_path).await? {
            return Err(WorktreeError::NotGitRepository(
                worktree_path.to_string_lossy().into_owned(),
            ));
        }

        let mut numstat_args: Vec<&OsStr> = vec![OsStr::new("diff")];
        if staged {
            numstat_args.push(OsStr::new("--cached"));
        }
        numstat_args.extend_from_slice(&[
            OsStr::new("--numstat"),
            OsStr::new("--no-color"),
            OsStr::new("--no-ext-diff"),
        ]);

        let numstat_output = self.run_git(worktree_path, &numstat_args).await?;
        if !numstat_output.status.success() {
            return Err(git_failed_error("diff --numstat", &numstat_output));
        }
        let files = parse_diff_numstat(&String::from_utf8_lossy(&numstat_output.stdout));

        let mut diff_args: Vec<&OsStr> = vec![OsStr::new("diff")];
        if staged {
            diff_args.push(OsStr::new("--cached"));
        }
        diff_args.extend_from_slice(&[
            OsStr::new("--no-color"),
            OsStr::new("--no-ext-diff"),
            OsStr::new("--unified=3"),
        ]);

        let diff_output = self
            .run_git_bounded_stdout(worktree_path, &diff_args, MAX_WORKTREE_DIFF_BYTES)
            .await?;
        if !diff_output.status.success() {
            return Err(WorktreeError::GitFailed {
                command: "diff --unified=3".to_owned(),
                code: diff_output.status.code(),
                stderr: String::from_utf8_lossy(&diff_output.stderr).into_owned(),
            });
        }

        let (diff_text, prefix_truncated) =
            truncate_utf8_bytes(&diff_output.stdout_prefix, MAX_WORKTREE_DIFF_BYTES);
        let truncated =
            prefix_truncated || diff_output.total_stdout_bytes > MAX_WORKTREE_DIFF_BYTES as u64;

        Ok(WorktreeDiffResult {
            worktree_path: normalize_worktree_display_path(&worktree_path.to_string_lossy()),
            staged,
            diff_text,
            truncated,
            total_bytes: diff_output.total_stdout_bytes,
            files,
        })
    }

    async fn run_git(&self, repo_root: &Path, args: &[&OsStr]) -> Result<Output, WorktreeError> {
        let mut cmd = build_git_command(repo_root, args);
        let command_label = format_git_command_label(args);

        let output = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| WorktreeError::Timeout {
                command: command_label.clone(),
                timeout_secs: self.timeout.as_secs(),
            })?
            .map_err(|err| WorktreeError::Io(format!("{command_label}: {err}")))?;

        Ok(output)
    }

    async fn run_git_bounded_stdout(
        &self,
        repo_root: &Path,
        args: &[&OsStr],
        max_stdout_bytes: usize,
    ) -> Result<BoundedGitOutput, WorktreeError> {
        let mut cmd = build_git_command(repo_root, args);
        let command_label = format_git_command_label(args);

        let mut child = cmd
            .spawn()
            .map_err(|err| WorktreeError::Io(format!("{command_label}: {err}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| WorktreeError::Io(format!("{command_label}: failed to pipe stdout")))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| WorktreeError::Io(format!("{command_label}: failed to pipe stderr")))?;

        // 境界判定のため最大 4 バイト余裕を持って先頭チャンクのみメモリ保持し、残りは総バイト数だけ数えて破棄する。
        let capture_limit = max_stdout_bytes.saturating_add(4);
        let work = async {
            let stdout_fut = read_bounded_and_count(stdout, capture_limit);
            let stderr_fut = read_bounded_and_count(stderr, MAX_DIFF_STDERR_BYTES);
            let wait_fut = child.wait();
            let (stdout_res, stderr_res, status_res) =
                tokio::join!(stdout_fut, stderr_fut, wait_fut);
            let (stdout_prefix, total_stdout_bytes) = stdout_res?;
            let (stderr_bytes, _) = stderr_res?;
            let status = status_res?;
            Ok::<BoundedGitOutput, std::io::Error>(BoundedGitOutput {
                status,
                stdout_prefix,
                total_stdout_bytes,
                stderr: stderr_bytes,
            })
        };

        tokio::time::timeout(self.timeout, work)
            .await
            .map_err(|_| WorktreeError::Timeout {
                command: command_label.clone(),
                timeout_secs: self.timeout.as_secs(),
            })?
            .map_err(|err| WorktreeError::Io(format!("{command_label}: {err}")))
    }
}

struct BoundedGitOutput {
    status: ExitStatus,
    stdout_prefix: Vec<u8>,
    total_stdout_bytes: u64,
    stderr: Vec<u8>,
}

fn build_git_command(repo_root: &Path, args: &[&OsStr]) -> Command {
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

    cmd
}

fn format_git_command_label(args: &[&OsStr]) -> String {
    format!(
        "git {}",
        args.iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    )
}

async fn read_bounded_and_count<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    capture_limit: usize,
) -> std::io::Result<(Vec<u8>, u64)> {
    let mut captured = Vec::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if captured.len() < capture_limit {
            let remaining = capture_limit - captured.len();
            let take = remaining.min(n);
            captured.extend_from_slice(&buf[..take]);
        }
    }
    Ok((captured, total))
}

/// `git diff --numstat` の標準出力を解析する純粋関数。
///
/// 各行 `<additions>\t<deletions>\t<path>` を `WorktreeDiffFileStat` に変換する。
/// バイナリファイル行（`-\t-\t<path>`）は `is_binary = true`、増減行数は `0` として扱う。
pub fn parse_diff_numstat(output: &str) -> Vec<WorktreeDiffFileStat> {
    let mut stats = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let (Some(add_str), Some(del_str), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        if add_str == "-" && del_str == "-" {
            stats.push(WorktreeDiffFileStat {
                path: path.to_owned(),
                additions: 0,
                deletions: 0,
                is_binary: true,
            });
        } else {
            let additions = add_str
                .parse::<u64>()
                .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
                .unwrap_or(0);
            let deletions = del_str
                .parse::<u64>()
                .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
                .unwrap_or(0);
            stats.push(WorktreeDiffFileStat {
                path: path.to_owned(),
                additions,
                deletions,
                is_binary: false,
            });
        }
    }
    stats
}

/// バイト列を UTF-8 文字境界を壊さずに最大 `max_bytes` バイト以内へ安全に切り詰める純粋関数。
///
/// 返り値の 2 要素目は切り詰めが発生した場合に `true` となる。
pub fn truncate_utf8_bytes(bytes: &[u8], max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 {
        return (String::new(), !bytes.is_empty());
    }

    if bytes.len() <= max_bytes {
        let text = String::from_utf8_lossy(bytes);
        if text.len() <= max_bytes {
            return (text.into_owned(), false);
        }
        return (truncate_str_on_char_boundary(&text, max_bytes), true);
    }

    let prefix = &bytes[..max_bytes];
    match std::str::from_utf8(prefix) {
        Ok(valid) => (valid.to_owned(), true),
        Err(err) if err.error_len().is_none() => {
            // 末尾でマルチバイト UTF-8 文字が分断されただけなので直前の完全文字境界で切る。
            let valid = std::str::from_utf8(&prefix[..err.valid_up_to()]).unwrap_or("");
            (valid.to_owned(), true)
        }
        Err(_) => {
            // 不正 UTF-8 バイトを含む場合は末尾の不完全シーケンスを除外したうえで lossy 変換し、
            // 文字境界かつ max_bytes 以内へ収める。
            let trimmed = strip_trailing_incomplete_utf8(prefix);
            let lossy = String::from_utf8_lossy(trimmed);
            (truncate_str_on_char_boundary(&lossy, max_bytes), true)
        }
    }
}

fn truncate_str_on_char_boundary(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn strip_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    let mut len = bytes.len();
    let mut inspected = 0usize;
    while len > 0 && inspected < 4 {
        let start = len - 1;
        let b = bytes[start];
        if b & 0b1100_0000 != 0b1000_0000 {
            let expected_len = if b < 0x80 {
                1
            } else if b & 0b1110_0000 == 0b1100_0000 {
                2
            } else if b & 0b1111_0000 == 0b1110_0000 {
                3
            } else if b & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                1
            };
            let actual_len = bytes.len() - start;
            if actual_len < expected_len {
                return &bytes[..start];
            }
            return bytes;
        }
        len -= 1;
        inspected += 1;
    }
    bytes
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

const GIT_OVERRIDE_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_INDEX_FILE",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
];

fn has_git_env_override_with<F>(mut is_set: F) -> bool
where
    F: FnMut(&str) -> bool,
{
    GIT_OVERRIDE_ENV_VARS.iter().any(|key| is_set(key))
}

fn has_git_env_override() -> bool {
    has_git_env_override_with(|key| std::env::var_os(key).is_some())
}

fn path_contains_dot_git_component(path: &Path) -> bool {
    path.components().any(|comp| match comp {
        std::path::Component::Normal(name) => {
            #[cfg(windows)]
            {
                name.to_string_lossy().eq_ignore_ascii_case(".git")
            }
            #[cfg(not(windows))]
            {
                name == OsStr::new(".git")
            }
        }
        _ => false,
    })
}

/// 末尾の `\r` / `\n` のみを除去し、途中に改行を含む複数行なら `None` を返す。
fn parse_single_line_trim_eol(raw: &str) -> Option<&str> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    Some(trimmed)
}

/// `HEAD` ファイルを厳密解析する。
///
/// - `Some(Some(branch))`: `ref: refs/heads/<branch>`
/// - `Some(None)`: 妥当な 40 桁（SHA-1）または 64 桁（SHA-256）ASCII hex OID の detached HEAD
/// - `None`: 欠損・読取失敗・不正 UTF-8・空・未知 ref（`refs/tags/...` 等）・壊れた形式のため `git` 経路へフォールバック
fn read_branch_from_head_file(git_dir: &Path) -> Option<Option<String>> {
    let raw = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let line = parse_single_line_trim_eol(&raw)?;
    if line.is_empty() {
        return None;
    }
    if let Some(ref_target) = line.strip_prefix("ref: ") {
        let branch = ref_target.strip_prefix("refs/heads/")?;
        if branch.is_empty() || branch.chars().any(char::is_control) {
            return None;
        }
        return Some(Some(branch.to_owned()));
    }
    if (line.len() == 40 || line.len() == 64) && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(None);
    }
    None
}

fn strip_git_config_comment(input: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => return &input[..idx],
            _ => {}
        }
    }
    input
}

fn unquote_git_config_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_owned()
    }
}

fn is_explicit_git_false(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "" | "false" | "0" | "no" | "off"
    )
}

/// `.git/config` を検査し、`core.bare = true` / `core.worktree` / `[include]` / `[includeIf]` /
/// 読取失敗・不正 UTF-8 など安全側で `git` 経路へフォールバックすべき設定がある場合は `true` を返す。
fn config_requires_git_fallback(config_path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(config_path) else {
        return true;
    };

    let mut in_core = false;
    for raw_line in raw.lines() {
        let mut line = raw_line.trim_start();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        if let Some(after_open) = line.strip_prefix('[') {
            let Some(close_idx) = after_open.find(']') else {
                return true;
            };
            let header = after_open[..close_idx].trim();
            let section_name = header
                .split(|c: char| c.is_ascii_whitespace() || c == '"')
                .next()
                .unwrap_or("");
            if section_name.eq_ignore_ascii_case("include")
                || section_name.eq_ignore_ascii_case("includeif")
            {
                return true;
            }
            in_core = header.eq_ignore_ascii_case("core");

            line = after_open[close_idx + 1..].trim_start();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
        }

        if !in_core {
            continue;
        }

        let effective = strip_git_config_comment(line).trim();
        if effective.is_empty() {
            continue;
        }

        if let Some((raw_key, raw_val)) = effective.split_once('=') {
            let key = raw_key.trim();
            if key.eq_ignore_ascii_case("worktree") {
                return true;
            }
            if key.eq_ignore_ascii_case("bare") {
                let val = unquote_git_config_value(raw_val);
                if !is_explicit_git_false(&val) {
                    return true;
                }
            }
        } else if effective.eq_ignore_ascii_case("bare")
            || effective.eq_ignore_ascii_case("worktree")
        {
            // 値なしの真偽キー（例: `bare`）は true 相当としてフォールバックする
            return true;
        }
    }

    false
}

/// `.git` ディレクトリ/ファイルを直接走査してサブプロセス起動なしで Git トポロジーを高速解決する。
/// シンボリックリンク・サブモジュール・bare リポジトリ・`.git` 配下・環境変数上書き等の特殊構成では
/// `None` を返し、既存の `git` コマンド経路へ安全にフォールバックする。
fn try_resolve_git_topology_fast(canonical_dir: &Path) -> Option<GitTopology> {
    try_resolve_git_topology_fast_with_env_check(canonical_dir, has_git_env_override)
}

fn try_resolve_git_topology_fast_with_env_check<F>(
    canonical_dir: &Path,
    has_env_override: F,
) -> Option<GitTopology>
where
    F: FnOnce() -> bool,
{
    if !canonical_dir.is_absolute() {
        return None;
    }
    if has_env_override() {
        return None;
    }
    if path_contains_dot_git_component(canonical_dir) {
        return None;
    }

    let mut cursor = Some(canonical_dir);
    while let Some(dir) = cursor {
        // Bare リポジトリ（または親リポ配下のネスト bare リポジトリ）候補を検知したらフォールバック
        if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
            return None;
        }

        let dot_git = dir.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot_git) {
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_dir() {
                if paths_equivalent(canonical_dir, &dot_git)
                    || is_strictly_inside(canonical_dir, &dot_git)
                {
                    return None;
                }
                if !dot_git.join("HEAD").is_file() || !dot_git.join("objects").is_dir() {
                    return None;
                }
                if config_requires_git_fallback(&dot_git.join("config")) {
                    return None;
                }
                let current_branch = read_branch_from_head_file(&dot_git)?;
                let toplevel = normalize_existing_path(dir)
                    .unwrap_or_else(|_| strip_windows_verbatim_prefix(dir.to_path_buf()));
                return Some(GitTopology {
                    main_repo_root: toplevel,
                    worktree_path: None,
                    is_git_repo: true,
                    current_branch,
                });
            }
            if meta.is_file() {
                let raw = fs::read_to_string(&dot_git).ok()?;
                let line = parse_single_line_trim_eol(&raw)?;
                let gitdir_spec = line.strip_prefix("gitdir:")?.trim_start_matches(' ');
                if gitdir_spec.is_empty() {
                    return None;
                }
                let gitdir_raw = PathBuf::from(gitdir_spec);
                let gitdir_abs = if gitdir_raw.is_absolute() {
                    gitdir_raw
                } else {
                    dir.join(gitdir_raw)
                };
                let gitdir_meta = fs::symlink_metadata(&gitdir_abs).ok()?;
                if gitdir_meta.file_type().is_symlink() || !gitdir_meta.is_dir() {
                    return None;
                }
                if !gitdir_abs.join("HEAD").is_file() || !gitdir_abs.join("gitdir").is_file() {
                    return None;
                }
                let commondir_file = gitdir_abs.join("commondir");
                let commondir_meta = fs::symlink_metadata(&commondir_file).ok()?;
                if commondir_meta.file_type().is_symlink() || !commondir_meta.is_file() {
                    return None;
                }
                let common_raw_str = fs::read_to_string(&commondir_file).ok()?;
                let common_spec = parse_single_line_trim_eol(&common_raw_str)?;
                if common_spec.is_empty() {
                    return None;
                }
                let common_raw = PathBuf::from(common_spec);
                let common_abs = if common_raw.is_absolute() {
                    common_raw
                } else {
                    gitdir_abs.join(common_raw)
                };
                let common_norm = normalize_existing_path(&common_abs).ok()?;
                if common_norm.file_name().and_then(OsStr::to_str) != Some(".git") {
                    return None;
                }
                if !common_norm.join("objects").is_dir() {
                    return None;
                }
                if config_requires_git_fallback(&common_norm.join("config")) {
                    return None;
                }
                let main_parent = common_norm.parent()?;
                if !main_parent.is_dir() {
                    return None;
                }
                let current_branch = read_branch_from_head_file(&gitdir_abs)?;
                let main_root = normalize_existing_path(main_parent)
                    .unwrap_or_else(|_| strip_windows_verbatim_prefix(main_parent.to_path_buf()));
                let toplevel = normalize_existing_path(dir)
                    .unwrap_or_else(|_| strip_windows_verbatim_prefix(dir.to_path_buf()));
                let worktree_path = if paths_equivalent(&main_root, &toplevel) {
                    None
                } else {
                    Some(toplevel)
                };
                return Some(GitTopology {
                    main_repo_root: main_root,
                    worktree_path,
                    is_git_repo: true,
                    current_branch,
                });
            }
            return None;
        }
        cursor = dir.parent();
    }

    Some(GitTopology {
        main_repo_root: canonical_dir.to_path_buf(),
        worktree_path: None,
        is_git_repo: false,
        current_branch: None,
    })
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

    #[test]
    fn parse_diff_numstatが通常ファイルとバイナリファイルと空白パスとrenameとパス内タブを正確に解析する()
     {
        let sample = "\
12\t3\tsrc/main.rs\r\n\
-\t-\tassets/logo image.png\n\
0\t5\tREADME.md\n\
1\t1\tsrc/{old.rs => new.rs}\n\
1\t0\tdir/a\tb.txt\n\
invalid_line_without_tabs\n";

        let stats = parse_diff_numstat(sample);
        assert_eq!(stats.len(), 5);

        assert_eq!(stats[0].path, "src/main.rs");
        assert_eq!(stats[0].additions, 12);
        assert_eq!(stats[0].deletions, 3);
        assert!(!stats[0].is_binary);

        assert_eq!(stats[1].path, "assets/logo image.png");
        assert_eq!(stats[1].additions, 0);
        assert_eq!(stats[1].deletions, 0);
        assert!(stats[1].is_binary);

        assert_eq!(stats[2].path, "README.md");
        assert_eq!(stats[2].additions, 0);
        assert_eq!(stats[2].deletions, 5);
        assert!(!stats[2].is_binary);

        assert_eq!(stats[3].path, "src/{old.rs => new.rs}");
        assert_eq!(stats[3].additions, 1);
        assert_eq!(stats[3].deletions, 1);
        assert!(!stats[3].is_binary);

        assert_eq!(stats[4].path, "dir/a\tb.txt");
        assert_eq!(stats[4].additions, 1);
        assert_eq!(stats[4].deletions, 0);
        assert!(!stats[4].is_binary);
    }

    #[test]
    fn truncate_utf8_bytesが日本語マルチバイト境界を壊さず安全に切り詰める() {
        // 「あいうえお」= 3 bytes * 5 = 15 bytes
        let jp = "あいうえお";
        assert_eq!(jp.len(), 15);

        // ちょうど収まる場合は切り詰めなし
        let (exact, trunc_exact) = truncate_utf8_bytes(jp.as_bytes(), 15);
        assert_eq!(exact, jp);
        assert!(!trunc_exact);

        // 7 バイト指定 -> 2 文字（6 バイト）で安全に切り詰め
        let (cut7, trunc7) = truncate_utf8_bytes(jp.as_bytes(), 7);
        assert_eq!(cut7, "あい");
        assert!(trunc7);
        assert!(cut7.len() <= 7);

        // 8 バイト指定 -> 2 文字（6 バイト）で安全に切り詰め
        let (cut8, trunc8) = truncate_utf8_bytes(jp.as_bytes(), 8);
        assert_eq!(cut8, "あい");
        assert!(trunc8);
        assert!(cut8.len() <= 8);

        // 4 バイト絵文字境界
        let emoji = "🦀🚀🎉";
        let (cut_emoji, trunc_emoji) = truncate_utf8_bytes(emoji.as_bytes(), 5);
        assert_eq!(cut_emoji, "🦀");
        assert!(trunc_emoji);
        assert!(cut_emoji.len() <= 5);

        // max_bytes == 0
        let (empty, trunc_zero) = truncate_utf8_bytes(b"abc", 0);
        assert!(empty.is_empty());
        assert!(trunc_zero);
    }

    fn init_test_git_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "dev-fixture@example.invalid"]);
        run(&["config", "user.name", "Dev Fixture"]);
        fs::write(dir.join("README.md"), "hello\n").expect("write readme");
        run(&["add", "README.md"]);
        run(&["commit", "-m", "initial commit"]);
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            let unique = nexum_core::id::new_id(prefix);
            let path = std::env::temp_dir().join(format!("nexum-drivers-{unique}"));
            fs::create_dir_all(&path).expect("create test temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn resolve_git_topologyがメインリポと外部リンクworktreeと非gitと未存在を正確に解決する() {
        let tmp = TestTempDir::new("topo");
        let main_repo = tmp.path().join("main-repo");
        let sub_dir = main_repo.join("src").join("nested");
        let sample_file = sub_dir.join("lib.rs");
        fs::create_dir_all(&sub_dir).expect("create sub_dir");
        fs::write(&sample_file, "pub fn ok() {}\n").expect("write sample file");
        init_test_git_repo(&main_repo);

        // 外部リンクド worktree を別ディレクトリへ作成（T3 Code 外部 worktree 相当）
        let external_wt = tmp.path().join("external-worktrees").join("wt-feature");
        fs::create_dir_all(external_wt.parent().unwrap()).expect("create external wt parent");
        let wt_status = std::process::Command::new("git")
            .arg("-C")
            .arg(&main_repo)
            .args(["worktree", "add", "-b", "feature/handover", "--"])
            .arg(&external_wt)
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .expect("git worktree add");
        assert!(wt_status.success(), "git worktree add failed");

        let wt_sub_dir = external_wt.join("src");
        fs::create_dir_all(&wt_sub_dir).expect("create wt sub_dir");

        // 非 Git ディレクトリ
        let non_git = tmp.path().join("plain-folder");
        fs::create_dir_all(&non_git).expect("create non_git");

        let mgr = GitWorktreeManager::new();
        let canonical_main = normalize_existing_path(&main_repo).expect("canonical main");
        let canonical_wt = normalize_existing_path(&external_wt).expect("canonical wt");
        let canonical_non_git = normalize_existing_path(&non_git).expect("canonical non_git");

        // 1. メインリポジトリ本体・サブディレクトリ・ファイル
        for probe in [
            main_repo.as_path(),
            sub_dir.as_path(),
            sample_file.as_path(),
        ] {
            let topo = mgr.resolve_git_topology(probe).await.expect("resolve main");
            assert!(topo.is_git_repo);
            assert!(
                paths_equivalent(&topo.main_repo_root, &canonical_main),
                "expected {:?}, got {:?}",
                canonical_main,
                topo.main_repo_root
            );
            assert_eq!(topo.worktree_path, None);
            assert_eq!(topo.current_branch.as_deref(), Some("main"));
        }

        // 2. 外部リンクド worktree とそのサブディレクトリ
        for probe in [external_wt.as_path(), wt_sub_dir.as_path()] {
            let topo = mgr
                .resolve_git_topology(probe)
                .await
                .expect("resolve linked wt");
            assert!(topo.is_git_repo);
            assert!(
                paths_equivalent(&topo.main_repo_root, &canonical_main),
                "linked wt main_repo_root mismatch: {:?}",
                topo.main_repo_root
            );
            let resolved_wt = topo.worktree_path.as_ref().expect("worktree_path Some");
            assert!(
                paths_equivalent(resolved_wt, &canonical_wt),
                "linked wt worktree_path mismatch: {:?}",
                resolved_wt
            );
            assert_eq!(topo.current_branch.as_deref(), Some("feature/handover"));
        }

        // 3. 非 Git ディレクトリ
        let non_git_topo = mgr
            .resolve_git_topology(&non_git)
            .await
            .expect("resolve non_git");
        assert!(!non_git_topo.is_git_repo);
        assert!(paths_equivalent(
            &non_git_topo.main_repo_root,
            &canonical_non_git
        ));
        assert_eq!(non_git_topo.worktree_path, None);
        assert_eq!(non_git_topo.current_branch, None);

        // 4. 未存在パス（エラーにせず安全に非 Git 扱い）
        let missing = tmp.path().join("does-not-exist-dir");
        let missing_topo = mgr
            .resolve_git_topology(&missing)
            .await
            .expect("resolve missing");
        assert!(!missing_topo.is_git_repo);
        assert_eq!(missing_topo.worktree_path, None);
        assert_eq!(missing_topo.current_branch, None);
    }

    fn run_git_sync(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed in {dir:?}");
    }

    #[tokio::test]
    async fn fast_pathが通常リポとリンクworktreeと非gitでgit経路と完全等価である() {
        let tmp = TestTempDir::new("fast-eq");
        let mgr = GitWorktreeManager::new();

        // 1. 通常リポ（ルート・深いサブディレクトリ・スラッシュ入りブランチ・detached HEAD）
        let main_repo = tmp.path().join("main-repo");
        let deep_sub = main_repo.join("a").join("b").join("c");
        fs::create_dir_all(&deep_sub).expect("create deep_sub");
        init_test_git_repo(&main_repo);
        run_git_sync(&main_repo, &["checkout", "-b", "feature/nested/test"]);

        for probe in [main_repo.as_path(), deep_sub.as_path()] {
            let canonical = normalize_existing_path(probe).expect("canonical probe");
            let fast = try_resolve_git_topology_fast(&canonical)
                .expect("fast path must succeed on normal repo");
            let via_git = mgr
                .resolve_git_topology_via_git(&canonical)
                .await
                .expect("git path");
            assert_eq!(fast, via_git, "mismatch for {probe:?}");
            assert_eq!(fast.current_branch.as_deref(), Some("feature/nested/test"));
        }

        // 2. unborn branch（コミット未作成リポ）
        let unborn_repo = tmp.path().join("unborn-repo");
        fs::create_dir_all(&unborn_repo).expect("create unborn_repo");
        run_git_sync(&unborn_repo, &["init", "-b", "develop"]);
        let canonical_unborn = normalize_existing_path(&unborn_repo).expect("canonical unborn");
        let fast_unborn = try_resolve_git_topology_fast(&canonical_unborn)
            .expect("fast path must succeed on unborn branch");
        let via_git_unborn = mgr
            .resolve_git_topology_via_git(&canonical_unborn)
            .await
            .expect("git path unborn");
        assert_eq!(fast_unborn, via_git_unborn);
        assert_eq!(fast_unborn.current_branch.as_deref(), Some("develop"));

        // 3. detached HEAD
        let detached_repo = tmp.path().join("detached-repo");
        fs::create_dir_all(&detached_repo).expect("create detached_repo");
        init_test_git_repo(&detached_repo);
        run_git_sync(&detached_repo, &["checkout", "--detach", "HEAD"]);
        let canonical_detached =
            normalize_existing_path(&detached_repo).expect("canonical detached");
        let fast_detached = try_resolve_git_topology_fast(&canonical_detached)
            .expect("fast path must succeed on detached HEAD");
        let via_git_detached = mgr
            .resolve_git_topology_via_git(&canonical_detached)
            .await
            .expect("git path detached");
        assert_eq!(fast_detached, via_git_detached);
        assert_eq!(fast_detached.current_branch, None);

        // 4. linked worktree（絶対 gitdir:）
        let wt_abs = tmp.path().join("wt-abs");
        run_git_sync(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "feature/abs-wt",
                "--",
                &wt_abs.to_string_lossy(),
            ],
        );
        let canonical_wt_abs = normalize_existing_path(&wt_abs).expect("canonical wt_abs");
        let fast_wt_abs = try_resolve_git_topology_fast(&canonical_wt_abs)
            .expect("fast path must succeed on absolute linked worktree");
        let via_git_wt_abs = mgr
            .resolve_git_topology_via_git(&canonical_wt_abs)
            .await
            .expect("git path wt_abs");
        assert_eq!(fast_wt_abs, via_git_wt_abs);
        assert_eq!(
            fast_wt_abs.current_branch.as_deref(),
            Some("feature/abs-wt")
        );

        // 5. linked worktree（相対 gitdir: + CRLF 末尾の .git / commondir / HEAD）
        let wt_rel = tmp.path().join("wt-rel");
        run_git_sync(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "feature/rel-wt",
                "--",
                &wt_rel.to_string_lossy(),
            ],
        );
        let wt_git_admin = main_repo.join(".git").join("worktrees").join("wt-rel");
        fs::write(
            wt_rel.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/wt-rel\r\n",
        )
        .expect("write relative crlf .git");
        fs::write(wt_git_admin.join("commondir"), "../..\r\n").expect("write crlf commondir");
        fs::write(
            wt_git_admin.join("HEAD"),
            "ref: refs/heads/feature/rel-wt\r\n",
        )
        .expect("write crlf HEAD");

        let canonical_wt_rel = normalize_existing_path(&wt_rel).expect("canonical wt_rel");
        let fast_wt_rel = try_resolve_git_topology_fast(&canonical_wt_rel)
            .expect("fast path must succeed on relative crlf linked worktree");
        let via_git_wt_rel = mgr
            .resolve_git_topology_via_git(&canonical_wt_rel)
            .await
            .expect("git path wt_rel");
        assert_eq!(fast_wt_rel, via_git_wt_rel);
        assert_eq!(
            fast_wt_rel.current_branch.as_deref(),
            Some("feature/rel-wt")
        );

        // 6. 非 Git ディレクトリ
        let non_git = tmp.path().join("plain-non-git");
        fs::create_dir_all(&non_git).expect("create non_git");
        let canonical_non_git = normalize_existing_path(&non_git).expect("canonical non_git");
        let fast_non_git = try_resolve_git_topology_fast(&canonical_non_git)
            .expect("fast path must succeed on non-git dir");
        let via_git_non_git = mgr
            .resolve_git_topology_via_git(&canonical_non_git)
            .await
            .expect("git path non_git");
        assert_eq!(fast_non_git, via_git_non_git);
        assert!(!fast_non_git.is_git_repo);
    }

    #[tokio::test]
    async fn fast_pathがdot_git配下とbare構成とネストbareで必ずフォールバックしgit経路と一致する() {
        let tmp = TestTempDir::new("fast-fb-bare");
        let mgr = GitWorktreeManager::new();

        // 1. <repo>/.git および <repo>/.git/hooks
        let repo = tmp.path().join("normal-repo");
        fs::create_dir_all(&repo).expect("create repo");
        init_test_git_repo(&repo);
        let dot_git = repo.join(".git");
        let dot_git_hooks = dot_git.join("hooks");
        fs::create_dir_all(&dot_git_hooks).expect("ensure hooks dir");

        for probe in [dot_git.as_path(), dot_git_hooks.as_path()] {
            let canonical = normalize_existing_path(probe).expect("canonical dot_git probe");
            assert_eq!(
                try_resolve_git_topology_fast(&canonical),
                None,
                "must fallback for {probe:?}"
            );
            let resolved = mgr.resolve_git_topology(probe).await.expect("resolve");
            let via_git = mgr
                .resolve_git_topology_via_git(&canonical)
                .await
                .expect("via_git");
            assert_eq!(resolved, via_git);
            assert!(!resolved.is_git_repo);
        }

        // 2. bare リポジトリ（git init --bare）
        let bare_repo = tmp.path().join("standalone.git");
        fs::create_dir_all(&bare_repo).expect("create bare_repo");
        run_git_sync(&bare_repo, &["init", "--bare"]);
        let canonical_bare = normalize_existing_path(&bare_repo).expect("canonical bare");
        assert_eq!(try_resolve_git_topology_fast(&canonical_bare), None);
        let resolved_bare = mgr.resolve_git_topology(&bare_repo).await.expect("resolve");
        let via_git_bare = mgr
            .resolve_git_topology_via_git(&canonical_bare)
            .await
            .expect("via_git");
        assert_eq!(resolved_bare, via_git_bare);
        assert!(!resolved_bare.is_git_repo);

        // 3. bare .git + linked worktree（project/.git bare + project/main）
        let project = tmp.path().join("bare-project");
        let project_git = project.join(".git");
        fs::create_dir_all(&project_git).expect("create project/.git");
        run_git_sync(&project_git, &["init", "--bare", "-b", "main"]);
        let project_main = project.join("main");
        run_git_sync(
            &project_git,
            &[
                "worktree",
                "add",
                "--orphan",
                "-b",
                "main",
                &project_main.to_string_lossy(),
            ],
        );
        let canonical_project_main =
            normalize_existing_path(&project_main).expect("canonical project/main");
        assert_eq!(
            try_resolve_git_topology_fast(&canonical_project_main),
            None,
            "bare .git + linked worktree must fallback to git"
        );
        let resolved_pm = mgr
            .resolve_git_topology(&project_main)
            .await
            .expect("resolve project/main");
        let via_git_pm = mgr
            .resolve_git_topology_via_git(&canonical_project_main)
            .await
            .expect("via_git project/main");
        assert_eq!(resolved_pm, via_git_pm);
        assert!(resolved_pm.is_git_repo);
        assert!(paths_equivalent(
            &resolved_pm.main_repo_root,
            &canonical_project_main
        ));
        assert_eq!(resolved_pm.worktree_path, None);

        // 4. 親リポ配下のネスト bare リポジトリ（outer/nested.git）
        let outer = tmp.path().join("outer-repo");
        fs::create_dir_all(&outer).expect("create outer");
        init_test_git_repo(&outer);
        let nested_bare = outer.join("nested.git");
        fs::create_dir_all(&nested_bare).expect("create nested.git");
        run_git_sync(&nested_bare, &["init", "--bare"]);
        let canonical_nested_bare =
            normalize_existing_path(&nested_bare).expect("canonical nested bare");
        assert_eq!(
            try_resolve_git_topology_fast(&canonical_nested_bare),
            None,
            "nested bare repo must fallback"
        );
        let resolved_nested = mgr
            .resolve_git_topology(&nested_bare)
            .await
            .expect("resolve nested bare");
        let via_git_nested = mgr
            .resolve_git_topology_via_git(&canonical_nested_bare)
            .await
            .expect("via_git nested bare");
        assert_eq!(resolved_nested, via_git_nested);
    }

    #[tokio::test]
    async fn fast_pathがcore設定上書きと壊れたdot_gitとサブモジュール風で必ずフォールバックしgit経路と一致する()
     {
        let tmp = TestTempDir::new("fast-fb-broken");
        let mgr = GitWorktreeManager::new();

        // 1. core.bare = true 付き .git/config
        let bare_cfg_repo = tmp.path().join("bare-cfg");
        fs::create_dir_all(&bare_cfg_repo).expect("create bare_cfg_repo");
        init_test_git_repo(&bare_cfg_repo);
        run_git_sync(&bare_cfg_repo, &["config", "core.bare", "true"]);
        let canonical_bare_cfg =
            normalize_existing_path(&bare_cfg_repo).expect("canonical bare_cfg");
        assert_eq!(try_resolve_git_topology_fast(&canonical_bare_cfg), None);
        assert_eq!(
            mgr.resolve_git_topology(&bare_cfg_repo)
                .await
                .expect("resolve bare_cfg"),
            mgr.resolve_git_topology_via_git(&canonical_bare_cfg)
                .await
                .expect("via_git bare_cfg")
        );

        // 2. core.worktree = ... 付き .git/config
        let custom_wt_repo = tmp.path().join("custom-wt-repo");
        let external_tree = tmp.path().join("external-tree");
        fs::create_dir_all(&custom_wt_repo).expect("create custom_wt_repo");
        fs::create_dir_all(&external_tree).expect("create external_tree");
        init_test_git_repo(&custom_wt_repo);
        run_git_sync(
            &custom_wt_repo,
            &["config", "core.worktree", &external_tree.to_string_lossy()],
        );
        let canonical_custom_wt =
            normalize_existing_path(&custom_wt_repo).expect("canonical custom_wt");
        assert_eq!(try_resolve_git_topology_fast(&canonical_custom_wt), None);
        assert_eq!(
            mgr.resolve_git_topology(&custom_wt_repo)
                .await
                .expect("resolve custom_wt"),
            mgr.resolve_git_topology_via_git(&canonical_custom_wt)
                .await
                .expect("via_git custom_wt")
        );

        // 3. 先頭空白 " gitdir: ..." の壊れた .git ファイル
        let bad_space_git = tmp.path().join("bad-space-gitfile");
        fs::create_dir_all(&bad_space_git).expect("create bad_space_git");
        fs::write(bad_space_git.join(".git"), " gitdir: ../somewhere\n").expect("write bad .git");
        let canonical_bad_space =
            normalize_existing_path(&bad_space_git).expect("canonical bad_space");
        assert_eq!(try_resolve_git_topology_fast(&canonical_bad_space), None);
        assert_eq!(
            mgr.resolve_git_topology(&bad_space_git)
                .await
                .expect("resolve bad_space"),
            mgr.resolve_git_topology_via_git(&canonical_bad_space)
                .await
                .expect("via_git bad_space")
        );

        // 4. 空 HEAD
        let empty_head_repo = tmp.path().join("empty-head-repo");
        fs::create_dir_all(&empty_head_repo).expect("create empty_head_repo");
        init_test_git_repo(&empty_head_repo);
        fs::write(empty_head_repo.join(".git").join("HEAD"), "").expect("write empty HEAD");
        let canonical_empty_head =
            normalize_existing_path(&empty_head_repo).expect("canonical empty_head");
        assert_eq!(try_resolve_git_topology_fast(&canonical_empty_head), None);
        assert_eq!(
            mgr.resolve_git_topology(&empty_head_repo)
                .await
                .expect("resolve empty_head"),
            mgr.resolve_git_topology_via_git(&canonical_empty_head)
                .await
                .expect("via_git empty_head")
        );

        // 5. objects/ 欠損
        let no_objects_repo = tmp.path().join("no-objects-repo");
        fs::create_dir_all(no_objects_repo.join(".git")).expect("create no_objects/.git");
        fs::write(
            no_objects_repo.join(".git").join("HEAD"),
            "ref: refs/heads/main\n",
        )
        .expect("write HEAD");
        fs::write(
            no_objects_repo.join(".git").join("config"),
            "[core]\n\tbare = false\n",
        )
        .expect("write config");
        let canonical_no_objects =
            normalize_existing_path(&no_objects_repo).expect("canonical no_objects");
        assert_eq!(try_resolve_git_topology_fast(&canonical_no_objects), None);
        assert_eq!(
            mgr.resolve_git_topology(&no_objects_repo)
                .await
                .expect("resolve no_objects"),
            mgr.resolve_git_topology_via_git(&canonical_no_objects)
                .await
                .expect("via_git no_objects")
        );

        // 6. linked worktree の HEAD 欠損
        let base_repo = tmp.path().join("base-for-broken-wt");
        fs::create_dir_all(&base_repo).expect("create base_repo");
        init_test_git_repo(&base_repo);
        let broken_wt = tmp.path().join("broken-wt-no-head");
        run_git_sync(
            &base_repo,
            &[
                "worktree",
                "add",
                "-b",
                "feature/broken-wt",
                "--",
                &broken_wt.to_string_lossy(),
            ],
        );
        let broken_wt_admin = base_repo
            .join(".git")
            .join("worktrees")
            .join("broken-wt-no-head");
        fs::remove_file(broken_wt_admin.join("HEAD")).expect("remove linked wt HEAD");
        let canonical_broken_wt = normalize_existing_path(&broken_wt).expect("canonical broken_wt");
        assert_eq!(try_resolve_git_topology_fast(&canonical_broken_wt), None);
        assert_eq!(
            mgr.resolve_git_topology(&broken_wt)
                .await
                .expect("resolve broken_wt"),
            mgr.resolve_git_topology_via_git(&canonical_broken_wt)
                .await
                .expect("via_git broken_wt")
        );

        // 7. ref: refs/tags/v1 の HEAD
        let tag_head_repo = tmp.path().join("tag-head-repo");
        fs::create_dir_all(&tag_head_repo).expect("create tag_head_repo");
        init_test_git_repo(&tag_head_repo);
        run_git_sync(&tag_head_repo, &["tag", "v1"]);
        fs::write(
            tag_head_repo.join(".git").join("HEAD"),
            "ref: refs/tags/v1\n",
        )
        .expect("write tag HEAD");
        let canonical_tag_head =
            normalize_existing_path(&tag_head_repo).expect("canonical tag_head");
        assert_eq!(try_resolve_git_topology_fast(&canonical_tag_head), None);
        assert_eq!(
            mgr.resolve_git_topology(&tag_head_repo)
                .await
                .expect("resolve tag_head"),
            mgr.resolve_git_topology_via_git(&canonical_tag_head)
                .await
                .expect("via_git tag_head")
        );

        // 8. サブモジュール風 .git（.git/modules/<name> 参照）
        let submod_parent = tmp.path().join("submod-parent");
        fs::create_dir_all(&submod_parent).expect("create submod_parent");
        init_test_git_repo(&submod_parent);
        let mod_git_dir = submod_parent.join(".git").join("modules").join("child");
        fs::create_dir_all(&mod_git_dir).expect("create modules/child");
        run_git_sync(&mod_git_dir, &["init", "--bare"]);
        let submod_dir = submod_parent.join("child");
        fs::create_dir_all(&submod_dir).expect("create submod_dir");
        fs::write(
            submod_dir.join(".git"),
            format!("gitdir: {}\n", mod_git_dir.to_string_lossy()),
        )
        .expect("write submod .git");
        let canonical_submod = normalize_existing_path(&submod_dir).expect("canonical submod");
        assert_eq!(try_resolve_git_topology_fast(&canonical_submod), None);
        assert_eq!(
            mgr.resolve_git_topology(&submod_dir)
                .await
                .expect("resolve submod"),
            mgr.resolve_git_topology_via_git(&canonical_submod)
                .await
                .expect("via_git submod")
        );
    }

    #[test]
    fn fast_pathの環境変数上書きと非絶対パスとconfig解析ガードが正確に機能する() {
        let tmp = TestTempDir::new("fast-guards");
        let repo = tmp.path().join("guard-repo");
        fs::create_dir_all(&repo).expect("create guard_repo");
        init_test_git_repo(&repo);
        let canonical_repo = normalize_existing_path(&repo).expect("canonical guard_repo");

        // 1. 非絶対パスは即座に None
        assert_eq!(
            try_resolve_git_topology_fast(Path::new("relative/repo/path")),
            None
        );

        // 2. 全 10 種の GIT_* 環境変数上書きを純粋ヘルパーで網羅検証
        for var in GIT_OVERRIDE_ENV_VARS {
            assert!(
                has_git_env_override_with(|k| k == *var),
                "expected override detection for {var}"
            );
            assert_eq!(
                try_resolve_git_topology_fast_with_env_check(&canonical_repo, || {
                    has_git_env_override_with(|k| k == *var)
                }),
                None,
                "expected fast path None when {var} is set"
            );
        }
        assert!(!has_git_env_override_with(|_| false));
        assert!(try_resolve_git_topology_fast_with_env_check(&canonical_repo, || false).is_some());

        // 3. config_requires_git_fallback の各種パターン（[include], [includeIf], bare 各種表記）
        let cfg_cases = [
            ("[core]\n\tbare = false\n", false),
            ("[core]\n\tbare = 0\n", false),
            ("[core]\n\tbare = no\n", false),
            ("[core]\n\tbare = off\n", false),
            ("[core]\n\tbare = true\n", true),
            ("[core]\n\tbare = TRUE\n", true),
            ("[core]\n\tbare = 1\n", true),
            ("[core]\n\tbare = yes\n", true),
            ("[core]\n\tbare = on\n", true),
            ("[core]\n\tbare\n", true),
            ("[core]\n\tworktree = ../wt\n", true),
            ("[include]\n\tpath = ~/.gitconfig-extra\n", true),
            ("[includeIf \"gitdir:/tmp/\"]\n\tpath = extra\n", true),
        ];
        for (idx, (content, expect_fallback)) in cfg_cases.iter().enumerate() {
            let p = tmp.path().join(format!("config-{idx}"));
            fs::write(&p, content).expect("write test config");
            assert_eq!(
                config_requires_git_fallback(&p),
                *expect_fallback,
                "config case #{idx} failed: {content:?}"
            );
        }
    }
}

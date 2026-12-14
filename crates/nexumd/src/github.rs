//! `v1.5` 右ペイン向け GitHub 読み取り専用サマリ (`github.summary`)。
//!
//! シェルを一切経由せず `git` / `gh` CLI を直接起動し、オプションインジェクション防止・
//! タイムアウト・出力上限・45 秒 TTL キャッシュを適用する。
//! 非 Git / 非 GitHub / `gh` 未導入 / 未認証時はエラーではなく案内付きステータスを返す。

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use nexum_contracts::{
    GithubAvailabilityStatus, GithubIssueItem, GithubIssueStateFilter, GithubLabelChip,
    GithubMilestoneItem, GithubSummaryParams, GithubSummaryResult, WorkspaceRecord,
};
use nexum_core::id::unix_time_ms;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;

const CACHE_TTL: Duration = Duration::from_secs(45);
const MAX_CACHE_ENTRIES: usize = 64;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
struct CachedGithubEntry {
    fetched_at: Instant,
    fetched_at_ms: u64,
    repo_slug: String,
    remote_host: String,
    issues: Vec<GithubIssueItem>,
    milestones: Vec<GithubMilestoneItem>,
    available_labels: Vec<String>,
}

/// `github.summary` 用の 45 秒 TTL キャッシュ付き読み取り専用サービス。
#[derive(Debug, Default)]
pub struct GithubSummaryService {
    cache: Mutex<HashMap<(String, &'static str), CachedGithubEntry>>,
}

impl GithubSummaryService {
    /// 新しい `GithubSummaryService` を生成する。
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定ワークスペースの GitHub Issue / マイルストーンサマリを取得する。
    pub async fn summarize(
        &self,
        workspace: &WorkspaceRecord,
        params: &GithubSummaryParams,
    ) -> GithubSummaryResult {
        let now_ms = unix_time_ms();
        let state_filter = params.state_filter.unwrap_or_default();

        if !workspace.is_git_repo {
            return unavailable_result(
                GithubAvailabilityStatus::NotGitRepo,
                None,
                None,
                "このワークスペースは Git リポジトリではありません。Git リポジトリを登録すると GitHub Issue・マイルストーンを表示できます。",
                now_ms,
            );
        }

        let label_filter = sanitize_filter_value(params.label.as_deref());
        let milestone_filter = sanitize_filter_value(params.milestone.as_deref());

        let ws_root = Path::new(&workspace.root_path);
        let remote_url = match resolve_git_remote_url(ws_root).await {
            Ok(Some(url)) => url,
            Ok(None) => {
                return unavailable_result(
                    GithubAvailabilityStatus::NoGithubRemote,
                    None,
                    None,
                    "Git リモート（origin）が設定されていません。GitHub リモートを追加すると Issue・マイルストーンを取得できます。",
                    now_ms,
                );
            }
            Err(err) => {
                return unavailable_result(
                    GithubAvailabilityStatus::CommandFailed,
                    None,
                    None,
                    &format!("Git リモート URL の取得に失敗しました: {err}"),
                    now_ms,
                );
            }
        };

        let Some(parsed) = parse_github_remote(&remote_url) else {
            return unavailable_result(
                GithubAvailabilityStatus::NoGithubRemote,
                None,
                None,
                "GitHub 形式のリモートリポジトリが見つかりません。GitHub リモート（github.com 等）を設定すると表示できます。",
                now_ms,
            );
        };

        let state_arg = match state_filter {
            GithubIssueStateFilter::Open => "open",
            GithubIssueStateFilter::Closed => "closed",
            GithubIssueStateFilter::All => "all",
        };
        let repo_slug = format!("{}/{}", parsed.owner, parsed.repo);
        let cache_key = (workspace.workspace_id.clone(), state_arg);

        if !params.force_refresh {
            let guard = self.cache.lock().await;
            if let Some(entry) = guard.get(&cache_key)
                && entry.fetched_at.elapsed() < CACHE_TTL
                && entry.repo_slug == repo_slug
                && entry.remote_host == parsed.host
            {
                let issues = filter_issues(
                    &entry.issues,
                    label_filter.as_deref(),
                    milestone_filter.as_deref(),
                );
                return GithubSummaryResult {
                    status: GithubAvailabilityStatus::Ready,
                    repo_slug: Some(entry.repo_slug.clone()),
                    remote_host: Some(entry.remote_host.clone()),
                    guidance_message: None,
                    issues,
                    milestones: entry.milestones.clone(),
                    available_labels: entry.available_labels.clone(),
                    cached: true,
                    fetched_at_ms: entry.fetched_at_ms,
                };
            }
        }

        let repo_arg = format!("{}/{}/{}", parsed.host, parsed.owner, parsed.repo);

        let issue_args = vec![
            "issue".to_owned(),
            "list".to_owned(),
            "--repo".to_owned(),
            repo_arg,
            "--state".to_owned(),
            state_arg.to_owned(),
            "--limit".to_owned(),
            "50".to_owned(),
            "--json".to_owned(),
            "number,title,state,url,labels,milestone,author,updatedAt".to_owned(),
        ];

        let issue_out = match run_bounded_command("gh", &issue_args, ws_root).await {
            Ok(out) => out,
            Err(CmdError::NotFound) => {
                return unavailable_result(
                    GithubAvailabilityStatus::GhCliMissing,
                    Some(repo_slug),
                    Some(parsed.host),
                    "GitHub CLI (`gh`) が見つかりません。`gh` をインストールし `gh auth login` で認証すると Issue・マイルストーンを表示できます。",
                    now_ms,
                );
            }
            Err(CmdError::Timeout) => {
                return unavailable_result(
                    GithubAvailabilityStatus::CommandFailed,
                    Some(repo_slug),
                    Some(parsed.host),
                    "GitHub CLI (`gh`) の応答がタイムアウトしました。ネットワーク状態を確認して再試行してください。",
                    now_ms,
                );
            }
            Err(CmdError::Failed(msg)) => {
                return unavailable_result(
                    GithubAvailabilityStatus::CommandFailed,
                    Some(repo_slug),
                    Some(parsed.host),
                    &format!("GitHub CLI の起動に失敗しました: {msg}"),
                    now_ms,
                );
            }
        };

        if !issue_out.success {
            if is_gh_auth_error(&issue_out.stderr) {
                return unavailable_result(
                    GithubAvailabilityStatus::GhUnauthenticated,
                    Some(repo_slug),
                    Some(parsed.host),
                    "GitHub CLI (`gh`) が未認証です。端末で `gh auth login` を実行してから再読み込みしてください。",
                    now_ms,
                );
            }
            let detail = summarize_stderr(&issue_out.stderr);
            return unavailable_result(
                GithubAvailabilityStatus::CommandFailed,
                Some(repo_slug),
                Some(parsed.host),
                &format!("GitHub Issue の取得に失敗しました: {detail}"),
                now_ms,
            );
        }

        let raw_issues: Vec<GhIssueJson> = match serde_json::from_str(&issue_out.stdout) {
            Ok(items) => items,
            Err(err) => {
                return unavailable_result(
                    GithubAvailabilityStatus::CommandFailed,
                    Some(repo_slug),
                    Some(parsed.host),
                    &format!("GitHub Issue 応答の解析に失敗しました: {err}"),
                    now_ms,
                );
            }
        };

        let mut label_set = BTreeSet::new();
        let issues: Vec<GithubIssueItem> = raw_issues
            .into_iter()
            .map(|item| {
                let labels: Vec<GithubLabelChip> = item
                    .labels
                    .into_iter()
                    .map(|l| {
                        label_set.insert(l.name.clone());
                        GithubLabelChip {
                            name: l.name,
                            color: l.color.filter(|c| !c.trim().is_empty()),
                        }
                    })
                    .collect();
                GithubIssueItem {
                    number: item.number,
                    title: item.title,
                    state: item.state,
                    url: item.url,
                    labels,
                    milestone_title: item.milestone.map(|m| m.title),
                    author_login: item.author.map(|a| a.login),
                    updated_at: item.updated_at,
                }
            })
            .collect();
        let available_labels: Vec<String> = label_set.into_iter().collect();

        // マイルストーン一覧を取得（失敗時は空配列へフォールバック）
        let milestone_endpoint = format!(
            "repos/{}/{}/milestones?state=all&per_page=50",
            parsed.owner, parsed.repo
        );
        let milestone_args = vec![
            "api".to_owned(),
            "--hostname".to_owned(),
            parsed.host.clone(),
            milestone_endpoint,
        ];
        let milestones = match run_bounded_command("gh", &milestone_args, ws_root).await {
            Ok(out) if out.success => serde_json::from_str::<Vec<GhMilestoneJson>>(&out.stdout)
                .unwrap_or_default()
                .into_iter()
                .map(|m| GithubMilestoneItem {
                    number: m.number,
                    title: m.title,
                    state: m.state,
                    open_issues: m.open_issues,
                    closed_issues: m.closed_issues,
                    due_on: m.due_on,
                    description: m.description.filter(|d| !d.trim().is_empty()),
                    url: m.html_url,
                })
                .collect(),
            _ => Vec::new(),
        };

        let fetched_at_ms = unix_time_ms();
        {
            let mut guard = self.cache.lock().await;
            if guard.len() >= MAX_CACHE_ENTRIES
                && !guard.contains_key(&cache_key)
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.fetched_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
            guard.insert(
                cache_key,
                CachedGithubEntry {
                    fetched_at: Instant::now(),
                    fetched_at_ms,
                    repo_slug: repo_slug.clone(),
                    remote_host: parsed.host.clone(),
                    issues: issues.clone(),
                    milestones: milestones.clone(),
                    available_labels: available_labels.clone(),
                },
            );
        }

        let filtered_issues = filter_issues(
            &issues,
            label_filter.as_deref(),
            milestone_filter.as_deref(),
        );

        GithubSummaryResult {
            status: GithubAvailabilityStatus::Ready,
            repo_slug: Some(repo_slug),
            remote_host: Some(parsed.host),
            guidance_message: None,
            issues: filtered_issues,
            milestones,
            available_labels,
            cached: false,
            fetched_at_ms,
        }
    }
}

/// 解析済み GitHub リモート情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGithubRemote {
    pub host: String,
    pub owner: String,
    pub repo: String,
}

/// Git リモート URL から GitHub の `(host, owner, repo)` を厳格抽出する。
///
/// オプションインジェクション防止のため先頭ハイフン `-` や制御文字を含む識別子を拒否する。
pub fn parse_github_remote(raw_url: &str) -> Option<ParsedGithubRemote> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }

    let (host, path_part) = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, h)| h)
            .split(':')
            .next()?;
        (host, path)
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, h)| h)
            .split(':')
            .next()?;
        (host, path)
    } else {
        let rest = trimmed.strip_prefix("git@")?;
        let (host, path) = rest.split_once(':')?;
        (host, path)
    };

    let host_lower = host.trim().to_ascii_lowercase();
    if !is_valid_github_host(&host_lower) {
        return None;
    }

    let cleaned_path = path_part.trim_matches('/');
    let stripped_git = cleaned_path.strip_suffix(".git").unwrap_or(cleaned_path);
    let mut segments = stripped_git.split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    if segments.next().is_some() {
        return None;
    }

    if !is_safe_github_slug_part(owner) || !is_safe_github_slug_part(repo) {
        return None;
    }

    Some(ParsedGithubRemote {
        host: host_lower,
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

fn is_valid_github_host(host: &str) -> bool {
    if host.is_empty()
        || host.starts_with('-')
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return false;
    }
    host == "github.com"
        || host.ends_with(".github.com")
        || host.starts_with("github.")
        || host.contains(".ghe.")
}

fn is_safe_github_slug_part(part: &str) -> bool {
    if part.is_empty() || part.len() > 100 || part == "." || part == ".." || part.contains("..") {
        return false;
    }
    let bytes = part.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn sanitize_filter_value(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 200 || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn filter_issues(
    issues: &[GithubIssueItem],
    label_filter: Option<&str>,
    milestone_filter: Option<&str>,
) -> Vec<GithubIssueItem> {
    issues
        .iter()
        .filter(|issue| {
            if let Some(label) = label_filter
                && !issue
                    .labels
                    .iter()
                    .any(|l| l.name.eq_ignore_ascii_case(label))
            {
                return false;
            }
            if let Some(ms) = milestone_filter
                && !issue
                    .milestone_title
                    .as_deref()
                    .is_some_and(|title| title.eq_ignore_ascii_case(ms))
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

fn unavailable_result(
    status: GithubAvailabilityStatus,
    repo_slug: Option<String>,
    remote_host: Option<String>,
    guidance: &str,
    fetched_at_ms: u64,
) -> GithubSummaryResult {
    GithubSummaryResult {
        status,
        repo_slug,
        remote_host,
        guidance_message: Some(guidance.to_owned()),
        issues: Vec::new(),
        milestones: Vec::new(),
        available_labels: Vec::new(),
        cached: false,
        fetched_at_ms,
    }
}

fn is_gh_auth_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("gh auth login")
        || lower.contains("not logged into")
        || lower.contains("authentication")
        || lower.contains("no oauth token")
        || lower.contains("gh_token")
        || lower.contains("http 401")
}

fn summarize_stderr(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return "command exited with non-zero status".to_owned();
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed);
    let mut chars = first_line.chars();
    let head: String = chars.by_ref().take(240).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

async fn resolve_git_remote_url(ws_root: &Path) -> Result<Option<String>, String> {
    let origin_args = vec![
        "remote".to_owned(),
        "get-url".to_owned(),
        "--".to_owned(),
        "origin".to_owned(),
    ];
    match run_bounded_command("git", &origin_args, ws_root).await {
        Ok(out) if out.success => {
            let url = out.stdout.trim();
            if !url.is_empty() {
                return Ok(Some(url.to_owned()));
            }
        }
        Ok(_) => {}
        Err(CmdError::NotFound) => return Err("git command not found".to_owned()),
        Err(CmdError::Timeout) => return Err("git remote get-url timed out".to_owned()),
        Err(CmdError::Failed(msg)) => return Err(msg),
    }

    let list_args = vec!["remote".to_owned()];
    let list_out = match run_bounded_command("git", &list_args, ws_root).await {
        Ok(out) if out.success => out,
        Ok(_) => return Ok(None),
        Err(CmdError::NotFound) => return Err("git command not found".to_owned()),
        Err(CmdError::Timeout) => return Err("git remote timed out".to_owned()),
        Err(CmdError::Failed(msg)) => return Err(msg),
    };

    let Some(first_remote) = list_out
        .stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('-'))
    else {
        return Ok(None);
    };

    let url_args = vec![
        "remote".to_owned(),
        "get-url".to_owned(),
        "--".to_owned(),
        first_remote.to_owned(),
    ];
    match run_bounded_command("git", &url_args, ws_root).await {
        Ok(out) if out.success => {
            let url = out.stdout.trim();
            if url.is_empty() {
                Ok(None)
            } else {
                Ok(Some(url.to_owned()))
            }
        }
        Ok(_) => Ok(None),
        Err(CmdError::NotFound) => Err("git command not found".to_owned()),
        Err(CmdError::Timeout) => Err("git remote get-url timed out".to_owned()),
        Err(CmdError::Failed(msg)) => Err(msg),
    }
}

enum CmdError {
    NotFound,
    Timeout,
    Failed(String),
}

struct CmdOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

async fn run_bounded_command(
    program: &str,
    args: &[String],
    cwd: &Path,
) -> Result<CmdOutput, CmdError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("NO_COLOR", "1");

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            CmdError::NotFound
        } else {
            CmdError::Failed(err.to_string())
        }
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CmdError::Failed("failed to capture stdout".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CmdError::Failed("failed to capture stderr".to_owned()))?;

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout
            .take(MAX_STDOUT_BYTES as u64)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr
            .take(MAX_STDERR_BYTES as u64)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = match tokio::time::timeout(COMMAND_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(CmdError::Failed(err.to_string()));
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(KILL_WAIT_TIMEOUT, child.wait()).await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(CmdError::Timeout);
        }
    };

    let stdout_text = stdout_task.await.unwrap_or_default();
    let stderr_text = stderr_task.await.unwrap_or_default();

    Ok(CmdOutput {
        success: status.success(),
        stdout: stdout_text,
        stderr: stderr_text,
    })
}

#[derive(Deserialize)]
struct GhLabelJson {
    name: String,
    #[serde(default)]
    color: Option<String>,
}

#[derive(Deserialize)]
struct GhMilestoneRefJson {
    title: String,
}

#[derive(Deserialize)]
struct GhAuthorJson {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssueJson {
    number: u64,
    title: String,
    state: String,
    url: String,
    #[serde(default)]
    labels: Vec<GhLabelJson>,
    #[serde(default)]
    milestone: Option<GhMilestoneRefJson>,
    #[serde(default)]
    author: Option<GhAuthorJson>,
    #[serde(default)]
    updated_at: String,
}

#[derive(Deserialize)]
struct GhMilestoneJson {
    number: u64,
    title: String,
    state: String,
    #[serde(default)]
    open_issues: u32,
    #[serde(default)]
    closed_issues: u32,
    #[serde(default)]
    due_on: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_github_remote_accepts_https_and_ssh_and_rejects_option_injection() {
        let https = parse_github_remote("https://github.com/example-org/nexum-demo.git")
            .expect("https url");
        assert_eq!(https.host, "github.com");
        assert_eq!(https.owner, "example-org");
        assert_eq!(https.repo, "nexum-demo");

        let ssh = parse_github_remote("git@github.com:example-org/nexum-demo.git").expect("ssh");
        assert_eq!(ssh.owner, "example-org");
        assert_eq!(ssh.repo, "nexum-demo");

        let ssh_url =
            parse_github_remote("ssh://git@github.com/example-org/nexum-demo").expect("ssh url");
        assert_eq!(ssh_url.repo, "nexum-demo");

        // オプションインジェクション（先頭ハイフン）および非 GitHub ホストを拒否
        assert!(parse_github_remote("https://github.com/-bad/repo.git").is_none());
        assert!(parse_github_remote("https://github.com/org/-bad.git").is_none());
        assert!(parse_github_remote("https://gitlab.com/org/repo.git").is_none());
        assert!(parse_github_remote("https://github.com/org/../evil").is_none());
    }
}

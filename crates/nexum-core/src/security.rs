//! セキュリティ境界検証および定額プラン CLI 環境サニタイズ。

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nexum_contracts::ErrorCode;
use tokio::process::Command;

use crate::brand::BrandConfig;

#[cfg(any(windows, test))]
const WINDOWS_MAX_PATH: usize = 260;

/// 定額プラン CLI 起動時に親プロセスから必ず除去する従量課金 API キー・クラウド課金環境変数一覧。
pub const PLAN_CLI_STRIPPED_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "OPENROUTER_API_KEY",
];

/// `pty.create` で許可される既知シェル識別子ホワイトリスト。
pub const ALLOWED_PTY_SHELLS: &[&str] = &["pwsh", "powershell", "cmd", "bash", "zsh", "sh", "fish"];

/// セキュリティ境界違反エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityError {
    EmptyPath,
    PathNotFound(String),
    NotADirectory(String),
    PathOutsideBoundary(String),
    InvalidGitBranchName(String),
    InvalidPtyShell(String),
    Io(String),
}

impl SecurityError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::PathOutsideBoundary(_) => ErrorCode::PathDenied,
            Self::EmptyPath
            | Self::NotADirectory(_)
            | Self::InvalidGitBranchName(_)
            | Self::InvalidPtyShell(_) => ErrorCode::InvalidParams,
            Self::PathNotFound(_) => ErrorCode::NotFound,
            Self::Io(_) => ErrorCode::InternalError,
        }
    }
}

impl fmt::Display for SecurityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => write!(f, "path must not be empty"),
            Self::PathNotFound(path) => write!(f, "path does not exist: {path}"),
            Self::NotADirectory(path) => write!(f, "path is not a directory: {path}"),
            Self::PathOutsideBoundary(path) => {
                write!(f, "path is outside allowed workspace boundary: {path}")
            }
            Self::InvalidGitBranchName(name) => write!(f, "invalid git branch name: {name}"),
            Self::InvalidPtyShell(shell) => write!(f, "disallowed PTY shell: {shell}"),
            Self::Io(msg) => write!(f, "filesystem validation error: {msg}"),
        }
    }
}

impl std::error::Error for SecurityError {}

/// Windows の `fs::canonicalize` が付与する `\\?\` verbatim プレフィックスを、
/// 通常パス長（`MAX_PATH` 未満）のドライブパスおよび UNC パスから除去する。
///
/// デバイスパス・`MAX_PATH` 以上の超長パス・非 Windows 環境では入力をそのまま維持する。
pub fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(raw) = path.to_str() {
            let stripped = strip_windows_verbatim_prefix_str(raw);
            if stripped != raw {
                return PathBuf::from(stripped);
            }
        }
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_prefix_str(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        if !rest.is_empty() {
            let unc = format!(r"\\{rest}");
            if unc.encode_utf16().count() < WINDOWS_MAX_PATH {
                return unc;
            }
        }
        return raw.to_owned();
    }

    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
            && rest.encode_utf16().count() < WINDOWS_MAX_PATH
        {
            return rest.to_owned();
        }
    }

    raw.to_owned()
}

fn canonicalize_workspace_dir(path: &Path) -> Result<PathBuf, SecurityError> {
    if path.as_os_str().is_empty() {
        return Err(SecurityError::EmptyPath);
    }

    let canonical = fs::canonicalize(path).map_err(|err| map_canonicalize_err(path, err))?;
    if !canonical.is_dir() {
        return Err(SecurityError::NotADirectory(
            strip_windows_verbatim_prefix(canonical)
                .to_string_lossy()
                .into_owned(),
        ));
    }

    Ok(canonical)
}

/// ワークスペースルートパスを検証し、実在ディレクトリの正規化パスを返す。
pub fn validate_workspace_root(path: &Path) -> Result<PathBuf, SecurityError> {
    let canonical = canonicalize_workspace_dir(path)?;
    Ok(strip_windows_verbatim_prefix(canonical))
}

/// 候補作業ディレクトリを正規化し、許可されたルート（ワークスペースまたは配下 worktree）内に
/// 閉じ込められていることを検証する（シンボリックリンク経由の境界脱出も防止する）。
pub fn validate_confined_workdir(
    candidate: &Path,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, SecurityError> {
    let canonical_candidate = canonicalize_workspace_dir(candidate)?;

    for root in allowed_roots {
        if let Ok(canonical_root) = fs::canonicalize(root)
            && canonical_root.is_dir()
            && canonical_candidate.starts_with(&canonical_root)
        {
            return Ok(strip_windows_verbatim_prefix(canonical_candidate));
        }
    }

    Err(SecurityError::PathOutsideBoundary(
        strip_windows_verbatim_prefix(canonical_candidate)
            .to_string_lossy()
            .into_owned(),
    ))
}

/// Git ブランチ名の安全性を検証する（引数インジェクション・ref 構文違反・Windows 予約名を拒否）。
pub fn validate_git_branch_name(branch: &str) -> Result<(), SecurityError> {
    if branch.is_empty()
        || branch == "@"
        || branch.eq_ignore_ascii_case("HEAD")
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.starts_with('.')
        || branch.ends_with('.')
        || branch.ends_with(".lock")
        || branch.contains("//")
        || branch.contains("..")
        || branch.contains("@{")
    {
        return Err(SecurityError::InvalidGitBranchName(branch.to_owned()));
    }

    for ch in branch.chars() {
        if ch.is_whitespace()
            || ch.is_control()
            || ch == '\x7f'
            || matches!(
                ch,
                '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '<' | '>' | '"' | '|'
            )
        {
            return Err(SecurityError::InvalidGitBranchName(branch.to_owned()));
        }
    }

    for segment in branch.split('/') {
        if segment.is_empty()
            || segment.starts_with('.')
            || segment.ends_with('.')
            || segment.ends_with(".lock")
            || is_windows_reserved_device_name(segment)
        {
            return Err(SecurityError::InvalidGitBranchName(branch.to_owned()));
        }
    }

    Ok(())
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

/// 定額プラン認証 CLI（`AuthLayer::PlanCli`）の子プロセス生成時に、
/// 従量課金 API キー・クラウド課金環境変数および `NEXUM_*` / ブランド CLI プレフィックス環境変数を
/// 親環境と `Command` 事前設定値の双方からすべて除去する。
///
/// 定額プラン認証が失敗した際に従量 API 課金へ無断フォールバックすることを防ぐ。
pub fn sanitize_plan_cli_env(cmd: &mut Command) {
    let brand_prefix = format!("{}_", BrandConfig::load().cli_name.to_ascii_uppercase());

    for var in PLAN_CLI_STRIPPED_ENV_VARS {
        cmd.env_remove(var);
    }

    let is_blocked_key = |key: &OsStr| -> bool {
        let key_upper = key.to_string_lossy().to_ascii_uppercase();
        key_upper.starts_with("NEXUM_")
            || key_upper.starts_with(&brand_prefix)
            || PLAN_CLI_STRIPPED_ENV_VARS
                .iter()
                .any(|blocked| *blocked == key_upper)
    };

    let mut keys_to_remove: Vec<OsString> = Vec::new();

    for (key, _) in std::env::vars_os() {
        if is_blocked_key(&key) {
            keys_to_remove.push(key);
        }
    }

    for (key, _) in cmd.as_std().get_envs() {
        if is_blocked_key(key) {
            keys_to_remove.push(key.to_os_string());
        }
    }

    for key in keys_to_remove {
        cmd.env_remove(key);
    }
}

/// PTY 起動シェル指定をホワイトリスト検証する（パス区切りや任意コマンドを拒否）。
///
/// 小文字の正規シェル識別子のみ許可（大文字・`.exe`・パス区切り不可）。
pub fn validate_pty_shell(shell: Option<&str>) -> Result<Option<String>, SecurityError> {
    let Some(raw) = shell else {
        return Ok(None);
    };

    if raw.is_empty()
        || raw.contains('/')
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(SecurityError::InvalidPtyShell(raw.to_owned()));
    }

    if ALLOWED_PTY_SHELLS.contains(&raw) {
        Ok(Some(raw.to_owned()))
    } else {
        Err(SecurityError::InvalidPtyShell(raw.to_owned()))
    }
}

fn map_canonicalize_err(path: &Path, err: io::Error) -> SecurityError {
    if err.kind() == io::ErrorKind::NotFound {
        SecurityError::PathNotFound(path.to_string_lossy().into_owned())
    } else {
        SecurityError::Io(format!("{}: {err}", path.to_string_lossy()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::new_id;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexum-sec-test-{label}-{}", new_id("tmp")));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn ワークスペースルート検証が正常ディレクトリを受理しファイルや不在パスを拒否する() {
        let root = make_temp_dir("ws");
        let file = root.join("sample.txt");
        fs::write(&file, "hello").expect("write file");

        let canonical = validate_workspace_root(&root).expect("valid dir");
        assert!(canonical.is_dir());
        #[cfg(windows)]
        assert!(
            !canonical.to_string_lossy().starts_with(r"\\?\"),
            "Windows 通常パスから verbatim プレフィックスが除去されるべき: {canonical:?}"
        );

        assert_eq!(
            validate_workspace_root(Path::new("")),
            Err(SecurityError::EmptyPath)
        );
        assert!(matches!(
            validate_workspace_root(&file),
            Err(SecurityError::NotADirectory(_))
        ));
        assert!(matches!(
            validate_workspace_root(&root.join("does-not-exist")),
            Err(SecurityError::PathNotFound(_))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_verbatimプレフィックス除去が通常ドライブとuncを変換し長パスや非verbatimを維持する() {
        assert_eq!(strip_windows_verbatim_prefix_str(r"\\?\C:\foo"), r"C:\foo");
        assert_eq!(
            strip_windows_verbatim_prefix_str(r"\\?\UNC\srv\share\dir"),
            r"\\srv\share\dir"
        );

        let long_path = format!(r"\\?\C:\{}", "a".repeat(260));
        assert_eq!(strip_windows_verbatim_prefix_str(&long_path), long_path);

        let long_unc = format!(r"\\?\UNC\srv\share\{}", "b".repeat(250));
        assert_eq!(strip_windows_verbatim_prefix_str(&long_unc), long_unc);

        let device_path = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\dir";
        assert_eq!(strip_windows_verbatim_prefix_str(device_path), device_path);

        assert_eq!(
            strip_windows_verbatim_prefix_str(r"C:\foo\bar"),
            r"C:\foo\bar"
        );
        assert_eq!(strip_windows_verbatim_prefix_str("/tmp/foo"), "/tmp/foo");
    }

    #[test]
    fn 閉じ込め検証が許可ルート配下を受理しルート外やトラバーサルや兄弟プレフィックス衝突を拒否する()
     {
        let base = make_temp_dir("confine-base");
        let allowed = base.join("foo");
        let nested = allowed.join("packages").join("app");
        let sibling_prefix = base.join("foobar");
        let outside = base.join("outside");
        fs::create_dir_all(&nested).expect("create nested");
        fs::create_dir_all(&sibling_prefix).expect("create sibling_prefix");
        fs::create_dir_all(&outside).expect("create outside");

        let ok = validate_confined_workdir(&nested, std::slice::from_ref(&allowed))
            .expect("nested should be allowed");
        assert!(ok.ends_with(Path::new("packages").join("app")));
        #[cfg(windows)]
        assert!(
            !ok.to_string_lossy().starts_with(r"\\?\"),
            "Windows 通常パスから verbatim プレフィックスが除去されるべき: {ok:?}"
        );

        let err = validate_confined_workdir(&outside, std::slice::from_ref(&allowed))
            .expect_err("outside must be rejected");
        assert!(matches!(err, SecurityError::PathOutsideBoundary(_)));
        assert_eq!(err.error_code(), ErrorCode::PathDenied);

        let traversal = allowed.join("..").join("outside");
        let err_traversal = validate_confined_workdir(&traversal, std::slice::from_ref(&allowed))
            .expect_err("traversal outside allowed root must be rejected");
        assert!(matches!(
            err_traversal,
            SecurityError::PathOutsideBoundary(_)
        ));
        assert_eq!(err_traversal.error_code(), ErrorCode::PathDenied);

        let err_sibling =
            validate_confined_workdir(&sibling_prefix, std::slice::from_ref(&allowed))
                .expect_err("sibling prefix collision (foo vs foobar) must be rejected");
        assert!(matches!(err_sibling, SecurityError::PathOutsideBoundary(_)));
        assert_eq!(err_sibling.error_code(), ErrorCode::PathDenied);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn gitブランチ名検証が安全な名前を受理し危険なパターンをすべて拒否する() {
        for valid in [
            "main",
            "develop",
            "feature/issue-11",
            "feature/head",
            "release/0.2",
            "fix_1",
            "console",
            "commit",
        ] {
            assert!(
                validate_git_branch_name(valid).is_ok(),
                "expected valid branch: {valid}"
            );
        }

        let invalid_cases = [
            "",
            "HEAD",
            "head",
            "Head",
            "-flag",
            "--upload-pack=evil",
            "a..b",
            "has space",
            "has\ttab",
            "has\nnewline",
            "bad~1",
            "bad^2",
            "bad:ref",
            "bad?q",
            "bad*glob",
            "bad[0]",
            "bad\\slash",
            "bad<lt",
            "bad>gt",
            "bad\"quote",
            "bad|pipe",
            "branch.lock",
            "dir.lock/name",
            "foo./bar",
            "con",
            "CON",
            "feature/nul",
            "aux.1",
            "COM1",
            "lpt9.txt",
            "/leading",
            "trailing/",
            "double//slash",
            "ref@{0}",
            "@",
            ".hidden",
            "dir/.hidden",
        ];
        for invalid in invalid_cases {
            assert!(
                validate_git_branch_name(invalid).is_err(),
                "expected invalid branch: {invalid:?}"
            );
        }
    }

    #[test]
    fn ptyシェル検証がホワイトリストのみ許可しパス区切りや任意コマンドを拒否する() {
        assert_eq!(validate_pty_shell(None), Ok(None));
        for allowed in ALLOWED_PTY_SHELLS {
            assert_eq!(
                validate_pty_shell(Some(allowed)),
                Ok(Some((*allowed).to_owned()))
            );
        }

        for denied in [
            "",
            "/bin/bash",
            "C:\\Windows\\System32\\cmd.exe",
            "bash -c whoami",
            "python",
            "node",
            "../sh",
        ] {
            assert!(
                validate_pty_shell(Some(denied)).is_err(),
                "expected denied shell: {denied:?}"
            );
        }
    }

    #[test]
    fn 定額プランcli環境サニタイズが従量apiキーとクラウド課金キーとnexum変数を大小文字非区別で除去する()
     {
        let mut cmd = Command::new("echo");
        cmd.env("ANTHROPIC_API_KEY", "sk-test-dummy");
        cmd.env("openai_api_key", "y");
        cmd.env("CODEX_API_KEY", "sk-test-dummy");
        cmd.env("GEMINI_API_KEY", "gm-test-dummy");
        cmd.env("GOOGLE_API_KEY", "gg-test-dummy");
        cmd.env("ANTHROPIC_AUTH_TOKEN", "tok-test-dummy");
        cmd.env("CLAUDE_CODE_USE_BEDROCK", "1");
        cmd.env("NEXUM_AUTH_TOKEN", "x");
        cmd.env("SAFE_KEEP_VAR", "keep");

        sanitize_plan_cli_env(&mut cmd);

        let envs: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();

        for blocked in PLAN_CLI_STRIPPED_ENV_VARS {
            let matching: Vec<&(String, Option<String>)> = envs
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(blocked))
                .collect();
            assert!(
                !matching.is_empty(),
                "expected explicit removal for {blocked}"
            );
            for (k, v) in matching {
                assert_eq!(*v, None, "{k} must be removed");
            }
        }

        for dynamic_blocked in [
            "NEXUM_AUTH_TOKEN",
            "openai_api_key",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            let matching: Vec<&(String, Option<String>)> = envs
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(dynamic_blocked))
                .collect();
            assert!(
                !matching.is_empty(),
                "expected explicit removal for {dynamic_blocked}"
            );
            for (k, v) in matching {
                assert_eq!(*v, None, "{k} must be removed");
            }
        }

        let kept = envs
            .iter()
            .find(|(k, _)| k == "SAFE_KEEP_VAR")
            .expect("SAFE_KEEP_VAR should remain");
        assert_eq!(kept.1.as_deref(), Some("keep"));
    }
}

//! セキュリティ境界検証および定額プラン CLI 環境サニタイズ。

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use nexum_contracts::ErrorCode;
use tokio::process::Command;
use url::{Host, Url};

use crate::brand::BrandConfig;

/// セッションインポート対象ファイルの最大サイズ上限（64 MiB）。
pub const MAX_IMPORT_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// SQLite スナップショットインポート対象（TempDir 複製フォールバック経路）の最大サイズ上限（512 MiB）。
pub const MAX_IMPORT_SQLITE_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;

/// SQLite ゼロコピー直接読み取り専用 WAL MVCC 経路の最大サイズ上限（16 GiB）。
pub const MAX_IMPORT_SQLITE_DIRECT_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// TempDir 複製よりもゼロコピー直接読み取りを優先する閾値（64 MiB）。
pub const DIRECT_SQLITE_PREFER_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;

/// インポート対象として明示拒否する他アプリ内部データベースファイル拡張子。
const BLOCKED_IMPORT_DB_SUFFIXES: &[&str] = &[
    ".sqlite",
    ".sqlite3",
    ".db",
    ".db-wal",
    ".db-shm",
    ".db-journal",
    ".sqlite-wal",
    ".sqlite-shm",
    ".sqlite-journal",
    ".sqlite3-wal",
    ".sqlite3-shm",
    ".sqlite3-journal",
    ".vscdb",
    ".vscdb-wal",
    ".vscdb-shm",
    ".vscdb-journal",
    ".vscdb.backup",
];

/// SQLite スナップショットインポートで許可する本体 DB 拡張子ホワイトリスト。
const ALLOWED_IMPORT_SQLITE_SUFFIXES: &[&str] = &[".sqlite", ".sqlite3", ".db", ".vscdb"];

/// SQLite スナップショットインポートで単体指定を拒否する随伴ファイル拡張子。
const BLOCKED_IMPORT_SQLITE_COMPANION_SUFFIXES: &[&str] = &["-wal", "-shm", "-journal", ".backup"];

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
    SsrfBlocked(String),
    ImportSourceDenied(String),
    ImportFileTooLarge {
        path: String,
        size_bytes: u64,
        limit_bytes: u64,
    },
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
            Self::SsrfBlocked(_) => ErrorCode::SsrfBlocked,
            Self::ImportSourceDenied(_) | Self::ImportFileTooLarge { .. } => {
                ErrorCode::ImportParseFailed
            }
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
            Self::SsrfBlocked(reason) => write!(f, "outbound URL blocked by SSRF policy: {reason}"),
            Self::ImportSourceDenied(reason) => write!(f, "import source denied: {reason}"),
            Self::ImportFileTooLarge {
                path,
                size_bytes,
                limit_bytes,
            } => write!(
                f,
                "import source file exceeds limit ({size_bytes} > {limit_bytes} bytes): {path}"
            ),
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

/// `candidate` が `base` と一致するか、またはその配下にあるかをコンポーネント単位で判定する。
///
/// Windows では `\\?\` verbatim プレフィックス差異および大小文字差異を正規化して比較し、
/// 兄弟プレフィックス衝突（例: `C:\repo` と `C:\repo-secret`）を拒否する。
pub fn path_is_within(candidate: &Path, base: &Path) -> bool {
    #[cfg(windows)]
    {
        let base_comps = normalized_windows_components(base);
        if base_comps.is_empty() {
            return false;
        }
        let cand_comps = normalized_windows_components(candidate);
        cand_comps.len() >= base_comps.len()
            && base_comps
                .iter()
                .zip(cand_comps.iter())
                .all(|(b, c)| b == c)
    }

    #[cfg(not(windows))]
    {
        if base.as_os_str().is_empty() {
            return false;
        }
        candidate.starts_with(base)
    }
}

/// 2 つのパスが同一位置を指すかをコンポーネント単位で判定する（Windows 大小文字・`\\?\` 正規化対応）。
pub fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let a_comps = normalized_windows_components(a);
        let b_comps = normalized_windows_components(b);
        !a_comps.is_empty() && a_comps == b_comps
    }

    #[cfg(not(windows))]
    {
        !a.as_os_str().is_empty() && a == b
    }
}

fn is_symlink_or_reparse_point_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn read_gitdir_pointer(dot_git_file: &Path, base_dir: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(dot_git_file).ok()?;
    if is_symlink_or_reparse_point_meta(&meta) || !meta.is_file() || meta.len() > 8192 {
        return None;
    }
    let content = fs::read_to_string(dot_git_file).ok()?;
    let line = content.lines().next()?.trim();
    let raw = line
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let p = Path::new(raw);
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    fs::canonicalize(resolved).ok()
}

fn resolve_git_common_dir(workspace_root: &Path) -> Option<PathBuf> {
    let canon_ws = fs::canonicalize(workspace_root).ok()?;
    let dot_git = canon_ws.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if is_symlink_or_reparse_point_meta(&meta) {
        return None;
    }
    if meta.is_dir() {
        return fs::canonicalize(&dot_git).ok();
    }
    if meta.is_file() {
        let gitdir = read_gitdir_pointer(&dot_git, &canon_ws)?;
        let commondir_file = gitdir.join("commondir");
        if let Ok(cm_meta) = fs::symlink_metadata(&commondir_file)
            && !is_symlink_or_reparse_point_meta(&cm_meta)
            && cm_meta.is_file()
            && cm_meta.len() <= 4096
            && let Ok(rel) = fs::read_to_string(&commondir_file)
        {
            let trimmed = rel.trim();
            if !trimmed.is_empty() {
                let p = Path::new(trimmed);
                let resolved = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    gitdir.join(p)
                };
                return fs::canonicalize(resolved).ok();
            }
        }
        if gitdir.parent().and_then(|p| p.file_name()) == Some(OsStr::new("worktrees")) {
            return gitdir
                .parent()
                .and_then(Path::parent)
                .and_then(|p| fs::canonicalize(p).ok());
        }
    }
    None
}

/// 候補ディレクトリ `candidate_wt` が `workspace_root` と同一リポジトリに属する
/// 実在・非 symlink の Git Worktree であるかを双方向の `.git` ポインタで検証する。
pub fn is_verified_git_worktree(candidate_wt: &Path, workspace_root: &Path) -> bool {
    let Some(common_git_dir) = resolve_git_common_dir(workspace_root) else {
        return false;
    };
    let Ok(wt_meta) = fs::symlink_metadata(candidate_wt) else {
        return false;
    };
    if is_symlink_or_reparse_point_meta(&wt_meta) || !wt_meta.is_dir() {
        return false;
    }
    let Ok(canon_wt) = fs::canonicalize(candidate_wt) else {
        return false;
    };

    let wt_dot_git = canon_wt.join(".git");
    let Ok(dot_git_meta) = fs::symlink_metadata(&wt_dot_git) else {
        return false;
    };
    if is_symlink_or_reparse_point_meta(&dot_git_meta) {
        return false;
    }

    // ワークスペース自体がリンクド Worktree で候補がメインリポジトリの場合
    if dot_git_meta.is_dir() {
        return fs::canonicalize(&wt_dot_git)
            .ok()
            .is_some_and(|canon_dot_git| paths_equal(&canon_dot_git, &common_git_dir));
    }

    if !dot_git_meta.is_file() {
        return false;
    }

    // 候補 Worktree の `.git` ファイルが `<common_git_dir>/worktrees/<entry>` を指していることを検証
    let Some(canon_gitdir) = read_gitdir_pointer(&wt_dot_git, &canon_wt) else {
        return false;
    };
    let Ok(expected_worktrees_meta_dir) = fs::canonicalize(common_git_dir.join("worktrees")) else {
        return false;
    };
    if !canon_gitdir
        .parent()
        .is_some_and(|p| paths_equal(p, &expected_worktrees_meta_dir))
    {
        return false;
    }

    // 逆方向: `<common_git_dir>/worktrees/<entry>/gitdir` が候補 Worktree の `.git` を指すことを検証
    let back_ptr_file = canon_gitdir.join("gitdir");
    let Ok(back_meta) = fs::symlink_metadata(&back_ptr_file) else {
        return false;
    };
    if is_symlink_or_reparse_point_meta(&back_meta)
        || !back_meta.is_file()
        || back_meta.len() > 8192
    {
        return false;
    }
    let Ok(back_content) = fs::read_to_string(&back_ptr_file) else {
        return false;
    };
    let Some(raw_back) = back_content
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let back_path = Path::new(raw_back);
    let resolved_back = if back_path.is_absolute() {
        back_path.to_path_buf()
    } else {
        canon_gitdir.join(back_path)
    };
    let Ok(canon_back) = fs::canonicalize(resolved_back) else {
        return false;
    };
    let Ok(canon_wt_dot_git) = fs::canonicalize(&wt_dot_git) else {
        return false;
    };
    paths_equal(&canon_back, &canon_wt_dot_git)
}

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum NormalizedWinComponent {
    Disk(u8),
    Unc(String, String),
    OtherPrefix(String),
    RootDir,
    CurDir,
    ParentDir,
    Normal(String),
}

#[cfg(windows)]
fn normalized_windows_components(path: &Path) -> Vec<NormalizedWinComponent> {
    use std::path::{Component, Prefix};

    path.components()
        .map(|comp| match comp {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    NormalizedWinComponent::Disk(drive.to_ascii_lowercase())
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    NormalizedWinComponent::Unc(
                        server.to_string_lossy().to_lowercase(),
                        share.to_string_lossy().to_lowercase(),
                    )
                }
                Prefix::DeviceNS(dev) => {
                    NormalizedWinComponent::OtherPrefix(dev.to_string_lossy().to_lowercase())
                }
                Prefix::Verbatim(raw) => {
                    NormalizedWinComponent::OtherPrefix(raw.to_string_lossy().to_lowercase())
                }
            },
            Component::RootDir => NormalizedWinComponent::RootDir,
            Component::CurDir => NormalizedWinComponent::CurDir,
            Component::ParentDir => NormalizedWinComponent::ParentDir,
            Component::Normal(seg) => {
                NormalizedWinComponent::Normal(seg.to_string_lossy().to_lowercase())
            }
        })
        .collect()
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

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_this_network = octets[0] == 0; // 0.0.0.0/8
    let is_ietf_protocol = octets[0] == 192 && octets[1] == 0 && octets[2] == 0; // 192.0.0.0/24
    let is_benchmark = octets[0] == 198 && (octets[1] & 0b1111_1110) == 18; // 198.18.0.0/15
    let is_reserved = octets[0] >= 240; // 240.0.0.0/4

    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat
        || is_this_network
        || is_ietf_protocol
        || is_benchmark
        || is_reserved
}

fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }

    let segments = ip.segments();
    // IPv4-compatible IPv6 (::a.b.c.d)
    if segments[0..6] == [0, 0, 0, 0, 0, 0] && (segments[6] != 0 || segments[7] > 1) {
        let v4 = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            (segments[6] & 0xff) as u8,
            (segments[7] >> 8) as u8,
            (segments[7] & 0xff) as u8,
        );
        return is_disallowed_ipv4(v4);
    }

    let is_ula = (segments[0] & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (segments[0] & 0xffc0) == 0xfe80; // fe80::/10
    let is_site_local = (segments[0] & 0xffc0) == 0xfec0; // fec0::/10
    let is_documentation = segments[0] == 0x2001 && segments[1] == 0x0db8; // 2001:db8::/32
    let is_nat64_well_known =
        segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0]; // 64:ff9b::/96
    let is_nat64_local = segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001; // 64:ff9b:1::/48
    let is_ipv4_translated =
        segments[0..4] == [0, 0, 0, 0] && segments[4] == 0xffff && segments[5] == 0; // ::ffff:0:0:0/96
    let is_discard_only = segments[0] == 0x0100 && segments[1..4] == [0, 0, 0]; // 100::/64

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ula
        || is_link_local
        || is_site_local
        || is_documentation
        || is_nat64_well_known
        || is_nat64_local
        || is_ipv4_translated
        || is_discard_only
}

/// DNS 解決後の実際の `IpAddr` に対して SSRF プライベート/予約レンジ遮断を適用する。
pub fn validate_resolved_ip_not_private(ip: IpAddr) -> Result<(), SecurityError> {
    let blocked = match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    };
    if blocked {
        Err(SecurityError::SsrfBlocked(format!(
            "private or reserved IP address is not allowed: {ip}"
        )))
    } else {
        Ok(())
    }
}

fn is_blocked_endpoint_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_this_network = octets[0] == 0; // 0.0.0.0/8
    is_this_network
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
}

fn is_blocked_endpoint_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_endpoint_ipv4(v4);
    }

    let segments = ip.segments();
    // IPv4-compatible IPv6 (::a.b.c.d、:: と ::1 を除く)
    if segments[0..6] == [0, 0, 0, 0, 0, 0] && (segments[6] != 0 || segments[7] > 1) {
        let v4 = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            (segments[6] & 0xff) as u8,
            (segments[7] >> 8) as u8,
            (segments[7] & 0xff) as u8,
        );
        return is_blocked_endpoint_ipv4(v4);
    }

    let is_link_local = (segments[0] & 0xffc0) == 0xfe80; // fe80::/10
    let is_aws_imds_v6 = segments[0] == 0xfd00 && segments[1] == 0x0ec2; // fd00:ec2::/32
    let is_nat64_well_known =
        segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0]; // 64:ff9b::/96
    let is_nat64_local = segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001; // 64:ff9b:1::/48
    let is_ipv4_translated =
        segments[0..4] == [0, 0, 0, 0] && segments[4] == 0xffff && segments[5] == 0; // ::ffff:0:0:0/96

    ip.is_unspecified()
        || ip.is_multicast()
        || is_link_local
        || is_aws_imds_v6
        || is_nat64_well_known
        || is_nat64_local
        || is_ipv4_translated
}

/// 厳格なループバック IP（`127.0.0.0/8` または `::1`）か判定する。
pub fn is_strict_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

/// プロバイダーエンドポイント URL の SSRF 検証を行う。
///
/// - `http://` / `https://` のみ許可し、`userinfo` (`user:pass@`)・`?query`・`#fragment` を拒否する。
/// - ホスト末尾の `.` を正規化し、クラウドメタデータホスト名・`0.0.0.0/8`・`169.254.0.0/16`・
///   `fe80::/10`・`fd00:ec2::/32`・IPv4-mapped・IPv4-compatible・NAT64・IPv4-translated を遮断する。
/// - `local_only == true`（`NoneLocalOnly` / Ollama 等）の場合、ループバック（`127.0.0.0/8`, `::1`, `localhost`）のみ許可する。
pub fn validate_provider_endpoint_url(raw: &str, local_only: bool) -> Result<Url, SecurityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SecurityError::SsrfBlocked(
            "endpoint URL must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SecurityError::SsrfBlocked(
            "endpoint URL must not contain whitespace or control characters".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|err| SecurityError::SsrfBlocked(format!("invalid endpoint URL syntax: {err}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(SecurityError::SsrfBlocked(format!(
            "endpoint URL must use http:// or https:// scheme (got '{}')",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SecurityError::SsrfBlocked(
            "endpoint URL userinfo is not allowed".to_owned(),
        ));
    }
    if parsed.query().is_some() {
        return Err(SecurityError::SsrfBlocked(
            "endpoint URL query string is not allowed".to_owned(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(SecurityError::SsrfBlocked(
            "endpoint URL fragment is not allowed".to_owned(),
        ));
    }

    let host = parsed
        .host()
        .ok_or_else(|| SecurityError::SsrfBlocked("endpoint URL host is required".to_owned()))?;

    let validate_ip = |ip: IpAddr| -> Result<(), SecurityError> {
        let blocked = match ip {
            IpAddr::V4(v4) => is_blocked_endpoint_ipv4(v4),
            IpAddr::V6(v6) => is_blocked_endpoint_ipv6(v6),
        };
        if blocked {
            return Err(SecurityError::SsrfBlocked(format!(
                "metadata or reserved IP address is not allowed: {ip}"
            )));
        }
        if local_only && !is_strict_loopback_ip(ip) {
            return Err(SecurityError::SsrfBlocked(format!(
                "local-only endpoint must use a loopback IP address (got {ip})"
            )));
        }
        Ok(())
    };

    match host {
        Host::Ipv4(v4) => validate_ip(IpAddr::V4(v4))?,
        Host::Ipv6(v6) => validate_ip(IpAddr::V6(v6))?,
        Host::Domain(domain) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty() {
                return Err(SecurityError::SsrfBlocked(
                    "endpoint URL host must not be empty".to_owned(),
                ));
            }
            if normalized == "metadata.google.internal"
                || normalized == "metadata"
                || normalized.ends_with(".metadata.google.internal")
            {
                return Err(SecurityError::SsrfBlocked(format!(
                    "metadata hostname is not allowed: {domain}"
                )));
            }
            if let Ok(ip) = normalized.parse::<IpAddr>() {
                validate_ip(ip)?;
            } else if local_only && normalized != "localhost" && !normalized.ends_with(".localhost")
            {
                return Err(SecurityError::SsrfBlocked(format!(
                    "local-only endpoint must use localhost or loopback IP (got '{domain}')"
                )));
            }
        }
    }

    Ok(parsed)
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Ipv4(v4) => v4.is_loopback(),
        Host::Ipv6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            lower == "localhost" || lower.ends_with(".localhost")
        }
    }
}

/// 外向き通知 URL（Web Push / 補助 Webhook）の HTTPS・SSRF ポリシー検証を行う。
///
/// 本番経路では必ず `allow_localhost_for_tests = false` で呼び出すこと。
/// ユーザー情報 (`user:pass@`)、非 HTTPS スキーム、ループバック、リンクローカル、
/// プライベート IP、CGNAT、IPv6 ULA、IPv4-mapped IPv6、`.local`/`.internal`/`localhost` を拒否する。
pub fn validate_outbound_https_url(
    raw: &str,
    allow_localhost_for_tests: bool,
) -> Result<Url, SecurityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SecurityError::SsrfBlocked(
            "URL must not be empty".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|err| SecurityError::SsrfBlocked(format!("invalid URL syntax: {err}")))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SecurityError::SsrfBlocked(
            "URL userinfo is not allowed".to_owned(),
        ));
    }

    let host = parsed
        .host()
        .ok_or_else(|| SecurityError::SsrfBlocked("URL host is required".to_owned()))?;

    let is_loopback = is_loopback_host(&host);
    if allow_localhost_for_tests && is_loopback {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(SecurityError::SsrfBlocked(format!(
                "unsupported scheme: {}",
                parsed.scheme()
            )));
        }
        return Ok(parsed);
    }

    if parsed.scheme() != "https" {
        return Err(SecurityError::SsrfBlocked(format!(
            "only https:// scheme is allowed (got '{}')",
            parsed.scheme()
        )));
    }

    match host {
        Host::Ipv4(v4) => validate_resolved_ip_not_private(IpAddr::V4(v4))?,
        Host::Ipv6(v6) => validate_resolved_ip_not_private(IpAddr::V6(v6))?,
        Host::Domain(domain) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || !normalized.contains('.')
                || normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized.ends_with(".local")
                || normalized.ends_with(".internal")
                || normalized.ends_with(".localdomain")
                || normalized.ends_with(".home.arpa")
            {
                return Err(SecurityError::SsrfBlocked(format!(
                    "internal or local domain is not allowed: {domain}"
                )));
            }
            if let Ok(ip) = normalized.parse::<IpAddr>() {
                validate_resolved_ip_not_private(ip)?;
            }
        }
    }

    Ok(parsed)
}

fn is_api_version_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    bytes.len() >= 2
        && (bytes[0] == b'v' || bytes[0] == b'V')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

/// Discord / Slack / ntfy 等の Webhook URL から秘密トークン部分・クエリ・フラグメントを決定論的にマスクする。
pub fn mask_webhook_url(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return "[invalid-url]".to_owned();
    };
    let Some(host) = parsed.host_str() else {
        return "[invalid-url]".to_owned();
    };

    let authority = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    if segments.len() >= 2
        && segments[0].eq_ignore_ascii_case("api")
        && segments[1].eq_ignore_ascii_case("webhooks")
    {
        return format!("{}://{authority}/api/webhooks/***", parsed.scheme());
    }
    if segments.len() >= 3
        && segments[0].eq_ignore_ascii_case("api")
        && is_api_version_segment(segments[1])
        && segments[2].eq_ignore_ascii_case("webhooks")
    {
        return format!(
            "{}://{authority}/api/{}/webhooks/***",
            parsed.scheme(),
            segments[1].to_ascii_lowercase()
        );
    }
    if !segments.is_empty() && segments[0].eq_ignore_ascii_case("services") {
        return format!("{}://{authority}/services/***", parsed.scheme());
    }

    format!("{}://{authority}/***", parsed.scheme())
}

fn has_blocked_import_db_suffix(path: &Path) -> bool {
    let Some(file_name) = path.file_name() else {
        return false;
    };
    let lossy = file_name.to_string_lossy();
    if lossy.contains(':') {
        return true;
    }
    let lower = lossy.to_ascii_lowercase();
    BLOCKED_IMPORT_DB_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// セッションインポート元ファイルパスを検証する。
///
/// NUL バイト拒否、他アプリ内部 SQLite DB 拡張子拒否、通常ファイル確認、64 MiB 上限検査を行う。
pub fn validate_import_source_path(path: &Path) -> Result<PathBuf, SecurityError> {
    if path.as_os_str().is_empty() {
        return Err(SecurityError::EmptyPath);
    }

    let raw_str = path.to_string_lossy();
    if raw_str.contains('\0') {
        return Err(SecurityError::ImportSourceDenied(
            "path must not contain NUL bytes".to_owned(),
        ));
    }

    if has_blocked_import_db_suffix(path) {
        return Err(SecurityError::ImportSourceDenied(
            "internal database files (.sqlite/.sqlite3/.db) are not permitted".to_owned(),
        ));
    }

    let canonical = fs::canonicalize(path).map_err(|err| map_canonicalize_err(path, err))?;
    if has_blocked_import_db_suffix(&canonical) {
        return Err(SecurityError::ImportSourceDenied(
            "internal database files (.sqlite/.sqlite3/.db) are not permitted".to_owned(),
        ));
    }

    let metadata = fs::metadata(&canonical).map_err(|err| map_canonicalize_err(&canonical, err))?;
    if !metadata.is_file() {
        return Err(SecurityError::ImportSourceDenied(
            "import source must be a regular file".to_owned(),
        ));
    }

    if metadata.len() > MAX_IMPORT_FILE_BYTES {
        return Err(SecurityError::ImportFileTooLarge {
            path: strip_windows_verbatim_prefix(canonical)
                .to_string_lossy()
                .into_owned(),
            size_bytes: metadata.len(),
            limit_bytes: MAX_IMPORT_FILE_BYTES,
        });
    }

    Ok(strip_windows_verbatim_prefix(canonical))
}

fn has_windows_ads_colon(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(component, std::path::Component::Normal(seg) if seg.to_string_lossy().contains(':'))
    })
}

fn check_allowed_import_sqlite_file_name(path: &Path) -> Result<(), SecurityError> {
    let Some(file_name) = path.file_name() else {
        return Err(SecurityError::ImportSourceDenied(
            "SQLite import source must have a file name".to_owned(),
        ));
    };
    let lossy = file_name.to_string_lossy();
    if lossy.contains(':') {
        return Err(SecurityError::ImportSourceDenied(
            "alternate data stream path is not permitted".to_owned(),
        ));
    }
    let lower = lossy.to_ascii_lowercase();
    if BLOCKED_IMPORT_SQLITE_COMPANION_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return Err(SecurityError::ImportSourceDenied(
            "SQLite companion files (-wal/-shm/-journal/.backup) cannot be imported directly"
                .to_owned(),
        ));
    }
    if !ALLOWED_IMPORT_SQLITE_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return Err(SecurityError::ImportSourceDenied(
            "SQLite import source must have .sqlite/.sqlite3/.db/.vscdb extension".to_owned(),
        ));
    }
    Ok(())
}

fn sqlite_companion_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// SQLite インポート元ファイルパスを指定上限サイズ付きで検証する。
///
/// 空パス・NUL バイト・Windows ADS・随伴ファイル単体・許可外拡張子・
/// 本体および随伴 `-wal` / `-shm` のシンボリックリンク・非通常ファイル・
/// 本体 + 随伴 `-wal` / `-shm` 合計サイズ `> max_total_bytes` を拒否し、
/// 正規化済みパス（Windows verbatim プレフィックス除去済み）と合計バイト数を返す。
pub fn validate_import_sqlite_source_path_with_limit(
    path: &Path,
    max_total_bytes: u64,
) -> Result<(PathBuf, u64), SecurityError> {
    if path.as_os_str().is_empty() {
        return Err(SecurityError::EmptyPath);
    }

    let raw_str = path.to_string_lossy();
    if raw_str.contains('\0') {
        return Err(SecurityError::ImportSourceDenied(
            "path must not contain NUL bytes".to_owned(),
        ));
    }

    if has_windows_ads_colon(path) {
        return Err(SecurityError::ImportSourceDenied(
            "alternate data stream path is not permitted".to_owned(),
        ));
    }

    check_allowed_import_sqlite_file_name(path)?;

    let raw_meta = fs::symlink_metadata(path).map_err(|err| map_canonicalize_err(path, err))?;
    if raw_meta.file_type().is_symlink() {
        return Err(SecurityError::ImportSourceDenied(
            "symbolic link is not permitted as SQLite import source".to_owned(),
        ));
    }
    if !raw_meta.file_type().is_file() {
        return Err(SecurityError::ImportSourceDenied(
            "SQLite import source must be a regular file".to_owned(),
        ));
    }

    let canonical = fs::canonicalize(path).map_err(|err| map_canonicalize_err(path, err))?;
    if has_windows_ads_colon(&canonical) {
        return Err(SecurityError::ImportSourceDenied(
            "alternate data stream path is not permitted".to_owned(),
        ));
    }
    check_allowed_import_sqlite_file_name(&canonical)?;

    let metadata =
        fs::symlink_metadata(&canonical).map_err(|err| map_canonicalize_err(&canonical, err))?;
    if metadata.file_type().is_symlink() {
        return Err(SecurityError::ImportSourceDenied(
            "symbolic link is not permitted as SQLite import source".to_owned(),
        ));
    }
    if !metadata.file_type().is_file() {
        return Err(SecurityError::ImportSourceDenied(
            "SQLite import source must be a regular file".to_owned(),
        ));
    }

    let mut total_bytes = metadata.len();
    for suffix in ["-wal", "-shm"] {
        let companion = sqlite_companion_path(&canonical, suffix);
        match fs::symlink_metadata(&companion) {
            Ok(comp_meta) => {
                if comp_meta.file_type().is_symlink() {
                    return Err(SecurityError::ImportSourceDenied(format!(
                        "symbolic link is not permitted for SQLite companion file ({suffix})"
                    )));
                }
                if comp_meta.file_type().is_file() {
                    total_bytes = total_bytes.saturating_add(comp_meta.len());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(map_canonicalize_err(&companion, err)),
        }
    }

    if total_bytes > max_total_bytes {
        return Err(SecurityError::ImportFileTooLarge {
            path: strip_windows_verbatim_prefix(canonical)
                .to_string_lossy()
                .into_owned(),
            size_bytes: total_bytes,
            limit_bytes: max_total_bytes,
        });
    }

    Ok((strip_windows_verbatim_prefix(canonical), total_bytes))
}

/// SQLite インポート元ファイルパスを既定上限（16 GiB）で検証する。
///
/// 空パス・NUL バイト・Windows ADS・随伴ファイル単体・許可外拡張子・
/// 本体および随伴 `-wal` / `-shm` のシンボリックリンク・非通常ファイル・
/// 本体 + 随伴 `-wal` / `-shm` 合計サイズ `> 16 GiB` を拒否し、
/// 正規化済みパスから Windows verbatim プレフィックスを除去して返す。
pub fn validate_import_sqlite_source_path(path: &Path) -> Result<PathBuf, SecurityError> {
    validate_import_sqlite_source_path_with_limit(path, MAX_IMPORT_SQLITE_DIRECT_BYTES)
        .map(|(canonical, _)| canonical)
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

    #[test]
    fn ssrf検証が公開httpsのみ許可しプライベートや非httpsやuserinfoを拒否する() {
        assert!(
            validate_outbound_https_url("https://fcm.googleapis.com/fcm/send/abc", false).is_ok()
        );
        assert!(
            validate_outbound_https_url("https://discord.com/api/webhooks/1/tok", false).is_ok()
        );
        assert!(validate_outbound_https_url("https://1.1.1.1/notify", false).is_ok());
        assert!(
            validate_outbound_https_url("https://[2606:4700:4700::1111]/notify", false).is_ok()
        );

        let blocked_urls = [
            "",
            "http://example.com/hook",
            "ftp://example.com/hook",
            "https://user:pass@example.com/hook",
            "https://user@example.com/hook",
            "https://localhost/hook",
            "https://localhost./hook",
            "https://LOCALHOST/hook",
            "https://sub.localhost/hook",
            "https://service.local/hook",
            "https://metadata.internal/hook",
            "https://metadata/x",
            "https://metadata/computeMetadata/v1/",
            "https://127.0.0.1/hook",
            "https://127.0.0.1./hook",
            "https://10.0.0.1/hook",
            "https://172.16.0.1/hook",
            "https://192.168.1.1/hook",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/hook",
            "https://100.127.255.254/hook",
            "https://0.0.0.0/hook",
            "https://224.0.0.1/hook",
            "https://[::1]/hook",
            "https://[::]/hook",
            "https://[fe80::1]/hook",
            "https://[fc00::1]/hook",
            "https://[fd12:3456:789a::1]/hook",
            "https://[::ffff:127.0.0.1]/hook",
            "https://[::ffff:169.254.169.254]/hook",
            "https://[::ffff:10.0.0.5]/hook",
            "https://[64:ff9b::127.0.0.1]/hook",
            "https://[64:ff9b:1::1]/hook",
            "https://[::ffff:0:127.0.0.1]/hook",
            "https://[100::1]/hook",
        ];
        for raw in blocked_urls {
            let err = validate_outbound_https_url(raw, false)
                .expect_err(&format!("expected SSRF block for {raw}"));
            assert_eq!(err.error_code(), ErrorCode::SsrfBlocked, "url={raw}");
        }

        // テスト用 localhost 許可フラグはループバックのみ http/https を許容し他プライベート IP は拒否し続ける
        assert!(validate_outbound_https_url("http://127.0.0.1:8080/push", true).is_ok());
        assert!(validate_outbound_https_url("http://[::1]:8080/push", true).is_ok());
        assert!(validate_outbound_https_url("http://localhost:8080/push", true).is_ok());
        assert!(validate_outbound_https_url("https://10.0.0.1/hook", true).is_err());
        assert!(validate_outbound_https_url("https://169.254.169.254/hook", true).is_err());
    }

    #[test]
    fn 解決済みipのssrf検証がプライベートレンジとipv4射影アドレスを拒否する() {
        assert!(validate_resolved_ip_not_private("8.8.8.8".parse().unwrap()).is_ok());
        assert!(validate_resolved_ip_not_private("2606:4700:4700::1111".parse().unwrap()).is_ok());

        for ip_str in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.255.1",
            "192.168.0.10",
            "169.254.169.254",
            "100.64.10.2",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:100.64.0.1",
            "::ffff:192.168.1.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "::ffff:0:127.0.0.1",
            "100::1",
        ] {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(
                validate_resolved_ip_not_private(ip).is_err(),
                "expected blocked IP: {ip_str}"
            );
        }
    }

    #[test]
    fn webhook_urlマスクが秘密トークンやクエリを決定論的に隠蔽する() {
        assert_eq!(
            mask_webhook_url(
                "https://discord.com/api/webhooks/123456789/super-secret-token?wait=true"
            ),
            "https://discord.com/api/webhooks/***"
        );
        assert_eq!(
            mask_webhook_url("https://discord.com/api/v10/webhooks/123456789/super-secret-token"),
            "https://discord.com/api/v10/webhooks/***"
        );
        assert_eq!(
            mask_webhook_url("https://hooks.slack.com/services/T0000/B0000/SECRETTOKEN"),
            "https://hooks.slack.com/services/***"
        );
        assert_eq!(
            mask_webhook_url("https://ntfy.sh/my-private-topic-98765"),
            "https://ntfy.sh/***"
        );
        let ntfy_masked = mask_webhook_url("https://ntfy.sh/my-secret-topic/json?auth=secret");
        assert_eq!(ntfy_masked, "https://ntfy.sh/***");
        assert!(!ntfy_masked.contains("my-secret-topic"));
        assert!(!ntfy_masked.contains("secret"));

        let generic_masked = mask_webhook_url("https://example.com/secret_id/secret_token");
        assert_eq!(generic_masked, "https://example.com/***");
        assert!(!generic_masked.contains("secret_id"));
        assert!(!generic_masked.contains("secret_token"));

        assert_eq!(
            mask_webhook_url("https://notify.example.invalid:8443/v1/secret/path#frag"),
            "https://notify.example.invalid:8443/***"
        );
        assert_eq!(mask_webhook_url("not a url"), "[invalid-url]");
    }

    #[test]
    fn インポート元パス検証が通常jsonを許可しsqliteやディレクトリやnulを拒否する() {
        let dir = make_temp_dir("import-sec");
        let valid_jsonl = dir.join("rollout-001.jsonl");
        fs::write(&valid_jsonl, "{\"type\":\"session_meta\"}\n").expect("write jsonl");

        let ok = validate_import_source_path(&valid_jsonl).expect("valid jsonl should pass");
        assert!(ok.is_file());

        for bad_name in [
            "statev2.sqlite",
            "data.sqlite3",
            "app.db",
            "app.db-wal",
            "app.db-shm",
            "app.db-journal",
            "statev2.sqlite-journal",
            "data.sqlite3-journal",
            "state.vscdb",
            "state.vscdb-wal",
            "state.vscdb-shm",
            "state.vscdb-journal",
            "state.vscdb.backup",
            "UPPER.SQLITE",
        ] {
            let p = dir.join(bad_name);
            fs::write(&p, "dummy").expect("write db file");
            let err = validate_import_source_path(&p).expect_err("sqlite/db must be rejected");
            assert_eq!(err.error_code(), ErrorCode::ImportParseFailed);
        }

        // Windows ADS (コロンの混入) も拒否
        let ads_err = validate_import_source_path(&dir.join("statev2.sqlite::$DATA"))
            .expect_err("ADS colon path must be rejected");
        assert_eq!(ads_err.error_code(), ErrorCode::ImportParseFailed);

        // 64 MiB 超過ファイルは ImportFileTooLarge で拒否
        let oversized = dir.join("oversized.jsonl");
        {
            let file = fs::File::create(&oversized).expect("create oversized file");
            file.set_len(MAX_IMPORT_FILE_BYTES + 1)
                .expect("set_len oversized");
        }
        let size_err =
            validate_import_source_path(&oversized).expect_err("oversized file must be rejected");
        assert!(matches!(
            size_err,
            SecurityError::ImportFileTooLarge {
                size_bytes,
                limit_bytes,
                ..
            } if size_bytes == MAX_IMPORT_FILE_BYTES + 1 && limit_bytes == MAX_IMPORT_FILE_BYTES
        ));
        assert_eq!(size_err.error_code(), ErrorCode::ImportParseFailed);

        // シンボリックリンク経由で .sqlite を指す .jsonl も拒否（作成権限のある環境で検証）
        let target_sqlite = dir.join("hidden.sqlite");
        fs::write(&target_sqlite, "dummy").expect("write hidden sqlite");
        let symlink_jsonl = dir.join("disguised.jsonl");
        #[cfg(unix)]
        let symlink_res = std::os::unix::fs::symlink(&target_sqlite, &symlink_jsonl);
        #[cfg(windows)]
        let symlink_res = std::os::windows::fs::symlink_file(&target_sqlite, &symlink_jsonl);
        if symlink_res.is_ok() {
            let sym_err = validate_import_source_path(&symlink_jsonl)
                .expect_err("symlink pointing to .sqlite must be rejected");
            assert_eq!(sym_err.error_code(), ErrorCode::ImportParseFailed);
        }

        let dir_err = validate_import_source_path(&dir).expect_err("directory must be rejected");
        assert_eq!(dir_err.error_code(), ErrorCode::ImportParseFailed);

        let nul_err = validate_import_source_path(Path::new("bad\0path.jsonl"))
            .expect_err("NUL must be rejected");
        assert_eq!(nul_err.error_code(), ErrorCode::ImportParseFailed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqliteスナップショットパス検証が許可拡張子を受理し随伴やadsやサイズ超過を拒否する() {
        let dir = make_temp_dir("import-sqlite-sec");

        for valid_name in [
            "statev2.sqlite",
            "data.sqlite3",
            "opencode.db",
            "state.vscdb",
            "UPPER.VSCDB",
        ] {
            let p = dir.join(valid_name);
            fs::write(&p, "SQLite format 3\0").expect("write sqlite candidate");
            let ok = validate_import_sqlite_source_path(&p).expect("allowed sqlite ext");
            assert!(ok.is_file());
            #[cfg(windows)]
            assert!(!ok.to_string_lossy().starts_with(r"\\?\"));
        }

        // 空パス・NUL・ADS・ディレクトリ
        assert_eq!(
            validate_import_sqlite_source_path(Path::new("")),
            Err(SecurityError::EmptyPath)
        );
        let nul_err = validate_import_sqlite_source_path(Path::new("bad\0.sqlite"))
            .expect_err("NUL must be rejected");
        assert_eq!(nul_err.error_code(), ErrorCode::ImportParseFailed);

        let ads_err = validate_import_sqlite_source_path(&dir.join("statev2.sqlite::$DATA"))
            .expect_err("ADS must be rejected");
        assert_eq!(ads_err.error_code(), ErrorCode::ImportParseFailed);

        let dir_err =
            validate_import_sqlite_source_path(&dir).expect_err("directory must be rejected");
        assert_eq!(dir_err.error_code(), ErrorCode::ImportParseFailed);

        // 随伴ファイル単体・許可外拡張子は拒否
        for bad_name in [
            "statev2.sqlite-wal",
            "statev2.sqlite-shm",
            "statev2.sqlite-journal",
            "state.vscdb-wal",
            "state.vscdb-shm",
            "state.vscdb.backup",
            "session.jsonl",
            "notes.txt",
        ] {
            let p = dir.join(bad_name);
            fs::write(&p, "dummy").expect("write bad file");
            let err = validate_import_sqlite_source_path(&p).expect_err("must be rejected");
            assert_eq!(err.error_code(), ErrorCode::ImportParseFailed);
        }

        // 本体 + WAL 合計が 512 MiB 超（<= 16 GiB）のケース:
        // 既定の直接読取経路（16 GiB 上限）は受理し、スナップショット上限（512 MiB）指定では拒否される
        let big_db = dir.join("big.sqlite");
        let big_wal = dir.join("big.sqlite-wal");
        {
            let f1 = fs::File::create(&big_db).expect("create big db");
            f1.set_len(MAX_IMPORT_SQLITE_SNAPSHOT_BYTES)
                .expect("set_len big db");
            let f2 = fs::File::create(&big_wal).expect("create big wal");
            f2.set_len(1).expect("set_len big wal");
        }
        let direct_ok = validate_import_sqlite_source_path(&big_db)
            .expect("db + wal within 16 GiB must be accepted for direct WAL read");
        assert!(direct_ok.is_file());

        let (checked_path, total_bytes) =
            validate_import_sqlite_source_path_with_limit(&big_db, MAX_IMPORT_SQLITE_DIRECT_BYTES)
                .expect("db + wal within 16 GiB must succeed with total bytes");
        assert!(checked_path.is_file());
        assert_eq!(total_bytes, MAX_IMPORT_SQLITE_SNAPSHOT_BYTES + 1);

        let size_err = validate_import_sqlite_source_path_with_limit(
            &big_db,
            MAX_IMPORT_SQLITE_SNAPSHOT_BYTES,
        )
        .expect_err("db + wal exceeding 512 MiB must be rejected for snapshot limit");
        assert!(matches!(
            size_err,
            SecurityError::ImportFileTooLarge {
                size_bytes,
                limit_bytes,
                ..
            } if size_bytes == MAX_IMPORT_SQLITE_SNAPSHOT_BYTES + 1
                && limit_bytes == MAX_IMPORT_SQLITE_SNAPSHOT_BYTES
        ));
        assert_eq!(size_err.error_code(), ErrorCode::ImportParseFailed);
        assert_eq!(MAX_IMPORT_SQLITE_DIRECT_BYTES, 16 * 1024 * 1024 * 1024);
        assert_eq!(DIRECT_SQLITE_PREFER_THRESHOLD_BYTES, 64 * 1024 * 1024);

        let _ = fs::remove_dir_all(&dir);
    }

    fn try_create_file_symlink(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).expect("create file symlink on unix");
            true
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    #[test]
    fn sqliteスナップショットパス検証が本体および随伴wal_shmのシンボリックリンクを拒否する() {
        let dir = make_temp_dir("import-sqlite-symlink");

        let real_db = dir.join("real.sqlite");
        let real_extra = dir.join("secret.bin");
        fs::write(&real_db, "SQLite format 3\0").expect("write real db");
        fs::write(&real_extra, "secret-data").expect("write secret target");

        // 1. 本体 DB がシンボリックリンクの場合は拒否
        let linked_db = dir.join("linked.sqlite");
        if try_create_file_symlink(&real_db, &linked_db) {
            let err = validate_import_sqlite_source_path(&linked_db)
                .expect_err("main sqlite symlink must be rejected");
            assert!(matches!(err, SecurityError::ImportSourceDenied(_)));
            assert_eq!(err.error_code(), ErrorCode::ImportParseFailed);
        }

        // 2. 随伴 -wal がシンボリックリンクの場合は拒否
        let db_with_wal_link = dir.join("with_wal_link.sqlite");
        fs::write(&db_with_wal_link, "SQLite format 3\0").expect("write db_with_wal_link");
        let linked_wal = sqlite_companion_path(&db_with_wal_link, "-wal");
        if try_create_file_symlink(&real_extra, &linked_wal) {
            let err = validate_import_sqlite_source_path(&db_with_wal_link)
                .expect_err("-wal symlink must be rejected");
            assert!(matches!(err, SecurityError::ImportSourceDenied(_)));
            assert_eq!(err.error_code(), ErrorCode::ImportParseFailed);
        }

        // 3. 随伴 -shm がシンボリックリンクの場合は拒否
        let db_with_shm_link = dir.join("with_shm_link.sqlite");
        fs::write(&db_with_shm_link, "SQLite format 3\0").expect("write db_with_shm_link");
        let linked_shm = sqlite_companion_path(&db_with_shm_link, "-shm");
        if try_create_file_symlink(&real_extra, &linked_shm) {
            let err = validate_import_sqlite_source_path(&db_with_shm_link)
                .expect_err("-shm symlink must be rejected");
            assert!(matches!(err, SecurityError::ImportSourceDenied(_)));
            assert_eq!(err.error_code(), ErrorCode::ImportParseFailed);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_is_within_rejects_sibling_prefix_and_normalizes_windows_case_and_verbatim() {
        #[cfg(windows)]
        {
            assert!(path_is_within(
                Path::new(r"c:\Repos\App\src\main.rs"),
                Path::new(r"C:\repos\app")
            ));
            assert!(path_is_within(
                Path::new(r"\\?\C:\Repos\App\src\main.rs"),
                Path::new(r"C:\repos\app")
            ));
            assert!(path_is_within(
                Path::new(r"C:\Repos\App\src\main.rs"),
                Path::new(r"\\?\c:\repos\app")
            ));
            assert!(paths_equal(
                Path::new(r"\\?\C:\Repos\App"),
                Path::new(r"c:\repos\app\")
            ));
            assert!(!path_is_within(
                Path::new(r"C:\Repos\App-secret\leak.txt"),
                Path::new(r"C:\Repos\App")
            ));
            assert!(!path_is_within(Path::new(r"C:\Repos\App"), Path::new("")));
        }

        #[cfg(not(windows))]
        {
            assert!(path_is_within(
                Path::new("/repos/app/src/main.rs"),
                Path::new("/repos/app")
            ));
            assert!(paths_equal(
                Path::new("/repos/app"),
                Path::new("/repos/app/")
            ));
            assert!(!path_is_within(
                Path::new("/repos/app-secret/leak.txt"),
                Path::new("/repos/app")
            ));
            assert!(!path_is_within(Path::new("/repos/app"), Path::new("")));
        }
    }
}

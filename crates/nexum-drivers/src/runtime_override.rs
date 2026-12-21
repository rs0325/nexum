//! 外部エージェントドライバーの実行時設定上書き（有効/無効・表示名・バイナリパス・ホームディレクトリ）。

use std::path::{Path, PathBuf};

use nexum_contracts::DriverAvailability;
use nexum_core::driver::DriverError;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// 定額プラン CLI 子プロセスへ設定を許可するホームディレクトリ環境変数の厳格なホワイトリスト。
///
/// 認証二層分離（`AGENTS.md` §5）を保護するため、`OPENAI_API_KEY`・`PATH`・`LD_PRELOAD`・
/// `NODE_OPTIONS` 等の任意環境変数は一切許可しない。
pub const ALLOWED_HOME_DIR_ENV_VARS: &[&str] = &[
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "GEMINI_CLI_HOME",
    "OPENCODE_CONFIG_DIR",
    "AGY_HOME",
];

/// 外部エージェントドライバーへ動的に適用する実行時設定上書き。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverRuntimeOverride {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_dir_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_dir: Option<String>,
}

impl Default for DriverRuntimeOverride {
    fn default() -> Self {
        Self {
            enabled: true,
            display_name: None,
            binary_path: None,
            home_dir_env: None,
            home_dir: None,
        }
    }
}

/// 制御文字・NUL・空文字を拒否する実行時設定値バリデーション。
pub fn validate_override_value(field: &str, value: &str) -> Result<(), DriverError> {
    if value.trim().is_empty() {
        return Err(DriverError::InvalidState(format!(
            "{field} must not be empty"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(DriverError::InvalidState(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(())
}

/// 先頭の `~` を現在のホームディレクトリへ展開する。
pub fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = current_home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = current_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// 現在の OS ユーザーホームディレクトリを環境変数から解決する。
pub fn current_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// ホームディレクトリ上書きパスを検証し、`~` 展開後の絶対パスを返す（相対パスを拒否）。
pub fn validate_home_dir_override(raw: &str) -> Result<PathBuf, DriverError> {
    validate_override_value("home_dir", raw)?;
    let expanded = expand_tilde_path(raw);
    if !expanded.is_absolute() {
        return Err(DriverError::InvalidState(
            "home_dir must be an absolute path (or start with '~')".to_owned(),
        ));
    }
    Ok(expanded)
}

/// バイナリパス上書きを検証する。
///
/// - `~` 展開後の絶対パス、またはパス区切り（`/`・`\`）を含まない単一コマンド名のみ許可する。
/// - `./codex` / `../bin/codex` 等の相対パス指定は拒否する。
pub fn validate_binary_path_override(raw: &str) -> Result<String, DriverError> {
    validate_override_value("binary_path", raw)?;
    let trimmed = raw.trim();
    if trimmed == "." || trimmed == ".." {
        return Err(DriverError::InvalidState(
            "binary_path must be an absolute path or a single command name".to_owned(),
        ));
    }
    let has_separator = trimmed.contains('/') || trimmed.contains('\\');
    if has_separator || trimmed.starts_with('~') {
        let expanded = expand_tilde_path(trimmed);
        if !expanded.is_absolute() {
            return Err(DriverError::InvalidState(
                "binary_path with path separators must be an absolute path".to_owned(),
            ));
        }
        return Ok(expanded.to_string_lossy().into_owned());
    }
    Ok(trimmed.to_owned())
}

/// `sanitize_plan_cli_env` の後に、上書きホームディレクトリ環境変数を安全に適用する。
///
/// `ALLOWED_HOME_DIR_ENV_VARS` に含まれない環境変数名は認証境界保護のため厳格に拒否する。
pub fn apply_home_dir_env(
    cmd: &mut Command,
    home_dir_env: Option<&str>,
    home_dir: Option<&str>,
) -> Result<(), DriverError> {
    let (Some(env_name), Some(raw_dir)) = (home_dir_env, home_dir) else {
        return Ok(());
    };
    validate_override_value("home_dir_env", env_name)?;
    if !ALLOWED_HOME_DIR_ENV_VARS.contains(&env_name) {
        return Err(DriverError::InvalidState(format!(
            "disallowed home_dir_env '{env_name}': must be in ALLOWED_HOME_DIR_ENV_VARS"
        )));
    }
    let expanded = validate_home_dir_override(raw_dir)?;
    cmd.env(env_name, expanded);
    Ok(())
}

/// コマンド名または絶対パスから実行可能ファイルを解決する共通関数。
///
/// - 相対パス指定（`./foo`, `dir/foo`）は拒否する。
/// - `PATH` 探索時は相対 `PATH` エントリを除外する。
/// - Unix では実行ビット（`0o111`）を検査し、Windows では `PATHEXT` 補完を行う。
pub fn find_executable(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let candidate = Path::new(trimmed);
    let has_separator = trimmed.contains('/') || trimmed.contains('\\') || candidate.is_absolute();
    if has_separator {
        if !candidate.is_absolute() {
            return None;
        }
        return check_candidate_path(candidate);
    }

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        if let Some(found) = check_candidate_path(&dir.join(trimmed)) {
            return Some(found);
        }
    }
    None
}

/// 共通のコマンド利用可否判定結果を構築する。
pub fn resolve_command_availability(command: &str) -> DriverAvailability {
    if command.trim().is_empty() {
        return DriverAvailability {
            available: false,
            resolved_command: None,
            reason: Some("command is empty".to_owned()),
        };
    }

    if let Some(resolved) = find_executable(command) {
        DriverAvailability {
            available: true,
            resolved_command: Some(resolved.to_string_lossy().into_owned()),
            reason: None,
        }
    } else {
        DriverAvailability {
            available: false,
            resolved_command: None,
            reason: Some(format!("executable '{command}' was not found on PATH")),
        }
    }
}

#[cfg(windows)]
fn windows_pathext_entries() -> Vec<String> {
    let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_owned()
            } else {
                format!(".{ext}")
            }
        })
        .collect();
    if exts.is_empty() {
        exts = [".COM", ".EXE", ".BAT", ".CMD"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    }
    exts
}

fn check_candidate_path(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let pathext = windows_pathext_entries();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let dot_ext = format!(".{ext}");
            if pathext.iter().any(|p| p.eq_ignore_ascii_case(&dot_ext)) {
                return path.is_file().then(|| path.to_path_buf());
            }
        }

        for ext in &pathext {
            let mut with_ext = path.as_os_str().to_os_string();
            with_ext.push(ext);
            let with_ext_path = PathBuf::from(with_ext);
            if with_ext_path.is_file() {
                return Some(with_ext_path);
            }
        }

        None
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path).ok()?;
        if metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0) {
            return Some(path.to_path_buf());
        }
        None
    }

    #[cfg(not(any(windows, unix)))]
    {
        path.is_file().then(|| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use nexum_contracts::{ExecutionTarget, PermissionMode};
    use nexum_core::driver::{AgentDriver, SessionStartSpec};
    use nexum_core::security::sanitize_plan_cli_env;
    use tokio::sync::mpsc;

    use super::*;
    use crate::acp::AcpDriver;
    use crate::claude::ClaudeCliDriver;

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nexum-runtime-override-{label}-{}-{}",
                std::process::id(),
                nexum_core::id::new_id("tmp")
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn acp_and_claude_drivers_respect_disabled_and_binary_path_overrides() {
        let tmp = TestTempDir::new("disabled-bin");
        let fake_bin = std::env::current_exe().expect("current_exe");

        let acp = AcpDriver::new("acp:codex", "Codex", "nonexistent-codex-bin-xyz", vec![]);
        let claude =
            ClaudeCliDriver::new("claude-cli", "Claude", "nonexistent-claude-bin-xyz", vec![]);

        // 1. binary_path 上書きで check_availability が上書きバイナリを解決すること
        let bin_override = DriverRuntimeOverride {
            enabled: true,
            display_name: Some("Custom".to_owned()),
            binary_path: Some(fake_bin.to_string_lossy().into_owned()),
            home_dir_env: Some("CODEX_HOME".to_owned()),
            home_dir: Some(tmp.path().to_string_lossy().into_owned()),
        };
        acp.apply_runtime_override(bin_override.clone());
        claude.apply_runtime_override(bin_override);

        let acp_avail = acp.check_availability().await;
        assert!(acp_avail.available, "acp binary_path override must resolve");
        assert_eq!(
            acp_avail.resolved_command.as_deref(),
            Some(fake_bin.to_string_lossy().as_ref())
        );

        let claude_avail = claude.check_availability().await;
        assert!(
            claude_avail.available,
            "claude binary_path override must resolve"
        );

        // 2. enabled=false で check_availability と start_session の双方が拒否されること
        let disabled = DriverRuntimeOverride {
            enabled: false,
            ..DriverRuntimeOverride::default()
        };
        acp.apply_runtime_override(disabled.clone());
        claude.apply_runtime_override(disabled);

        assert!(!acp.check_availability().await.available);
        assert!(!claude.check_availability().await.available);

        let spec = SessionStartSpec {
            reasoning_effort: None,
            session_id: "sess-1".to_owned(),
            driver_id: "acp:codex".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: tmp.path().to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            permission_mode: PermissionMode::ApprovalRequired,
        };
        let (tx, _rx) = mpsc::channel(4);
        assert!(matches!(
            acp.start_session(spec.clone(), tx.clone()).await,
            Err(DriverError::Unavailable(_))
        ));
        assert!(matches!(
            claude.start_session(spec, tx).await,
            Err(DriverError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn home_dir_env_applies_after_sanitize_without_leaking_api_keys() {
        let tmp = TestTempDir::new("home-env");
        let custom_home = tmp.path().join("isolated-codex-home");
        std::fs::create_dir_all(&custom_home).expect("mkdir");

        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo CODEX=%CODEX_HOME% KEY=%OPENAI_API_KEY%"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                "printf 'CODEX=%s KEY=%s' \"$CODEX_HOME\" \"$OPENAI_API_KEY\"",
            ]);
            c
        };

        cmd.env("OPENAI_API_KEY", "sk-must-be-stripped")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        sanitize_plan_cli_env(&mut cmd);
        apply_home_dir_env(
            &mut cmd,
            Some("CODEX_HOME"),
            Some(custom_home.to_string_lossy().as_ref()),
        )
        .expect("apply home_dir_env");

        let output = cmd.output().await.expect("spawn env check");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(custom_home.to_string_lossy().as_ref()),
            "CODEX_HOME must be propagated: {stdout}"
        );
        assert!(
            !stdout.contains("sk-must-be-stripped"),
            "OPENAI_API_KEY must stay stripped by sanitize_plan_cli_env: {stdout}"
        );
    }

    #[test]
    fn apply_home_dir_env_enforces_strict_allowlist_and_absolute_paths() {
        let tmp = TestTempDir::new("allowlist");
        let abs_dir = tmp.path().to_string_lossy().into_owned();

        // 許可リスト外の環境変数はすべて拒否されること
        for forbidden in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "PATH",
            "LD_PRELOAD",
            "NODE_OPTIONS",
            "A=B",
        ] {
            let mut cmd = Command::new("echo");
            let err = apply_home_dir_env(&mut cmd, Some(forbidden), Some(&abs_dir))
                .expect_err("forbidden env var must be rejected");
            assert!(
                matches!(err, DriverError::InvalidState(_)),
                "unexpected error for {forbidden}: {err:?}"
            );
        }

        // 許可リスト 5 変数は絶対パスで受理されること
        for allowed in ALLOWED_HOME_DIR_ENV_VARS {
            let mut cmd = Command::new("echo");
            apply_home_dir_env(&mut cmd, Some(allowed), Some(&abs_dir))
                .expect("allowed env var must succeed");
        }

        // 相対パス home_dir と相対パス binary_path は拒否されること
        let mut cmd = Command::new("echo");
        assert!(apply_home_dir_env(&mut cmd, Some("CODEX_HOME"), Some("relative/home")).is_err());
        assert!(validate_home_dir_override("relative/home").is_err());
        assert!(validate_binary_path_override("./codex").is_err());
        assert!(validate_binary_path_override("../bin/codex").is_err());
        assert!(validate_binary_path_override(".").is_err());
        assert!(validate_binary_path_override("..").is_err());
        assert!(validate_binary_path_override("codex-acp").is_ok());
    }
}

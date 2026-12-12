//! 監査ログ向けの秘密情報マスク処理（`SecretMasker`）。

use std::sync::OnceLock;

use regex::Regex;

const REDACTED: &str = "[REDACTED]";
const REDACTED_PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";

struct MaskPatterns {
    pem_block: Regex,
    pem_unclosed: Regex,
    url_credentials: Regex,
    env_assignment: Regex,
    auth_header: Regex,
    cli_long_flag: Regex,
    cli_short_p_eq: Regex,
    known_api_keys: Regex,
}

fn patterns() -> &'static MaskPatterns {
    static PATTERNS: OnceLock<MaskPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| MaskPatterns {
        pem_block: Regex::new(
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("valid pem_block regex"),
        pem_unclosed: Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*")
            .expect("valid pem_unclosed regex"),
        url_credentials: Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)([^/\s@]+)@")
            .expect("valid url_credentials regex"),
        env_assignment: Regex::new(
            r#"(?i)\b((?:(?:[A-Z0-9_]+_)?(?:KEY|TOKEN|SECRET)(?:_[A-Z0-9_]*)?|[A-Z0-9_]*(?:PASSWORD|PASSWD|PWD|APIKEY)[A-Z0-9_]*))=((?:"[^"]*"|'[^']*'|[^\s;]+))"#,
        )
        .expect("valid env_assignment regex"),
        auth_header: Regex::new(r#"(?i)\b(Bearer|Basic)\s+[^\s'"]+"#)
            .expect("valid auth_header regex"),
        cli_long_flag: Regex::new(
            r#"(?i)(--[a-z0-9_-]*(?:password|passwd|pass|token|api[-_]?key|secret|private[-_]?key))(=|\s+)(?:"[^"]*"|'[^']*'|\S+)"#,
        )
        .expect("valid cli_long_flag regex"),
        cli_short_p_eq: Regex::new(r#"(?i)(^|\s)(-p=)(?:"[^"]*"|'[^']*'|\S+)"#)
            .expect("valid cli_short_p_eq regex"),
        known_api_keys: Regex::new(
            r"\b(?:sk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{8,}|ghp_[A-Za-z0-9]{10,}|gho_[A-Za-z0-9]{10,}|ghu_[A-Za-z0-9]{10,}|ghs_[A-Za-z0-9]{10,}|github_pat_[A-Za-z0-9_]{10,}|AIza[0-9A-Za-z_-]{16,}|AKIA[0-9A-Z]{16}|ASIA[0-9A-Z]{16}|xox[baprs]-[0-9A-Za-z-]{10,})",
        )
        .expect("valid known_api_keys regex"),
    })
}

/// 監査ログのコマンド・パス要約から秘密情報を決定論的にマスクするマスカ。
#[derive(Debug, Clone, Copy, Default)]
pub struct SecretMasker;

impl SecretMasker {
    /// 新しい `SecretMasker` を生成する。
    pub const fn new() -> Self {
        Self
    }

    /// 入力文字列中の秘密情報（URL 資格情報、環境変数、CLI フラグ、`Bearer`、PEM 鍵、既知 API キー）をマスクする。
    pub fn mask(&self, input: &str) -> String {
        mask_audit_summary(input)
    }
}

/// 監査ログ要約文字列から秘密情報を決定論的に `[REDACTED]` / `[REDACTED_PRIVATE_KEY]` へ置換する。
pub fn mask_audit_summary(input: &str) -> String {
    let p = patterns();

    let step1 = p.pem_block.replace_all(input, REDACTED_PRIVATE_KEY);
    let step2 = p.pem_unclosed.replace_all(&step1, REDACTED_PRIVATE_KEY);
    let step3 = p
        .url_credentials
        .replace_all(&step2, format!("${{1}}{REDACTED}@"));
    let step4 = p
        .env_assignment
        .replace_all(&step3, format!("${{1}}={REDACTED}"));
    let step5 = p
        .auth_header
        .replace_all(&step4, format!("${{1}} {REDACTED}"));
    let step6 = p
        .cli_long_flag
        .replace_all(&step5, format!("${{1}}${{2}}{REDACTED}"));
    let step7 = p
        .cli_short_p_eq
        .replace_all(&step6, format!("${{1}}${{2}}{REDACTED}"));
    let step8 = p.known_api_keys.replace_all(&step7, REDACTED);

    step8.into_owned()
}

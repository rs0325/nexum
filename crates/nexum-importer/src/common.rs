//! 共通の安全読み取り・SHA-256・JSONL 耐障害パーサ・正規化変換ヘルパー。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use nexum_contracts::{ImportSourceKind, NormalizedAgentEvent, TurnStopReason};
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    normalize_reasoning_effort_hint, sanitize_model_hint,
};
use nexum_core::security::{
    MAX_IMPORT_FILE_BYTES, MAX_IMPORT_SQLITE_DIRECT_BYTES, SecurityError,
    validate_import_source_path,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

/// 探索時の既定最大ディレクトリ深度。
pub const DEFAULT_MAX_DISCOVER_DEPTH: usize = 8;

/// 探索時の総走査エントリ上限（DoS 防止）。
pub const MAX_DISCOVER_SCAN_ENTRIES: usize = 10_000;

/// 探索時に返却するファイル件数上限（DoS 防止）。
pub const MAX_DISCOVER_FILES: usize = 300;

/// 探索結果の既定件数上限。
pub const DEFAULT_DISCOVER_LIMIT: usize = 240;

/// 1 ツールアダプターあたりの探索取得上限（飢餓防止）。
pub const PER_SOURCE_DISCOVER_CAP: usize = 100;

/// 複数ツール横断探索時に各非空ツールへ優先確保する最低保証枠。
pub const GUARANTEED_PER_SOURCE_QUOTA: usize = 15;

/// プレビュー抜粋の最大文字数。
pub const MAX_PREVIEW_EXCERPT_CHARS: usize = 240;

/// タイトルの最大文字数。
pub const MAX_TITLE_CHARS: usize = 120;

/// ツール入出力プレビューの最大文字数。
pub const MAX_TOOL_PREVIEW_CHARS: usize = 2000;

/// 上流セッション ID の最大バイト長。
pub const MAX_UPSTREAM_SESSION_ID_BYTES: usize = 256;

/// 高速メタデータ探索時に読み取る先頭・末尾チャンクの上限バイト数（64 KiB）。
pub const FAST_SCAN_BYTES: usize = 64 * 1024;

/// 探索時も絶対に開かない内部データベースファイル拡張子一覧。
const BLOCKED_DB_SUFFIXES: &[&str] = &[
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

/// バイト列の SHA-256 ダイジェストを小文字 16 進文字列で返す。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 内部データベースファイル（`.sqlite` / `.sqlite3` / `.db` 等）かどうかを判定する。
pub fn is_blocked_db_path(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let lossy = name.to_string_lossy();
    if lossy.contains(':') {
        return true;
    }
    let lower = lossy.to_ascii_lowercase();
    BLOCKED_DB_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// 先頭の UTF-8 BOM (`\u{feff}`) を除去する。
pub fn strip_utf8_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

/// 上流セッション ID を安全な形式へサニタイズする。
///
/// `trim()` 後に「非空・256 バイト以内・`-` で始まらない・空白/制御文字/`/`/`\` を含まない」
/// 値のみ許可し、不適合値は `None` を返す。
pub fn sanitize_upstream_session_id(raw: Option<String>) -> Option<String> {
    let candidate = raw?.trim().to_owned();
    if candidate.is_empty() || candidate.len() > MAX_UPSTREAM_SESSION_ID_BYTES {
        return None;
    }
    if candidate.starts_with('-') {
        return None;
    }
    if candidate
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\'))
    {
        return None;
    }
    Some(candidate)
}

/// 指定ディレクトリ配下の通常ファイルを読み取り専用で列挙する（最大深度・走査件数・サイズ制限・シンボリックリンク非追跡）。
///
/// ルート自体がシンボリックリンクの場合、他アプリの内部データベースファイル、および上限サイズ超ファイルはスキップする。
pub fn walk_regular_files(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return Vec::new();
    };
    if root_meta.file_type().is_symlink() {
        return Vec::new();
    }
    if root_meta.is_file() {
        return if is_blocked_db_path(root) || root_meta.len() > MAX_IMPORT_FILE_BYTES {
            Vec::new()
        } else {
            vec![root.to_path_buf()]
        };
    }
    if !root_meta.is_dir() {
        return Vec::new();
    }

    let mut files = Vec::new();
    let mut scanned: usize = 0;
    for entry in WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
    {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_DISCOVER_SCAN_ENTRIES {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if is_blocked_db_path(path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_IMPORT_FILE_BYTES {
            continue;
        }
        files.push(entry.into_path());
        if files.len() >= MAX_DISCOVER_FILES {
            break;
        }
    }
    files
}

/// 既定のホームディレクトリを環境変数から取得する。
pub fn default_home_dir() -> Option<PathBuf> {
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
            .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
    }
}

/// `SecurityError` を `ImportError` へ変換する（パスは必ず表示用ヒントへ正規化して個人絶対パスを露出しない）。
pub fn map_security_error(err: SecurityError) -> ImportError {
    match err {
        SecurityError::ImportFileTooLarge {
            path,
            size_bytes,
            limit_bytes,
        } => ImportError::FileTooLarge {
            path: normalize_display_hint(Path::new(&path)),
            size_bytes,
            limit_bytes,
        },
        SecurityError::EmptyPath => ImportError::InvalidSourcePath("path must not be empty".into()),
        SecurityError::PathNotFound(path) => ImportError::InvalidSourcePath(format!(
            "path does not exist: {}",
            normalize_display_hint(Path::new(&path))
        )),
        SecurityError::NotADirectory(path) => ImportError::InvalidSourcePath(format!(
            "path is not a directory: {}",
            normalize_display_hint(Path::new(&path))
        )),
        SecurityError::PathOutsideBoundary(path) => ImportError::InvalidSourcePath(format!(
            "path is outside allowed workspace boundary: {}",
            normalize_display_hint(Path::new(&path))
        )),
        SecurityError::ImportSourceDenied(reason) => {
            ImportError::InvalidSourcePath(format!("import source denied: {reason}"))
        }
        SecurityError::Io(msg) => ImportError::Io(msg),
        other => ImportError::InvalidSourcePath(other.to_string()),
    }
}

/// 検証済み・完全読み取り専用でファイル全量を読み込み、`(正規化パス, UTF-8本文, sha256_hex)` を返す。
///
/// 1. `nexum_core::security::validate_import_source_path` を最初に呼び出し、
///    64 MiB 上限・通常ファイル確認・`.sqlite`/`.db`/`-journal` 拒否・NUL/ADS 拒否を強制する。
/// 2. `File::open` 直後に `file.metadata()?.is_file()` を再検証して TOCTOU を防止する。
/// 3. `Read::take(MAX_IMPORT_FILE_BYTES + 1)` により、読込中のサイズ増加でも 64 MiB 超で確実に拒否する。
pub fn read_verified_file(path: &Path) -> Result<(PathBuf, String, String), ImportError> {
    let canonical = validate_import_source_path(path).map_err(map_security_error)?;
    let hint = normalize_display_hint(&canonical);
    let file = File::open(&canonical)
        .map_err(|err| ImportError::Io(format!("failed to open {hint}: {err}")))?;

    let meta = file
        .metadata()
        .map_err(|err| ImportError::Io(format!("failed to stat {hint}: {err}")))?;
    if !meta.is_file() {
        return Err(ImportError::InvalidSourcePath(format!(
            "import source must be a regular file: {hint}"
        )));
    }
    if meta.len() > MAX_IMPORT_FILE_BYTES {
        return Err(ImportError::FileTooLarge {
            path: hint,
            size_bytes: meta.len(),
            limit_bytes: MAX_IMPORT_FILE_BYTES,
        });
    }

    let mut bytes = Vec::new();
    file.take(MAX_IMPORT_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| ImportError::Io(format!("failed to read {hint}: {err}")))?;

    if (bytes.len() as u64) > MAX_IMPORT_FILE_BYTES {
        return Err(ImportError::FileTooLarge {
            path: hint,
            size_bytes: bytes.len() as u64,
            limit_bytes: MAX_IMPORT_FILE_BYTES,
        });
    }

    let digest = sha256_hex(&bytes);
    let text = String::from_utf8(bytes)
        .map_err(|err| ImportError::ParseFailed(format!("invalid UTF-8 content: {err}")))?;

    Ok((canonical, text, digest))
}

fn strip_verbatim_and_normalize_slashes(raw: &str) -> String {
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else if let Some(rest) = raw.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix("//?/") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    stripped.replace('\\', "/")
}

fn strip_home_prefix_normalized(normalized: &str, home_normalized: &str) -> Option<String> {
    let home = home_normalized.trim_end_matches('/');
    if home.is_empty() {
        return None;
    }

    #[cfg(windows)]
    let matches_exact = normalized.eq_ignore_ascii_case(home);
    #[cfg(not(windows))]
    let matches_exact = normalized == home;
    if matches_exact {
        return Some("~".to_owned());
    }

    if normalized.len() > home.len() && normalized.as_bytes().get(home.len()) == Some(&b'/') {
        let prefix = &normalized[..home.len()];
        #[cfg(windows)]
        let matches_prefix = prefix.eq_ignore_ascii_case(home);
        #[cfg(not(windows))]
        let matches_prefix = prefix == home;
        if matches_prefix {
            return Some(format!("~{}", &normalized[home.len()..]));
        }
    }
    None
}

fn redact_user_home_pattern(normalized: &str) -> Option<String> {
    for prefix in ["/home/", "/Users/"] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            if let Some(slash_idx) = rest.find('/') {
                return Some(format!("~{}", &rest[slash_idx..]));
            }
            if !rest.is_empty() {
                return Some("~".to_owned());
            }
        }
    }

    // Windows 形式: <drive>:/Users/<user>/... または <drive>:/Users/<user>
    let bytes = normalized.as_bytes();
    if bytes.len() >= 9 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let after_drive = &normalized[2..];
        if after_drive
            .as_bytes()
            .get(..7)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"/Users/"))
        {
            let rest = &after_drive[7..];
            if let Some(slash_idx) = rest.find('/') {
                return Some(format!("~{}", &rest[slash_idx..]));
            }
            if !rest.is_empty() {
                return Some("~".to_owned());
            }
        }
    }

    None
}

/// 表示用ヒントからローカルユーザー名を含む生フルパスを排除し、相対ホーム表記またはファイル名へ正規化する。
pub fn normalize_display_hint(path: &Path) -> String {
    let raw = strip_verbatim_and_normalize_slashes(&path.to_string_lossy());

    if let Some(home) = default_home_dir() {
        let home_norm = strip_verbatim_and_normalize_slashes(&home.to_string_lossy());
        if let Some(redacted) = strip_home_prefix_normalized(&raw, &home_norm) {
            return redacted;
        }
    }

    if let Some(redacted) = redact_user_home_pattern(&raw) {
        return redacted;
    }

    for marker in [
        "/.t3/",
        "/.gemini/",
        "/.claude/",
        "/.codex/",
        "/.local/share/opencode/",
        "/Cursor/User/",
        "/Code/User/",
        "/Code - Insiders/User/",
        "/.cline/",
        "/.continue/",
    ] {
        if let Some(idx) = raw.find(marker) {
            return format!("~{}", &raw[idx..]);
        }
    }

    if let Some(last) = raw.rsplit('/').find(|seg| !seg.is_empty()) {
        let is_drive = last.len() == 2
            && last.as_bytes()[0].is_ascii_alphabetic()
            && last.as_bytes()[1] == b':';
        if !is_drive && last != "." && last != ".." {
            return last.to_owned();
        }
    }
    "<redacted-path>".to_owned()
}

/// 決定論的な `source_session_key`（`"<source_kind>:<upstream_id または sha256>"`）を生成する。
pub fn make_source_session_key(
    source_kind: ImportSourceKind,
    upstream_id: Option<&str>,
    file_sha256: &str,
) -> String {
    let suffix = upstream_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(file_sha256);
    format!("{}:{suffix}", source_kind.as_str())
}

/// ファイルサイズと更新時刻（UNIX ミリ秒）を安全に取得する。
pub fn file_metadata_summary(path: &Path) -> (u64, Option<u64>) {
    match fs::metadata(path) {
        Ok(meta) => {
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            (meta.len(), modified_ms)
        }
        Err(_) => (0, None),
    }
}

/// 文字列を先頭から最大 `max_chars` 文字に切り詰める。
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

/// 会話タイトルを決定論的に導出する。
pub fn derive_title(
    explicit_title: Option<&str>,
    turns: &[ImportedTurn],
    fallback: &str,
) -> String {
    if let Some(raw) = explicit_title.map(str::trim).filter(|s| !s.is_empty()) {
        return truncate_chars(raw, MAX_TITLE_CHARS);
    }

    if let Some(first_user) = turns
        .iter()
        .find(|t| t.role == ImportedRole::User && !t.text.trim().is_empty())
    {
        let single_line = first_user
            .text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        if !single_line.is_empty() {
            return truncate_chars(single_line, MAX_TITLE_CHARS);
        }
    }

    if let Some(first_any) = turns.iter().find(|t| !t.text.trim().is_empty()) {
        let single_line = first_any
            .text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        if !single_line.is_empty() {
            return truncate_chars(single_line, MAX_TITLE_CHARS);
        }
    }

    truncate_chars(fallback, MAX_TITLE_CHARS)
}

/// 数値（UNIX 秒/ミリ秒）または ISO-8601 / RFC 3339 文字列を UNIX ミリ秒へ変換する。
pub fn parse_timestamp_ms(value: &Value) -> Option<u64> {
    match value {
        Value::Number(num) => {
            if let Some(u) = num.as_u64() {
                if u > 0 && u < 100_000_000_000 {
                    Some(u.saturating_mul(1000))
                } else {
                    Some(u)
                }
            } else if let Some(f) = num.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    if f > 0.0 && f < 100_000_000_000.0 {
                        Some((f * 1000.0) as u64)
                    } else {
                        Some(f as u64)
                    }
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if let Ok(u) = trimmed.parse::<u64>() {
                return if u > 0 && u < 100_000_000_000 {
                    Some(u.saturating_mul(1000))
                } else {
                    Some(u)
                };
            }
            parse_rfc3339_ms(trimmed)
        }
        _ => None,
    }
}

/// 依存追加なしで RFC 3339 / ISO-8601 タイムスタンプ文字列を UNIX ミリ秒へ変換する。
fn parse_rfc3339_ms(input: &str) -> Option<u64> {
    let bytes = input.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = input.get(0..4)?.parse().ok()?;
    let month: u32 = input.get(5..7)?.parse().ok()?;
    let day: u32 = input.get(8..10)?.parse().ok()?;
    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let hour: u32 = input.get(11..13)?.parse().ok()?;
    if bytes[13] != b':' {
        return None;
    }
    let minute: u32 = input.get(14..16)?.parse().ok()?;
    if bytes[16] != b':' {
        return None;
    }
    let second: u32 = input.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &input[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        let frac = &after_dot[..digits_len];
        if !frac.is_empty() {
            let mut ms_str = String::with_capacity(3);
            for i in 0..3 {
                ms_str.push(
                    frac.as_bytes()
                        .get(i)
                        .copied()
                        .map(char::from)
                        .unwrap_or('0'),
                );
            }
            millis = ms_str.parse::<i64>().ok()?;
        }
        rest = &after_dot[digits_len..];
    }

    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if rest.starts_with('+') || rest.starts_with('-') {
        if !rest.is_ascii() {
            return None;
        }
        let sign: i64 = if rest.starts_with('+') { 1 } else { -1 };
        let (h_str, m_str) = if rest.len() == 6 && rest.as_bytes()[3] == b':' {
            (&rest[1..3], &rest[4..6])
        } else if rest.len() == 5 {
            (&rest[1..3], &rest[3..5])
        } else {
            return None;
        };
        if !h_str.bytes().all(|b| b.is_ascii_digit()) || !m_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let tz_h: i64 = h_str.parse().ok()?;
        let tz_m: i64 = m_str.parse().ok()?;
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month as i64, day as i64);
    let total_secs = days * 86_400 + (hour as i64) * 3600 + (minute as i64) * 60 + (second as i64)
        - tz_offset_secs;
    if total_secs < 0 {
        return None;
    }
    Some(
        (total_secs as u64)
            .saturating_mul(1000)
            .saturating_add(millis as u64),
    )
}

/// Howard Hinnant のアルゴリズムでグレゴリオ暦日付から 1970-01-01 以降の経過日数を返す。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// JSON 文字列または配列から表示テキストを抽出する。
pub fn extract_text_from_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        parts.push(s.to_owned());
                    }
                } else if let Some(obj) = item.as_object() {
                    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(kind, "text" | "input_text" | "output_text" | "")
                        && let Some(text) = obj.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        parts.push(text.to_owned());
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// 値を JSON 文字列プレビューへ整形する。
pub fn value_to_preview(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let raw = match value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).ok()?,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed, MAX_TOOL_PREVIEW_CHARS))
    }
}

/// JSONL テキストを耐障害に 1 行ずつパースし、スキップした破損行数を返す。
///
/// 空行・空白のみの行は静かに無視し、壊れた JSON 行は `skipped_lines` へ加算して継続する。
pub fn parse_jsonl_tolerant<F>(content: &str, mut on_value: F) -> u32
where
    F: FnMut(usize, Value),
{
    let stripped = strip_utf8_bom(content);
    let mut skipped_lines: u32 = 0;
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(val) => on_value(idx, val),
            Err(_) => {
                skipped_lines = skipped_lines.saturating_add(1);
            }
        }
    }
    skipped_lines
}

/// `ImportedTurn` 列を `NormalizedAgentEvent` 列へ決定論的に変換する。
pub fn turns_to_normalized_events(
    turns: &[ImportedTurn],
    upstream_session_id: Option<&str>,
) -> Vec<NormalizedAgentEvent> {
    let mut events = Vec::new();
    if let Some(ext_id) = sanitize_upstream_session_id(upstream_session_id.map(str::to_owned)) {
        events.push(NormalizedAgentEvent::ExternalSessionBound {
            external_session_id: ext_id,
        });
    }

    for (idx, turn) in turns.iter().enumerate() {
        let call_id = format!("import-call-{}", idx + 1);
        match turn.role {
            ImportedRole::User => {
                events.push(NormalizedAgentEvent::UserMessage {
                    turn_id: turn.turn_id.clone(),
                    content: turn.text.clone(),
                    attachments: None,
                });
            }
            ImportedRole::Assistant => {
                events.push(NormalizedAgentEvent::TurnStarted {
                    turn_id: turn.turn_id.clone(),
                });
                if let Some(reasoning) = turn.reasoning.as_ref().filter(|s| !s.trim().is_empty()) {
                    events.push(NormalizedAgentEvent::ThoughtDelta {
                        turn_id: turn.turn_id.clone(),
                        delta: reasoning.clone(),
                    });
                }
                if !turn.text.is_empty() {
                    events.push(NormalizedAgentEvent::TextDelta {
                        turn_id: turn.turn_id.clone(),
                        delta: turn.text.clone(),
                    });
                }
                if turn.tool_name.is_some()
                    || turn.tool_input_preview.is_some()
                    || turn.tool_output_preview.is_some()
                {
                    let tool_name = turn.tool_name.clone().unwrap_or_else(|| "tool".to_owned());
                    let arguments_json = turn
                        .tool_input_preview
                        .clone()
                        .unwrap_or_else(|| "{}".to_owned());
                    events.push(NormalizedAgentEvent::ToolCallRequested {
                        turn_id: turn.turn_id.clone(),
                        call_id: call_id.clone(),
                        tool_name,
                        arguments_json,
                    });
                    if let Some(output) = turn
                        .tool_output_preview
                        .as_ref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        events.push(NormalizedAgentEvent::ToolCallOutputDelta {
                            turn_id: turn.turn_id.clone(),
                            call_id: call_id.clone(),
                            delta: output.clone(),
                        });
                    }
                    events.push(NormalizedAgentEvent::ToolCallCompleted {
                        turn_id: turn.turn_id.clone(),
                        call_id,
                        is_error: false,
                        summary: None,
                    });
                }
                events.push(NormalizedAgentEvent::TurnFinished {
                    turn_id: turn.turn_id.clone(),
                    stop_reason: TurnStopReason::Completed,
                });
            }
            ImportedRole::System => {
                if !turn.text.is_empty() {
                    events.push(NormalizedAgentEvent::TextDelta {
                        turn_id: turn.turn_id.clone(),
                        delta: format!("[system] {}", turn.text),
                    });
                }
            }
            ImportedRole::Tool => {
                let tool_name = turn.tool_name.clone().unwrap_or_else(|| "tool".to_owned());
                let arguments_json = turn
                    .tool_input_preview
                    .clone()
                    .unwrap_or_else(|| "{}".to_owned());
                events.push(NormalizedAgentEvent::ToolCallRequested {
                    turn_id: turn.turn_id.clone(),
                    call_id: call_id.clone(),
                    tool_name,
                    arguments_json,
                });
                let output = turn
                    .tool_output_preview
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        if turn.text.trim().is_empty() {
                            None
                        } else {
                            Some(turn.text.as_str())
                        }
                    });
                if let Some(out) = output {
                    events.push(NormalizedAgentEvent::ToolCallOutputDelta {
                        turn_id: turn.turn_id.clone(),
                        call_id: call_id.clone(),
                        delta: out.to_owned(),
                    });
                }
                events.push(NormalizedAgentEvent::ToolCallCompleted {
                    turn_id: turn.turn_id.clone(),
                    call_id,
                    is_error: false,
                    summary: None,
                });
            }
        }
    }

    events
}

/// Wave 3 の FTS5 検索・インポートメッセージ登録向け構造化レコード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedFtsMessage {
    pub turn_id: String,
    pub role: String,
    pub content: String,
    pub timestamp_ms: Option<u64>,
}

/// `ImportedConversation` を構造化 FTS5 メッセージ列へ決定論的に変換する。
pub fn conversation_to_fts_entries(conversation: &ImportedConversation) -> Vec<ImportedFtsMessage> {
    let mut messages = Vec::new();
    for turn in &conversation.turns {
        let mut segments = Vec::new();
        if !turn.text.trim().is_empty() {
            segments.push(turn.text.trim().to_owned());
        } else if let Some(reasoning) = turn.reasoning.as_ref().filter(|s| !s.trim().is_empty()) {
            segments.push(reasoning.trim().to_owned());
        }
        if matches!(turn.role, ImportedRole::Tool | ImportedRole::Assistant) && segments.is_empty()
        {
            if let Some(name) = turn.tool_name.as_ref().filter(|s| !s.trim().is_empty()) {
                segments.push(format!("tool: {}", name.trim()));
            }
            if let Some(out) = turn
                .tool_output_preview
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                segments.push(out.trim().to_owned());
            } else if let Some(inp) = turn
                .tool_input_preview
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                segments.push(inp.trim().to_owned());
            }
        }
        if !segments.is_empty() {
            messages.push(ImportedFtsMessage {
                turn_id: turn.turn_id.clone(),
                role: turn.role.as_str().to_owned(),
                content: segments.join("\n"),
                timestamp_ms: turn.timestamp_ms,
            });
        }
    }
    messages
}

/// `ImportedConversation` を FTS5 検索用 `(role, content)` メッセージ列へ決定論的に変換する。
pub fn conversation_to_fts_messages(conversation: &ImportedConversation) -> Vec<(String, String)> {
    conversation_to_fts_entries(conversation)
        .into_iter()
        .map(|entry| (entry.role, entry.content))
        .collect()
}

/// パース結果から `ImportedConversation` を構築する共通ビルダー。
#[allow(clippy::too_many_arguments)]
pub fn build_conversation(
    source_kind: ImportSourceKind,
    canonical_path: &Path,
    file_sha256: String,
    explicit_title: Option<&str>,
    cwd_hint: Option<String>,
    upstream_session_id: Option<String>,
    native_driver_id: Option<&'static str>,
    turns: Vec<ImportedTurn>,
    skipped_lines: u32,
) -> Result<ImportedConversation, ImportError> {
    if turns.is_empty() {
        return Err(ImportError::ParseFailed(format!(
            "no valid conversation turns found in {}",
            normalize_display_hint(canonical_path)
        )));
    }

    let upstream_session_id = sanitize_upstream_session_id(upstream_session_id);
    let source_display_hint = normalize_display_hint(canonical_path);
    let source_session_key =
        make_source_session_key(source_kind, upstream_session_id.as_deref(), &file_sha256);
    let title = derive_title(explicit_title, &turns, &source_display_hint);
    let native_resume_supported = native_driver_id.is_some() && upstream_session_id.is_some();
    let native_resume_driver_id = if native_resume_supported {
        native_driver_id.map(str::to_owned)
    } else {
        None
    };
    let bound_session_id = if native_resume_supported {
        upstream_session_id.as_deref()
    } else {
        None
    };
    let normalized_events = turns_to_normalized_events(&turns, bound_session_id);

    Ok(ImportedConversation {
        source_kind,
        source_session_key,
        source_file_sha256: file_sha256,
        source_display_hint,
        title,
        cwd_hint,
        upstream_session_id,
        native_resume_supported,
        native_resume_driver_id,
        turns,
        normalized_events,
        skipped_lines,
    })
}

/// パース済み会話ドキュメントの中間メタ情報。
#[derive(Debug, Default)]
pub struct ParsedDoc {
    pub upstream_id: Option<String>,
    pub cwd_hint: Option<String>,
    pub title: Option<String>,
    pub model_hint: Option<String>,
    pub reasoning_effort_hint: Option<String>,
    pub turns: Vec<ImportedTurn>,
    pub skipped_lines: u32,
}

/// 発見ファイル記述子を安全に構築する。
pub fn build_discovered_file(
    source_kind: ImportSourceKind,
    path: PathBuf,
    conversation: &ImportedConversation,
) -> DiscoveredSourceFile {
    let (file_size_bytes, modified_at_ms) = file_metadata_summary(&path);
    DiscoveredSourceFile {
        source_kind,
        source_display_hint: conversation.source_display_hint.clone(),
        source_session_key: conversation.source_session_key.clone(),
        title: Some(conversation.title.clone()),
        cwd_hint: conversation.cwd_hint.clone(),
        path,
        file_size_bytes,
        modified_at_ms,
    }
}

/// SQLite データベース本体の拡張子（`.sqlite`, `.sqlite3`, `.db`, `.vscdb`）かどうかを判定する。
pub fn is_sqlite_extension(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.contains(':') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("sqlite" | "sqlite3" | "db" | "vscdb")
    ) && !lower.ends_with("-wal")
        && !lower.ends_with("-shm")
        && !lower.ends_with("-journal")
        && !lower.ends_with(".backup")
}

/// 指定ディレクトリ配下から対象 SQLite ファイル（通常ファイル・非シンボリックリンク・16 GiB 以内）を安全に列挙する。
pub fn walk_sqlite_files(
    root: &Path,
    max_depth: usize,
    allowed_file_names: &[&str],
) -> Vec<PathBuf> {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return Vec::new();
    };
    if root_meta.file_type().is_symlink() {
        return Vec::new();
    }
    if root_meta.is_file() {
        if is_sqlite_extension(root) && root_meta.len() <= MAX_IMPORT_SQLITE_DIRECT_BYTES {
            return vec![root.to_path_buf()];
        }
        return Vec::new();
    }
    if !root_meta.is_dir() {
        return Vec::new();
    }

    let mut files = Vec::new();
    let mut scanned: usize = 0;
    for entry in WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
    {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_DISCOVER_SCAN_ENTRIES {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_sqlite_extension(path) {
            continue;
        }
        if !allowed_file_names.is_empty() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !allowed_file_names
                .iter()
                .any(|allowed| name.eq_ignore_ascii_case(allowed))
            {
                continue;
            }
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_IMPORT_SQLITE_DIRECT_BYTES {
            continue;
        }
        files.push(entry.into_path());
        if files.len() >= MAX_DISCOVER_FILES {
            break;
        }
    }
    files
}

/// バイト列を UTF-8 境界まで安全に切り詰めて文字列化する（末尾の不完全 UTF-8 シーケンスを除去）。
fn utf8_prefix_lossless_truncate(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if err.error_len().is_none() {
                // 末尾が不完全なマルチバイト文字で切れたケースのみ切り詰める
                String::from_utf8_lossy(&bytes[..valid_up_to]).into_owned()
            } else {
                String::from_utf8_lossy(bytes).into_owned()
            }
        }
    }
}

/// 先頭・末尾高速サンプリング結果タプル。
pub type HeadTailSample = (PathBuf, String, Option<String>, u64, Option<u64>);

/// 高速メタデータ探索向けに、ファイル先頭最大 `max_head_bytes` と必要に応じて末尾最大 `max_tail_bytes` のみを読み取る。
///
/// 戻り値: `(正規化パス, 先頭テキスト, 末尾テキスト(先頭で全文読了時は None), ファイルサイズ, 更新時刻ms)`。
pub fn read_file_head_and_tail(
    path: &Path,
    max_head_bytes: usize,
    max_tail_bytes: usize,
) -> Result<HeadTailSample, ImportError> {
    let canonical = validate_import_source_path(path).map_err(map_security_error)?;
    let hint = normalize_display_hint(&canonical);
    let mut file = File::open(&canonical)
        .map_err(|err| ImportError::Io(format!("failed to open {hint}: {err}")))?;
    let meta = file
        .metadata()
        .map_err(|err| ImportError::Io(format!("failed to stat {hint}: {err}")))?;
    if !meta.is_file() {
        return Err(ImportError::InvalidSourcePath(format!(
            "import source must be a regular file: {hint}"
        )));
    }
    let file_size = meta.len();
    if file_size > MAX_IMPORT_FILE_BYTES {
        return Err(ImportError::FileTooLarge {
            path: hint,
            size_bytes: file_size,
            limit_bytes: MAX_IMPORT_FILE_BYTES,
        });
    }
    let modified_at_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);

    let head_cap = (max_head_bytes as u64).min(file_size) as usize;
    let mut head_bytes = Vec::with_capacity(head_cap);
    (&file)
        .take(max_head_bytes as u64)
        .read_to_end(&mut head_bytes)
        .map_err(|err| ImportError::Io(format!("failed to read head of {hint}: {err}")))?;

    let mut head_text = utf8_prefix_lossless_truncate(&head_bytes);
    let truncated_head = file_size > head_bytes.len() as u64;
    if truncated_head && let Some(last_nl) = head_text.rfind('\n') {
        head_text.truncate(last_nl + 1);
    }

    let tail_text = if truncated_head && max_tail_bytes > 0 {
        let start = file_size.saturating_sub(max_tail_bytes as u64);
        if file.seek(SeekFrom::Start(start)).is_ok() {
            let mut tail_bytes = Vec::new();
            if (&file)
                .take(max_tail_bytes as u64)
                .read_to_end(&mut tail_bytes)
                .is_ok()
            {
                let start_idx = tail_bytes
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                let slice = &tail_bytes[start_idx..];
                let text = String::from_utf8_lossy(slice).into_owned();
                if text.trim().is_empty() {
                    None
                } else {
                    Some(text)
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok((canonical, head_text, tail_text, file_size, modified_at_ms))
}

/// JSON オブジェクトから最初に非空文字列を持つキーの値を取得する。
pub fn extract_non_empty_str(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<String> {
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

/// JSON オブジェクトから最初に有効な（サニタイズ済み）モデル ID ヒントを抽出する。
pub fn extract_sanitized_model(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<String> {
    for key in keys {
        if let Some(raw) = obj.get(*key).and_then(Value::as_str)
            && let Some(model) = sanitize_model_hint(raw)
        {
            return Some(model);
        }
    }
    None
}

/// JSON オブジェクトから最初に有効な（正規化済み）推論レベル（Effort）を抽出する。
pub fn extract_normalized_effort(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<String> {
    for key in keys {
        if let Some(raw) = obj.get(*key).and_then(Value::as_str)
            && let Some(effort) = normalize_reasoning_effort_hint(raw)
        {
            return Some(effort);
        }
    }
    None
}

/// `options` フィールド（オブジェクト形式および `[{id, value}]` 配列形式の双方）から推論レベルを抽出する。
pub fn extract_effort_from_options_value(val: &Value) -> Option<String> {
    const EFFORT_KEYS: &[&str] = &[
        "reasoningEffort",
        "reasoning_effort",
        "effort",
        "thought_level",
        "thoughtLevel",
        "thinkingLevel",
        "thinking_level",
        "thinkingEffort",
        "thinking_effort",
        "variant",
    ];
    match val {
        Value::Object(map) => {
            if let Some(e) = extract_normalized_effort(map, EFFORT_KEYS) {
                return Some(e);
            }
            if let Some(nested) = map.get("reasoning").and_then(Value::as_object)
                && let Some(e) = extract_normalized_effort(nested, &["effort", "level"])
            {
                return Some(e);
            }
            if let Some(nested) = map.get("thinking").and_then(Value::as_object)
                && let Some(e) = extract_normalized_effort(nested, &["level", "effort"])
            {
                return Some(e);
            }
            None
        }
        Value::Array(items) => {
            let mut latest: Option<String> = None;
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(id) = extract_non_empty_str(obj, &["id", "key", "name"]) else {
                    continue;
                };
                let id_matches = EFFORT_KEYS.iter().any(|k| k.eq_ignore_ascii_case(&id));
                if !id_matches {
                    continue;
                }
                if let Some(raw_val) = obj.get("value").and_then(Value::as_str)
                    && let Some(effort) = normalize_reasoning_effort_hint(raw_val)
                {
                    latest = Some(effort);
                }
            }
            latest
        }
        _ => None,
    }
}

/// `source_session_key` から `"<source_kind>:"` 接頭辞を剥がした生 ID 部分を返す。
pub fn strip_source_key_prefix(raw_key: &str, kind: ImportSourceKind) -> &str {
    let trimmed = raw_key.trim();
    let prefix = format!("{}:", kind.as_str());
    trimmed.strip_prefix(&prefix).unwrap_or(trimmed)
}

/// パス一覧の順序を維持したまま重複を除去する。
pub fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let norm = {
            let s = p.to_string_lossy().replace('\\', "/");
            #[cfg(windows)]
            {
                s.to_ascii_lowercase()
            }
            #[cfg(not(windows))]
            {
                s
            }
        };
        if seen.insert(norm) {
            out.push(p);
        }
    }
    out
}

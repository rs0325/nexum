//! AcmeForge フォーク境界 #3: 追加 Driver / Cloud Connector / Importer の登録フィクスチャ。
//!
//! 追加クレート依存ゼロのまま、`extra_drivers` / `extra_cloud_connectors` / `extra_importers` の
//! 3 系統すべてをこの 1 ファイルのみで実装・登録する。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use nexum_contracts::{
    AuthLayer, CloudPresetDescriptor, CloudPresetProfile, ImportSourceKind, RemoteTransportKind,
};
use nexum_core::driver::{
    AgentDriver, BoxFuture, DriverAvailability, DriverCapabilities, DriverError, DriverEventSender,
    DriverTurnInput, LiveSession, SessionStartSpec,
};
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};

const ACME_CLOUD_PRESET_TOML: &str = include_str!("../../../presets/clouds/acme-cloud-preset.toml");
const MAX_IMPORT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 5;

// =========================================================================
// 1. AcmeCustomDriver ("ext:acme-driver")
// =========================================================================

struct AcmeLiveSession;

impl LiveSession for AcmeLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, _input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

struct AcmeCustomDriver;

impl AgentDriver for AcmeCustomDriver {
    fn driver_id(&self) -> &str {
        "ext:acme-driver"
    }

    fn display_name(&self) -> &str {
        "Acme Custom Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            supports_mid_turn_steer: false,
            auth_layer: AuthLayer::ApiKeyOrIam,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: None,
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        _event_tx: DriverEventSender,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async { Ok(Arc::new(AcmeLiveSession) as Arc<dyn LiveSession>) })
    }
}

/// 追加エージェントドライバーを返す拡張登録フック。
pub fn extra_drivers() -> Vec<Arc<dyn AgentDriver>> {
    vec![Arc::new(AcmeCustomDriver)]
}

// =========================================================================
// 2. Cloud Connectors ("acme-bastion" from Boundary #2 + "ext:acme-cloud")
// =========================================================================

fn parse_flat_toml_string(raw: &str, key: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        let Some((lhs, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        if lhs.trim() == key {
            let val = rhs.trim();
            if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
                return Some(val[1..val.len() - 1].to_owned());
            }
        }
    }
    None
}

fn acme_bastion_from_preset_toml() -> CloudPresetDescriptor {
    let preset_id = parse_flat_toml_string(ACME_CLOUD_PRESET_TOML, "preset_id")
        .expect("acme-cloud-preset.toml must define top-level preset_id");
    let display_name = parse_flat_toml_string(ACME_CLOUD_PRESET_TOML, "display_name")
        .expect("acme-cloud-preset.toml must define top-level display_name");
    let description = parse_flat_toml_string(ACME_CLOUD_PRESET_TOML, "description")
        .expect("acme-cloud-preset.toml must define top-level description");

    CloudPresetDescriptor {
        preset_id,
        display_name,
        description,
        auth_layer: AuthLayer::ApiKeyOrIam,
        required_binaries: vec!["ssh".to_owned()],
        available: true,
        missing_binaries: Vec::new(),
        profiles: vec![CloudPresetProfile {
            profile_id: "acme-bastion-ssh".to_owned(),
            display_name: "Acme Bastion (SSH / SFTP)".to_owned(),
            transport: RemoteTransportKind::DirectSsh,
            supports_sftp: true,
            command: "ssh".to_owned(),
            args_template: vec![
                "-W".to_owned(),
                "{host}:{port}".to_owned(),
                "{bastion}".to_owned(),
            ],
            required_params: vec!["bastion".to_owned(), "host".to_owned()],
            default_port: Some(22),
        }],
        unsupported_notice_i18n_key: None,
    }
}

fn acme_cloud_extension() -> CloudPresetDescriptor {
    CloudPresetDescriptor {
        preset_id: "ext:acme-cloud".to_owned(),
        display_name: "Acme Cloud Connector".to_owned(),
        description: "AcmeForge 拡張クラウドコネクタ（フォーク境界 #3 登録）".to_owned(),
        auth_layer: AuthLayer::ApiKeyOrIam,
        required_binaries: Vec::new(),
        available: true,
        missing_binaries: Vec::new(),
        profiles: vec![CloudPresetProfile {
            profile_id: "ext-acme-cloud-ssh".to_owned(),
            display_name: "Acme Cloud Direct SSH".to_owned(),
            transport: RemoteTransportKind::DirectSsh,
            supports_sftp: true,
            command: "ssh".to_owned(),
            args_template: vec!["{host}".to_owned()],
            required_params: vec!["host".to_owned()],
            default_port: Some(22),
        }],
        unsupported_notice_i18n_key: None,
    }
}

/// 追加クラウド接続プリセット記述子を返す拡張登録フック。
pub fn extra_cloud_connectors() -> Vec<CloudPresetDescriptor> {
    vec![acme_bastion_from_preset_toml(), acme_cloud_extension()]
}

// =========================================================================
// 3. AcmeSessionImporter ("ext:acme-importer") — 追加依存ゼロの純 std 実装
// =========================================================================

enum JsonVal {
    Primitive,
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

impl JsonVal {
    fn as_obj(&self) -> Option<&BTreeMap<String, JsonVal>> {
        match self {
            Self::Obj(m) => Some(m),
            _ => None,
        }
    }

    fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            Self::Arr(v) => Some(v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') => self.expect_literal(b"true").map(|()| JsonVal::Primitive),
            Some(b'f') => self.expect_literal(b"false").map(|()| JsonVal::Primitive),
            Some(b'n') => self.expect_literal(b"null").map(|()| JsonVal::Primitive),
            Some(b'-' | b'0'..=b'9') => {
                self.skip_number();
                Ok(JsonVal::Primitive)
            }
            other => Err(format!("unexpected JSON token: {other:?}")),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid JSON literal".to_owned())
        }
    }

    fn skip_number(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected '\"'".to_owned());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = self
                            .bytes
                            .get(self.pos..self.pos + 4)
                            .ok_or("short \\u escape")?;
                        let hex_str = std::str::from_utf8(hex).map_err(|_| "bad \\u")?;
                        let code = u32::from_str_radix(hex_str, 16).map_err(|_| "bad \\u hex")?;
                        self.pos += 4;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                    _ => return Err("unknown JSON escape".to_owned()),
                }
            } else {
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in string")?;
                let ch = rest.chars().next().ok_or("unexpected EOF")?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err("expected ',' or ']'".to_owned()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'".to_owned());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                _ => return Err("expected ',' or '}'".to_owned()),
            }
        }
    }
}

fn parse_json(input: &str) -> Result<JsonVal, String> {
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing characters in JSON".to_owned());
    }
    Ok(val)
}

fn is_blocked_db_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("sqlite" | "sqlite3" | "db" | "db-wal" | "db-shm")
    )
}

fn is_json_or_jsonl(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("json" | "jsonl")
    )
}

fn walk_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_files(&path, depth + 1, out);
        } else if meta.is_file() && meta.len() <= MAX_IMPORT_BYTES && !is_blocked_db_file(&path) {
            out.push(path);
        }
    }
}

fn simple_hash_hex(bytes: &[u8]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in bytes {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0100_0000_01b3);
        h2 ^= u64::from(b);
    }
    format!("{h1:016x}{h2:016x}")
}

fn parse_role(raw: &str) -> Option<ImportedRole> {
    match raw.to_ascii_lowercase().as_str() {
        "user" | "human" => Some(ImportedRole::User),
        "assistant" | "agent" | "model" => Some(ImportedRole::Assistant),
        "system" => Some(ImportedRole::System),
        "tool" => Some(ImportedRole::Tool),
        _ => None,
    }
}

fn push_turn_from_obj(obj: &BTreeMap<String, JsonVal>, turns: &mut Vec<ImportedTurn>) {
    let role_raw = obj
        .get("role")
        .or_else(|| obj.get("author"))
        .or_else(|| obj.get("type"))
        .and_then(JsonVal::as_str)
        .unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        return;
    };
    let text = obj
        .get("text")
        .or_else(|| obj.get("content"))
        .or_else(|| obj.get("message"))
        .and_then(JsonVal::as_str)
        .unwrap_or("")
        .to_owned();
    let reasoning = obj
        .get("reasoning")
        .or_else(|| obj.get("thinking"))
        .and_then(JsonVal::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    if text.trim().is_empty() && reasoning.is_none() {
        return;
    }
    turns.push(ImportedTurn {
        turn_id: format!("acme-turn-{}", turns.len() + 1),
        role,
        text,
        reasoning,
        tool_name: None,
        tool_input_preview: None,
        tool_output_preview: None,
        timestamp_ms: None,
    });
}

struct AcmeSessionImporter;

impl AcmeSessionImporter {
    fn parse_content(path: &Path) -> Result<ImportedConversation, ImportError> {
        if is_blocked_db_file(path) {
            return Err(ImportError::InvalidSourcePath(
                "database files are not allowed".to_owned(),
            ));
        }
        let meta = fs::metadata(path).map_err(|e| ImportError::Io(e.to_string()))?;
        if meta.len() > MAX_IMPORT_BYTES {
            return Err(ImportError::FileTooLarge {
                path: path.to_string_lossy().into_owned(),
                size_bytes: meta.len(),
                limit_bytes: MAX_IMPORT_BYTES,
            });
        }
        let raw_bytes = fs::read(path).map_err(|e| ImportError::Io(e.to_string()))?;
        let raw_str = std::str::from_utf8(&raw_bytes)
            .map_err(|e| ImportError::ParseFailed(e.to_string()))?;
        let cleaned = raw_str.strip_prefix('\u{feff}').unwrap_or(raw_str).trim();
        if cleaned.is_empty() {
            return Err(ImportError::UnsupportedFormat("empty file".to_owned()));
        }

        let sha = simple_hash_hex(&raw_bytes);
        let hint = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session.json")
            .to_owned();

        // 1. 単一 JSON オブジェクト（Acme 独自形式 または T3 Code エクスポート形式）
        if let Ok(JsonVal::Obj(root)) = parse_json(cleaned) {
            let is_acme = root
                .get("acme_importer")
                .and_then(JsonVal::as_str)
                .is_some_and(|v| v == "ext:acme-importer");
            let thread_obj = root.get("thread").and_then(JsonVal::as_obj);

            if !is_acme && thread_obj.is_none() {
                return Err(ImportError::UnsupportedFormat(
                    "not an Acme or T3 export JSON".to_owned(),
                ));
            }

            let id = thread_obj
                .and_then(|t| t.get("id"))
                .or_else(|| root.get("id"))
                .and_then(JsonVal::as_str)
                .unwrap_or("smoke");
            let title = thread_obj
                .and_then(|t| t.get("title"))
                .or_else(|| root.get("title"))
                .and_then(JsonVal::as_str)
                .unwrap_or("Acme Imported Session")
                .to_owned();
            let cwd_hint = thread_obj
                .and_then(|t| t.get("cwd").or_else(|| t.get("working_dir")))
                .or_else(|| root.get("cwd"))
                .and_then(JsonVal::as_str)
                .map(str::to_owned);

            let mut turns = Vec::new();
            if let Some(messages) = root.get("messages").and_then(JsonVal::as_arr) {
                for msg in messages {
                    if let Some(obj) = msg.as_obj() {
                        push_turn_from_obj(obj, &mut turns);
                    }
                }
            }
            if turns.is_empty() {
                return Err(ImportError::UnsupportedFormat("no turns found".to_owned()));
            }

            let source_session_key = if is_acme {
                format!("ext:acme-importer:{id}")
            } else {
                format!("t3_code:{id}")
            };

            return Ok(ImportedConversation {
                source_kind: ImportSourceKind::T3Code,
                source_session_key,
                source_file_sha256: sha,
                source_display_hint: hint,
                title,
                cwd_hint,
                upstream_session_id: None,
                native_resume_supported: false,
                native_resume_driver_id: None,
                turns,
                normalized_events: Vec::new(),
                skipped_lines: 0,
            });
        }

        // 2. JSONL 形式（先頭行が `{"type":"thread_meta", ...}` の T3 JSONL）
        let mut is_t3_jsonl = false;
        let mut id: Option<String> = None;
        let mut title: Option<String> = None;
        let mut cwd_hint: Option<String> = None;
        let mut turns = Vec::new();
        let mut skipped_lines = 0u32;

        for line in cleaned.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(JsonVal::Obj(obj)) = parse_json(trimmed) else {
                skipped_lines = skipped_lines.saturating_add(1);
                continue;
            };
            if obj.get("type").and_then(JsonVal::as_str) == Some("thread_meta") {
                is_t3_jsonl = true;
                id = obj.get("id").and_then(JsonVal::as_str).map(str::to_owned);
                title = obj.get("title").and_then(JsonVal::as_str).map(str::to_owned);
                cwd_hint = obj
                    .get("cwd")
                    .or_else(|| obj.get("working_dir"))
                    .and_then(JsonVal::as_str)
                    .map(str::to_owned);
                continue;
            }
            push_turn_from_obj(&obj, &mut turns);
        }

        if !is_t3_jsonl || turns.is_empty() {
            return Err(ImportError::UnsupportedFormat(
                "not a supported Acme/T3 JSONL export".to_owned(),
            ));
        }

        let session_id = id.unwrap_or_else(|| sha.clone());
        Ok(ImportedConversation {
            source_kind: ImportSourceKind::T3Code,
            source_session_key: format!("t3_code:{session_id}"),
            source_file_sha256: sha,
            source_display_hint: hint,
            title: title.unwrap_or_else(|| "T3 JSONL Export".to_owned()),
            cwd_hint,
            upstream_session_id: None,
            native_resume_supported: false,
            native_resume_driver_id: None,
            turns,
            normalized_events: Vec::new(),
            skipped_lines,
        })
    }
}

impl SessionImporter for AcmeSessionImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::T3Code
    }

    fn display_name(&self) -> &'static str {
        "ext:acme-importer"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        let mut files = Vec::new();
        for root in search_roots {
            if root.is_file() {
                files.push(root.clone());
            } else if root.is_dir() {
                walk_files(root, 0, &mut files);
            }
        }

        let mut discovered = Vec::new();
        for path in files {
            if !is_json_or_jsonl(&path) {
                continue;
            }
            let Ok(conv) = Self::parse_content(&path) else {
                continue;
            };
            let meta = fs::metadata(&path).ok();
            let file_size_bytes = meta.as_ref().map_or(0, fs::Metadata::len);
            let modified_at_ms = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| u64::try_from(d.as_millis()).ok());

            discovered.push(DiscoveredSourceFile {
                source_kind: ImportSourceKind::T3Code,
                path,
                source_display_hint: conv.source_display_hint,
                source_session_key: conv.source_session_key,
                title: Some(conv.title),
                cwd_hint: conv.cwd_hint,
                file_size_bytes,
                modified_at_ms,
            });
        }
        discovered
    }

    fn parse_file(&self, path: &Path) -> Result<ImportedConversation, ImportError> {
        Self::parse_content(path)
    }
}

/// 追加セッションインポーターを返す拡張登録フック。
pub fn extra_importers() -> Vec<Arc<dyn SessionImporter>> {
    vec![Arc::new(AcmeSessionImporter)]
}

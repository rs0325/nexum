//! Tauri v2 ワンクリック自動アップデータ統合・URL/署名検証・状態管理。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::utils::config::BundleType;
use tauri::{AppHandle, Manager, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::brand::{BrandConfig, manifest_version};
use crate::daemon;
use crate::state::{AppRuntimeState, current_epoch_ms};
use crate::window::emit_updater_state;

/// 更新確認 HTTP リクエストのタイムアウト。
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// パッケージダウンロードの最大タイムアウト。
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// インストール前の稼働中 `nexumd` 停止待機タイムアウト。
const DAEMON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// ダウンロード進捗通知の最小間隔。
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);

/// エラーメッセージの最大長（文字数）。
const MAX_SANITIZED_ERROR_CHARS: usize = 240;

/// アップデータ HTTP リダイレクトの最大許容ホップ数。
const MAX_UPDATER_REDIRECT_HOPS: usize = 10;

/// アップデータの状態フェーズ（`apps/web` の共有 JSON 契約と厳格一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdaterPhase {
    Disabled,
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    ShuttingDownDaemon,
    Installing,
    Restarting,
    Error,
}

impl UpdaterPhase {
    /// ダウンロード以降の進行中フェーズ（再確認を抑止すべき状態）かを返す。
    pub fn is_busy_install_flow(self) -> bool {
        matches!(
            self,
            Self::Downloading
                | Self::Verifying
                | Self::ShuttingDownDaemon
                | Self::Installing
                | Self::Restarting
        )
    }
}

/// Rust ⇄ WebView 間のアップデータ状態スナップショット（JSON 契約正本）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterStateSnapshot {
    pub enabled: bool,
    pub can_auto_install: bool,
    pub status: UpdaterPhase,
    pub current_version: String,
    pub available_version: Option<String>,
    pub release_notes: Option<String>,
    pub pub_date: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error_message: Option<String>,
    pub checked_at_epoch_ms: Option<u64>,
}

/// 指定の `BundleType` が現在の OS で自動上書きインストール可能かを判定する。
pub fn can_auto_install_for_bundle(bundle: Option<BundleType>) -> bool {
    #[cfg(target_os = "windows")]
    {
        matches!(bundle, Some(BundleType::Nsis | BundleType::Msi))
    }

    #[cfg(target_os = "macos")]
    {
        matches!(bundle, Some(BundleType::App))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        matches!(
            bundle,
            Some(BundleType::Deb | BundleType::Rpm | BundleType::AppImage)
        )
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let _ = bundle;
        false
    }
}

/// 現在の実行形態が自動上書きインストールに対応しているかを判定する。
///
/// ポータブル版や `cargo run` 実行時（`bundle_type() == None`）は `false` を返す。
pub fn can_auto_install() -> bool {
    let bundle = tauri::utils::platform::bundle_type();
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        can_auto_install_for_bundle(bundle)
            || std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        can_auto_install_for_bundle(bundle)
    }
}

/// IPv4 アドレスが公開インターネット宛てとして不適切（ループバック・プライベート・リンクローカル・CGNAT・未指定等）か判定する。
fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_this_network = octets[0] == 0;
    let is_reserved_future = octets[0] >= 240;

    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat
        || is_this_network
        || is_reserved_future
}

/// IPv6 アドレスが公開インターネット宛てとして不適切かを判定する。
fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let is_ipv4_mapped = ip.to_ipv4_mapped().is_some();
    let is_ipv4_compatible = ip.to_ipv4().is_some();

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_ipv4_mapped
        || is_ipv4_compatible
}

/// アップデータ URL が安全な公開 HTTPS エンドポイントであることを検証する。
///
/// - 本番（`allow_test_loopback == false`）では `https://` 必須、userinfo 禁止、ホスト必須、
///   `localhost` / `.localhost`、IPv4 ループバック・プライベート・リンクローカル・未指定・CGNAT、
///   IPv6 ループバック・ユニークローカル・リンクローカル・IPv4 射影アドレスをすべて拒否する。
/// - 単体テスト用の `allow_test_loopback == true` の場合のみ、ループバック宛ての `http://` / `https://` を許可する。
pub fn validate_https_public_url(url: &Url, allow_test_loopback: bool) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("updater URL must not contain userinfo".to_owned());
    }

    let raw_host = url
        .host_str()
        .ok_or_else(|| "updater URL must specify a host".to_owned())?;
    let host_unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let host_lower = host_unbracketed.trim_end_matches('.').to_ascii_lowercase();

    if host_lower.is_empty() {
        return Err("updater URL host must not be empty".to_owned());
    }

    let is_localhost_name = host_lower == "localhost" || host_lower.ends_with(".localhost");
    let parsed_ip = host_unbracketed.parse::<IpAddr>().ok();

    let is_loopback_target = is_localhost_name
        || matches!(parsed_ip, Some(IpAddr::V4(v4)) if v4.is_loopback())
        || matches!(parsed_ip, Some(IpAddr::V6(v6)) if v6.is_loopback());

    match url.scheme() {
        "https" => {}
        "http" if allow_test_loopback && is_loopback_target => {}
        _ => {
            return Err("updater URL must use https".to_owned());
        }
    }

    if is_localhost_name {
        if allow_test_loopback {
            return Ok(());
        }
        return Err("updater URL must not target localhost".to_owned());
    }

    if let Some(ip) = parsed_ip {
        match ip {
            IpAddr::V4(v4) => {
                if allow_test_loopback && v4.is_loopback() {
                    return Ok(());
                }
                if is_blocked_ipv4(v4) {
                    return Err("updater URL must not target a non-public IPv4 address".to_owned());
                }
            }
            IpAddr::V6(v6) => {
                if allow_test_loopback && v6.is_loopback() {
                    return Ok(());
                }
                if is_blocked_ipv6(v6) {
                    return Err("updater URL must not target a non-public IPv6 address".to_owned());
                }
            }
        }
    }

    Ok(())
}

/// アップデータ HTTP リダイレクト先の安全性を検証する。
///
/// ホップ数上限（`MAX_UPDATER_REDIRECT_HOPS`）超過、または `validate_https_public_url(..., false)` を
/// 満たさないリダイレクト先（ループバック・プライベート IP・リンクローカル・userinfo・`http://` 等）を拒否する。
pub fn validate_updater_redirect_target(
    next_url: &Url,
    previous_hops: usize,
) -> Result<(), String> {
    if previous_hops >= MAX_UPDATER_REDIRECT_HOPS {
        return Err(format!(
            "too many redirects (max {MAX_UPDATER_REDIRECT_HOPS})"
        ));
    }
    validate_https_public_url(next_url, false)
        .map_err(|err| format!("rejected unsafe updater redirect target: {err}"))
}

/// アップデータ HTTP クライアント用の SSRF 防止リダイレクトポリシーを生成する。
pub fn build_updater_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        match validate_updater_redirect_target(attempt.url(), attempt.previous().len()) {
            Ok(()) => attempt.follow(),
            Err(err) => attempt.error(err),
        }
    })
}

/// 標準 Base64 文字列をデコードする（外部クレート追加なしの軽量デコーダ）。
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() || !cleaned.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_owned());
    }

    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let (quads, _) = cleaned.as_chunks::<4>();
    let mut chunks = quads.iter().peekable();
    while let Some(chunk) = chunks.next() {
        let is_last = chunks.peek().is_none();
        let mut vals = [0u8; 4];
        let mut pad = 0usize;

        for (idx, &byte) in chunk.iter().enumerate() {
            if byte == b'=' {
                if !is_last || idx < 2 || (idx == 2 && chunk[3] != b'=') {
                    return Err("invalid base64 padding".to_owned());
                }
                pad += 1;
                vals[idx] = 0;
            } else {
                if pad > 0 {
                    return Err("invalid base64 padding".to_owned());
                }
                vals[idx] = match byte {
                    b'A'..=b'Z' => byte - b'A',
                    b'a'..=b'z' => byte - b'a' + 26,
                    b'0'..=b'9' => byte - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err("invalid base64 character".to_owned()),
                };
            }
        }

        let triple = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push(((triple >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xff) as u8);
        }
    }

    Ok(out)
}

/// Base64 エンコードされた Minisign 公開鍵の構造を検証し、8 バイトの鍵 ID を返す。
pub fn validate_minisign_pubkey(pubkey_b64: &str) -> Result<[u8; 8], String> {
    let trimmed = pubkey_b64.trim();
    if trimmed.is_empty() {
        return Err("minisign public key is empty".to_owned());
    }

    let decoded_bytes = decode_base64(trimmed)
        .map_err(|err| format!("invalid base64 in minisign public key: {err}"))?;
    let text = String::from_utf8(decoded_bytes)
        .map_err(|_| "minisign public key is not valid UTF-8".to_owned())?;

    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let comment = lines
        .next()
        .ok_or_else(|| "minisign public key missing comment line".to_owned())?;
    if !comment.starts_with("untrusted comment:") {
        return Err("minisign public key missing untrusted comment prefix".to_owned());
    }

    let key_line = lines
        .next()
        .ok_or_else(|| "minisign public key missing key data line".to_owned())?;
    if lines.next().is_some() {
        return Err("minisign public key has unexpected extra lines".to_owned());
    }

    let key_bytes = decode_base64(key_line)
        .map_err(|err| format!("invalid base64 in minisign public key payload: {err}"))?;
    if key_bytes.len() != 42 {
        return Err(format!(
            "minisign public key payload must be 42 bytes, got {}",
            key_bytes.len()
        ));
    }
    if &key_bytes[0..2] != b"Ed" {
        return Err("unsupported minisign public key algorithm".to_owned());
    }

    let mut key_id = [0u8; 8];
    key_id.copy_from_slice(&key_bytes[2..10]);
    Ok(key_id)
}

/// Base64 エンコードされた Minisign 署名エンベロープを事前検証する。
///
/// 鍵 ID の一致、署名構造（4 行形式・74 バイト署名・64 バイトグローバル署名）、および
/// `trusted comment` 内の `version:<ver>` と `announced_version` の一致を検証する。
/// （実ペイロードの Ed25519 + Blake2b-512 暗号検証は `tauri-plugin-updater` 内の
/// `minisign-verify` により `require_signed_version = true` で強制実行される。）
pub fn validate_minisign_signature(
    pubkey_b64: &str,
    signature_b64: &str,
    announced_version: &str,
) -> Result<(), String> {
    let expected_key_id = validate_minisign_pubkey(pubkey_b64)?;

    let decoded_sig = decode_base64(signature_b64.trim())
        .map_err(|err| format!("invalid base64 in minisign signature: {err}"))?;
    let text = String::from_utf8(decoded_sig)
        .map_err(|_| "minisign signature is not valid UTF-8".to_owned())?;

    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 4 {
        return Err(format!(
            "minisign signature must have 4 lines, got {}",
            lines.len()
        ));
    }

    if !lines[0].starts_with("untrusted comment:") {
        return Err("minisign signature missing untrusted comment prefix".to_owned());
    }

    let sig_bytes = decode_base64(lines[1])
        .map_err(|err| format!("invalid base64 in minisign signature line: {err}"))?;
    if sig_bytes.len() != 74 {
        return Err(format!(
            "minisign signature payload must be 74 bytes, got {}",
            sig_bytes.len()
        ));
    }
    if &sig_bytes[0..2] != b"ED" && &sig_bytes[0..2] != b"Ed" {
        return Err("unsupported minisign signature algorithm".to_owned());
    }
    if sig_bytes[2..10] != expected_key_id {
        return Err("minisign signature key ID does not match configured public key".to_owned());
    }

    let Some(trusted_body) = lines[2].strip_prefix("trusted comment:") else {
        return Err("minisign signature missing trusted comment prefix".to_owned());
    };
    let signed_version = trusted_body
        .trim()
        .split('\t')
        .find_map(|field| field.strip_prefix("version:"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "minisign signature missing required signed version".to_owned())?;

    let norm_signed = signed_version.trim_start_matches('v');
    let norm_announced = announced_version.trim().trim_start_matches('v');
    if norm_signed != norm_announced {
        return Err(format!(
            "minisign signed version '{signed_version}' does not match announced version '{announced_version}'"
        ));
    }

    let global_sig_bytes = decode_base64(lines[3])
        .map_err(|err| format!("invalid base64 in minisign global signature: {err}"))?;
    if global_sig_bytes.len() != 64 {
        return Err(format!(
            "minisign global signature must be 64 bytes, got {}",
            global_sig_bytes.len()
        ));
    }

    Ok(())
}

/// エラー文言から URL クエリ／フラグメント・認証情報・過度な長さを除去して安全化する。
pub fn sanitize_error_message(raw: &str) -> String {
    let mut sanitized_tokens = Vec::new();
    for token in raw.split_whitespace() {
        if let Some(scheme_pos) = token.find("https://").or_else(|| token.find("http://")) {
            let prefix = &token[..scheme_pos];
            let candidate = &token[scheme_pos..];
            let trimmed_url = candidate.trim_end_matches(|c: char| {
                matches!(c, ')' | ']' | '}' | ',' | ';' | '"' | '\'' | '.')
            });
            let suffix = &candidate[trimmed_url.len()..];
            if let Ok(mut parsed) = Url::parse(trimmed_url) {
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                parsed.set_query(None);
                parsed.set_fragment(None);
                sanitized_tokens.push(format!("{prefix}{parsed}{suffix}"));
                continue;
            }
        }
        sanitized_tokens.push(token.to_owned());
    }

    let joined = sanitized_tokens.join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return "unexpected updater error".to_owned();
    }

    if trimmed.chars().count() <= MAX_SANITIZED_ERROR_CHARS {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(MAX_SANITIZED_ERROR_CHARS).collect();
        out.push('…');
        out
    }
}

/// ダウンロード進捗通知のスロットリング判定器。
///
/// 前回通知から `100ms` 以上経過、または進捗率が `1%` 以上増加、または強制通知（開始／完了）時に発火する。
#[derive(Debug)]
struct ProgressThrottle {
    last_emitted_at: Option<Instant>,
    last_percent: Option<u64>,
}

impl ProgressThrottle {
    fn new() -> Self {
        Self {
            last_emitted_at: None,
            last_percent: None,
        }
    }

    fn should_emit(
        &mut self,
        downloaded: u64,
        total: Option<u64>,
        now: Instant,
        force: bool,
    ) -> bool {
        let current_percent = total
            .filter(|&t| t > 0)
            .map(|t| downloaded.saturating_mul(100).saturating_div(t).min(100));

        let emit = if force || self.last_emitted_at.is_none() {
            true
        } else if let Some(last_at) = self.last_emitted_at
            && now.duration_since(last_at) >= PROGRESS_EMIT_INTERVAL
        {
            true
        } else if let (Some(curr), Some(prev)) = (current_percent, self.last_percent) {
            curr >= prev.saturating_add(1)
        } else {
            false
        };

        if emit {
            self.last_emitted_at = Some(now);
            self.last_percent = current_percent;
        }
        emit
    }
}

/// 更新確認フェッチの結果（本番 `Update` およびテスト用モック型の双方で共通利用する）。
#[doc(hidden)]
pub enum CheckFetchOutcome<U> {
    /// 検証済みの更新パッケージが検出された。
    Available {
        update: U,
        available_version: String,
        release_notes: Option<String>,
        pub_date: Option<String>,
    },
    /// 現行バージョンが最新である。
    UpToDate,
    /// ネットワーク障害・タイムアウト・パース失敗等の一時エラー。
    TransientError(String),
    /// URL や署名検証失敗などのセキュリティエラー。
    SecurityError(String),
}

struct UpdaterInner<U = Update> {
    snapshot: UpdaterStateSnapshot,
    pending_update: Option<U>,
}

/// Single-flight 制御とキャッシュ済み `Update` を管理するアップデータコーディネータ。
pub struct UpdaterCoordinator<U = Update> {
    brand: BrandConfig,
    op_lock: tokio::sync::Mutex<()>,
    inner: Mutex<UpdaterInner<U>>,
}

impl UpdaterCoordinator<Update> {
    /// `BrandConfig` のアップデータ設定を検証して初期状態を生成する。
    pub fn new(brand: BrandConfig) -> Self {
        Self::new_generic(brand)
    }
}

impl<U> UpdaterCoordinator<U> {
    fn new_generic(brand: BrandConfig) -> Self {
        let enabled = Self::resolve_validated_credentials(&brand).is_ok();
        let snapshot = UpdaterStateSnapshot {
            enabled,
            can_auto_install: can_auto_install(),
            status: if enabled {
                UpdaterPhase::Idle
            } else {
                UpdaterPhase::Disabled
            },
            current_version: manifest_version(),
            available_version: None,
            release_notes: None,
            pub_date: None,
            downloaded_bytes: 0,
            total_bytes: None,
            error_message: None,
            checked_at_epoch_ms: None,
        };

        Self {
            brand,
            op_lock: tokio::sync::Mutex::new(()),
            inner: Mutex::new(UpdaterInner {
                snapshot,
                pending_update: None,
            }),
        }
    }

    /// テスト用ストレージ型 `U` でコーディネータを生成する。
    #[doc(hidden)]
    pub fn new_with_mock_storage(brand: BrandConfig) -> Self {
        Self::new_generic(brand)
    }

    /// 現在のスナップショットを即時返却する。
    pub fn snapshot(&self) -> UpdaterStateSnapshot {
        self.inner
            .lock()
            .expect("updater mutex poisoned")
            .snapshot
            .clone()
    }

    /// テスト用に現在保持中の `pending_update` を複製取得する。
    #[doc(hidden)]
    pub fn pending_update_snapshot(&self) -> Option<U>
    where
        U: Clone,
    {
        self.inner
            .lock()
            .expect("updater mutex poisoned")
            .pending_update
            .clone()
    }

    /// テスト用に現在の状態フェーズを直接設定する（進行中フェーズの排他検証用）。
    #[doc(hidden)]
    pub fn set_phase_for_test(&self, phase: UpdaterPhase) {
        let mut inner = self.inner.lock().expect("updater mutex poisoned");
        inner.snapshot.status = phase;
    }

    fn resolve_validated_credentials(brand: &BrandConfig) -> Result<(String, Url), String> {
        let (pubkey, endpoint_str) = brand
            .updater_credentials()
            .ok_or_else(|| "updater is not configured".to_owned())?;
        validate_minisign_pubkey(pubkey)?;
        let endpoint_url = Url::parse(endpoint_str)
            .map_err(|err| format!("invalid updater endpoint URL: {err}"))?;
        validate_https_public_url(&endpoint_url, false)?;
        Ok((pubkey.to_owned(), endpoint_url))
    }

    fn mutate_snapshot<F>(&self, mutate: F) -> UpdaterStateSnapshot
    where
        F: FnOnce(&mut UpdaterInner<U>),
    {
        let mut inner = self.inner.lock().expect("updater mutex poisoned");
        mutate(&mut inner);
        inner.snapshot.clone()
    }

    fn update_and_emit<F>(&self, app: &AppHandle, mutate: F) -> UpdaterStateSnapshot
    where
        F: FnOnce(&mut UpdaterInner<U>),
    {
        let snapshot = self.mutate_snapshot(mutate);
        emit_updater_state(app, &snapshot);
        snapshot
    }

    fn set_error_snapshot(&self, raw_err: &str) -> UpdaterStateSnapshot {
        let safe = sanitize_error_message(raw_err);
        self.mutate_snapshot(|inner| {
            inner.snapshot.status = UpdaterPhase::Error;
            inner.snapshot.error_message = Some(safe);
            inner.snapshot.checked_at_epoch_ms = Some(current_epoch_ms());
        })
    }

    fn set_error_and_emit(&self, app: &AppHandle, raw_err: &str) -> UpdaterStateSnapshot {
        let snapshot = self.set_error_snapshot(raw_err);
        emit_updater_state(app, &snapshot);
        snapshot
    }

    fn set_security_error_and_emit(&self, app: &AppHandle, raw_err: &str) -> UpdaterStateSnapshot {
        let safe = sanitize_error_message(raw_err);
        self.update_and_emit(app, |inner| {
            inner.pending_update = None;
            inner.snapshot.status = UpdaterPhase::Error;
            inner.snapshot.error_message = Some(safe);
            inner.snapshot.checked_at_epoch_ms = Some(current_epoch_ms());
        })
    }

    async fn acquire_op_lock_for_check(
        &self,
        silent: bool,
    ) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if silent {
            self.op_lock.try_lock().ok()
        } else {
            Some(self.op_lock.lock().await)
        }
    }

    /// 任意のフェッチャと通知コールバックを用いて更新確認を実行する（Single-flight、テスト兼用）。
    #[doc(hidden)]
    pub async fn check_with_fetcher<F, Fut, Emit>(
        &self,
        silent: bool,
        fetcher: F,
        emit_state: Emit,
    ) -> UpdaterStateSnapshot
    where
        F: FnOnce(String, Url) -> Fut,
        Fut: std::future::Future<Output = CheckFetchOutcome<U>>,
        Emit: FnMut(&UpdaterStateSnapshot),
    {
        let Some(_guard) = self.acquire_op_lock_for_check(silent).await else {
            return self.snapshot();
        };
        self.check_locked_with_fetcher(silent, fetcher, emit_state)
            .await
    }

    async fn check_locked_with_fetcher<F, Fut, Emit>(
        &self,
        silent: bool,
        fetcher: F,
        mut emit_state: Emit,
    ) -> UpdaterStateSnapshot
    where
        F: FnOnce(String, Url) -> Fut,
        Fut: std::future::Future<Output = CheckFetchOutcome<U>>,
        Emit: FnMut(&UpdaterStateSnapshot),
    {
        let current = self.snapshot();
        if current.status.is_busy_install_flow()
            || !current.enabled
            || (silent && current.status == UpdaterPhase::Checking)
        {
            return current;
        }

        let (pubkey, endpoint_url) = match Self::resolve_validated_credentials(&self.brand) {
            Ok(creds) => creds,
            Err(_) => {
                let disabled_snap = self.mutate_snapshot(|inner| {
                    inner.snapshot.enabled = false;
                    inner.snapshot.status = UpdaterPhase::Disabled;
                    inner.pending_update = None;
                });
                emit_state(&disabled_snap);
                return disabled_snap;
            }
        };

        // サイレント確認時は通信開始で Checking へ遷移せず（既存 Available のチラつきと
        // 通信失敗時の状態破壊を根本防止）、成功時のみ確定更新する。
        if !silent {
            let checking_snap = self.mutate_snapshot(|inner| {
                inner.snapshot.status = UpdaterPhase::Checking;
                inner.snapshot.error_message = None;
            });
            emit_state(&checking_snap);
        }

        match fetcher(pubkey, endpoint_url).await {
            CheckFetchOutcome::Available {
                update,
                available_version,
                release_notes,
                pub_date,
            } => {
                let snapshot = self.mutate_snapshot(|inner| {
                    inner.pending_update = Some(update);
                    inner.snapshot.status = UpdaterPhase::Available;
                    inner.snapshot.available_version = Some(available_version);
                    inner.snapshot.release_notes = release_notes;
                    inner.snapshot.pub_date = pub_date;
                    inner.snapshot.downloaded_bytes = 0;
                    inner.snapshot.total_bytes = None;
                    inner.snapshot.error_message = None;
                    inner.snapshot.checked_at_epoch_ms = Some(current_epoch_ms());
                });
                emit_state(&snapshot);
                snapshot
            }
            CheckFetchOutcome::UpToDate => {
                let snapshot = self.mutate_snapshot(|inner| {
                    inner.pending_update = None;
                    inner.snapshot.status = UpdaterPhase::UpToDate;
                    inner.snapshot.available_version = None;
                    inner.snapshot.release_notes = None;
                    inner.snapshot.pub_date = None;
                    inner.snapshot.downloaded_bytes = 0;
                    inner.snapshot.total_bytes = None;
                    inner.snapshot.error_message = None;
                    inner.snapshot.checked_at_epoch_ms = Some(current_epoch_ms());
                });
                emit_state(&snapshot);
                snapshot
            }
            CheckFetchOutcome::TransientError(raw_err) => {
                if silent {
                    // サイレント確認失敗時は Error へ遷移させず、既存状態（Available + pending_update
                    // または Idle / UpToDate）をそのまま保持する。
                    return self.snapshot();
                }
                let snapshot = self.set_error_snapshot(&raw_err);
                emit_state(&snapshot);
                snapshot
            }
            CheckFetchOutcome::SecurityError(raw_err) => {
                if silent {
                    // サイレント確認時の検証失敗でも不正更新は採用せず、既存状態を破壊しない。
                    return self.snapshot();
                }
                let safe = sanitize_error_message(&raw_err);
                let snapshot = self.mutate_snapshot(|inner| {
                    inner.pending_update = None;
                    inner.snapshot.status = UpdaterPhase::Error;
                    inner.snapshot.error_message = Some(safe);
                    inner.snapshot.checked_at_epoch_ms = Some(current_epoch_ms());
                });
                emit_state(&snapshot);
                snapshot
            }
        }
    }
}

impl UpdaterCoordinator<Update> {
    /// 更新確認を実行する（手動モード・Single-flight）。
    pub async fn check(&self, app: &AppHandle) -> UpdaterStateSnapshot {
        self.check_with_mode(app, false).await
    }

    /// モード指定で更新確認を実行する（Single-flight）。
    ///
    /// `silent == true` の場合はバックグラウンド自動確認モードとして動作し、
    /// 別の確認・インストール処理が実行中、または進行中フェーズでは待機せず通信をスキップする。
    /// 通信失敗時にも `UpdaterPhase::Error` へ遷移させず
    /// 既存の `Available`・`pending_update`・`Idle`・`UpToDate` 状態を破壊せず維持する。
    pub async fn check_with_mode(&self, app: &AppHandle, silent: bool) -> UpdaterStateSnapshot {
        let Some(_guard) = self.acquire_op_lock_for_check(silent).await else {
            return self.snapshot();
        };
        self.check_locked(app, silent).await
    }

    async fn check_locked(&self, app: &AppHandle, silent: bool) -> UpdaterStateSnapshot {
        self.check_locked_with_fetcher(
            silent,
            |pubkey, endpoint_url| async move {
                // 初期 URL・download_url は validate_https_public_url で公開 HTTPS のみ許可し、
                // リダイレクト先にも https_only(true) および SSRF 防止リダイレクトポリシーを適用する。
                let updater = match app
                    .updater_builder()
                    .pubkey(pubkey.clone())
                    .endpoints(vec![endpoint_url])
                    .and_then(|builder| {
                        builder
                            .timeout(CHECK_TIMEOUT)
                            .configure_client(|client| {
                                client
                                    .https_only(true)
                                    .redirect(build_updater_redirect_policy())
                            })
                            .build()
                    }) {
                    Ok(updater) => updater,
                    Err(err) => {
                        return CheckFetchOutcome::TransientError(format!(
                            "failed to initialize updater: {err}"
                        ));
                    }
                };

                match updater.check().await {
                    Ok(Some(raw_update)) => {
                        if let Err(err) = validate_https_public_url(&raw_update.download_url, false)
                        {
                            return CheckFetchOutcome::SecurityError(format!(
                                "rejected insecure update download URL: {err}"
                            ));
                        }

                        if let Err(err) = validate_minisign_signature(
                            &pubkey,
                            &raw_update.signature,
                            &raw_update.version,
                        ) {
                            return CheckFetchOutcome::SecurityError(format!(
                                "rejected invalid update signature metadata: {err}"
                            ));
                        }

                        // restore_update を経由することで require_signed_version = true を強制有効化する。
                        let mut verified_update =
                            match updater.restore_update(raw_update.raw_json.clone()) {
                                Ok(Some(restored)) => restored,
                                Ok(None) => return CheckFetchOutcome::UpToDate,
                                Err(err) => {
                                    return CheckFetchOutcome::TransientError(format!(
                                        "failed to prepare verified update: {err}"
                                    ));
                                }
                            };
                        verified_update.timeout = Some(DOWNLOAD_TIMEOUT);

                        let available_version = verified_update.version.clone();
                        let release_notes = verified_update.body.clone();
                        let pub_date = verified_update
                            .raw_json
                            .get("pub_date")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned)
                            .or_else(|| verified_update.date.map(|d| d.to_string()));

                        CheckFetchOutcome::Available {
                            update: verified_update,
                            available_version,
                            release_notes,
                            pub_date,
                        }
                    }
                    Ok(None) => CheckFetchOutcome::UpToDate,
                    Err(err) => {
                        CheckFetchOutcome::TransientError(format!("update check failed: {err}"))
                    }
                }
            },
            |snap| emit_updater_state(app, snap),
        )
        .await
    }

    /// ダウンロード・Ed25519 署名検証・稼働中 `nexumd` 停止・インストール・再起動を一貫実行する。
    pub async fn download_and_install(
        &self,
        app: &AppHandle,
        runtime_state: &AppRuntimeState,
    ) -> Result<UpdaterStateSnapshot, String> {
        let _guard = self.op_lock.lock().await;

        let current = self.snapshot();
        if !current.enabled {
            return Err("updater is disabled".to_owned());
        }
        if !current.can_auto_install {
            return Err("automatic installation is not supported for this bundle type".to_owned());
        }
        if current.status.is_busy_install_flow() {
            return Ok(current);
        }

        let maybe_update = {
            let inner = self.inner.lock().expect("updater mutex poisoned");
            inner.pending_update.clone()
        };

        let update = match maybe_update {
            Some(u) => u,
            None => {
                let checked = self.check_locked(app, false).await;
                let fetched = {
                    let inner = self.inner.lock().expect("updater mutex poisoned");
                    inner.pending_update.clone()
                };
                match fetched {
                    Some(u) => u,
                    None => return Ok(checked),
                }
            }
        };

        if let Err(err) = validate_https_public_url(&update.download_url, false) {
            return Ok(self.set_security_error_and_emit(
                app,
                &format!("rejected insecure update download URL: {err}"),
            ));
        }

        // Step 1: ダウンロード開始通知
        self.update_and_emit(app, |inner| {
            inner.snapshot.status = UpdaterPhase::Downloading;
            inner.snapshot.downloaded_bytes = 0;
            inner.snapshot.total_bytes = None;
            inner.snapshot.error_message = None;
        });

        let downloaded_bytes = AtomicU64::new(0);
        let mut throttle = ProgressThrottle::new();
        let app_for_progress = app.clone();
        let app_for_finish = app.clone();

        // Step 1 & 2: ダウンロード + minisign-verify による Ed25519 署名＆バージョン検証
        let download_result = tokio::time::timeout(
            DOWNLOAD_TIMEOUT,
            update.download(
                |chunk_len, content_length| {
                    let current_downloaded = downloaded_bytes
                        .fetch_add(chunk_len as u64, Ordering::Relaxed)
                        .saturating_add(chunk_len as u64);
                    let now = Instant::now();
                    if throttle.should_emit(current_downloaded, content_length, now, false) {
                        self.update_and_emit(&app_for_progress, |inner| {
                            inner.snapshot.status = UpdaterPhase::Downloading;
                            inner.snapshot.downloaded_bytes = current_downloaded;
                            inner.snapshot.total_bytes = content_length;
                        });
                    }
                },
                || {
                    let final_downloaded = downloaded_bytes.load(Ordering::Relaxed);
                    self.update_and_emit(&app_for_finish, |inner| {
                        inner.snapshot.status = UpdaterPhase::Verifying;
                        inner.snapshot.downloaded_bytes = final_downloaded;
                    });
                },
            ),
        )
        .await;

        let package_bytes = match download_result {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                // 署名検証失敗やネットワーク失敗時は nexumd に一切触れず Error へ遷移する。
                return Ok(self.set_error_and_emit(
                    app,
                    &format!("update download or verification failed: {err}"),
                ));
            }
            Err(_) => {
                return Ok(
                    self.set_error_and_emit(app, "update download timed out after 300 seconds")
                );
            }
        };

        // Step 3 & 4: ワーカー保護モード（preserve_workers=true）で旧 nexumd を停止し、
        // インストール実行および失敗／UAC キャンセル時のロールバック復旧を行う。
        let snapshot = self
            .execute_install_with_daemon_handoff(
                runtime_state,
                DAEMON_SHUTDOWN_TIMEOUT,
                |snap| emit_updater_state(app, snap),
                move || {
                    update
                        .install(&package_bytes)
                        .map_err(|err| err.to_string())
                },
                || app.restart(),
                || Self::spawn_daemon_recovery(app),
            )
            .await;

        Ok(snapshot)
    }

    /// Step 3〜4（稼働中ワーカーを保護した `nexumd` 停止・インストール実行・失敗時ロールバック復旧）を実行する。
    ///
    /// 稼働中の全エージェント・PTY ワーカーを生かしたままインストール先のファイルロックのみを解放し、
    /// インストール失敗や Windows UAC キャンセル時は常駐状態を戻した上で旧/新 `nexumd` 再起動コールバックを呼び出す。
    ///
    /// # 前提条件
    /// 呼び出し元（通常は `download_and_install`）が事前に `self.op_lock` を保持していることを前提とする。
    /// 結合テストからの直接検証用に公開しているが、外部からの通常呼び出しは想定しない。
    #[doc(hidden)]
    pub async fn execute_install_with_daemon_handoff<Emit, Install, Restart, Recover>(
        &self,
        runtime_state: &AppRuntimeState,
        shutdown_timeout: Duration,
        mut emit_state: Emit,
        install_fn: Install,
        on_restart: Restart,
        on_recovery: Recover,
    ) -> UpdaterStateSnapshot
    where
        Emit: FnMut(&UpdaterStateSnapshot),
        Install: FnOnce() -> Result<(), String> + Send + 'static,
        Restart: FnOnce(),
        Recover: FnOnce(),
    {
        // Step 3: bootstrap_op_lock 保持下で稼働中 nexumd をワーカー保護停止（preserve_workers=true）しキャッシュをクリアする。
        let bootstrap_guard = runtime_state.lock_bootstrap_op().await;
        let shutting_down_snap = self.mutate_snapshot(|inner| {
            inner.snapshot.status = UpdaterPhase::ShuttingDownDaemon;
            inner.snapshot.error_message = None;
        });
        emit_state(&shutting_down_snap);

        let fallback_bootstrap = runtime_state.bootstrap_snapshot();
        if let Err(err) = daemon::stop_running_daemon_and_wait(
            runtime_state.data_dir(),
            fallback_bootstrap.as_ref(),
            true,
            shutdown_timeout,
        )
        .await
        {
            runtime_state.clear_cached_bootstrap();
            runtime_state.cancel_explicit_exit();
            let error_snap = self.set_error_snapshot(&format!(
                "failed to stop running daemon before install: {err}"
            ));
            emit_state(&error_snap);
            drop(bootstrap_guard);
            on_recovery();
            return error_snap;
        }
        runtime_state.clear_cached_bootstrap();

        // Step 4: Installing 通知・常駐ガード解除・非同期ランタイム非ブロックで install 実行。
        let installing_snap = self.mutate_snapshot(|inner| {
            inner.snapshot.status = UpdaterPhase::Installing;
        });
        emit_state(&installing_snap);
        runtime_state.request_explicit_exit();

        let install_result = tokio::task::spawn_blocking(install_fn).await;

        match install_result {
            Ok(Ok(())) => {
                let restarting_snap = self.mutate_snapshot(|inner| {
                    inner.pending_update = None;
                    inner.snapshot.status = UpdaterPhase::Restarting;
                });
                emit_state(&restarting_snap);
                drop(bootstrap_guard);
                on_restart();
                restarting_snap
            }
            Ok(Err(err)) => {
                runtime_state.cancel_explicit_exit();
                let snapshot = self.set_error_snapshot(&format!(
                    "update installation failed or was cancelled: {err}"
                ));
                emit_state(&snapshot);
                drop(bootstrap_guard);
                on_recovery();
                snapshot
            }
            Err(join_err) => {
                runtime_state.cancel_explicit_exit();
                let snapshot = self.set_error_snapshot(&format!(
                    "update installation task failed unexpectedly: {join_err}"
                ));
                emit_state(&snapshot);
                drop(bootstrap_guard);
                on_recovery();
                snapshot
            }
        }
    }

    /// インストール失敗／キャンセル後に `nexumd` を自動再起動してセッションを復旧する。
    fn spawn_daemon_recovery(app: &AppHandle) {
        let app_recover = app.clone();
        tauri::async_runtime::spawn(async move {
            let state = app_recover.state::<AppRuntimeState>();
            if let Err(err) = state.get_or_refresh_bootstrap(true).await {
                eprintln!("failed to recover daemon after aborted update: {err}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_throttle_triggers_on_start_percent_and_interval() {
        let mut throttle = ProgressThrottle::new();
        let t0 = Instant::now();

        // 初回は必ず通知する
        assert!(throttle.should_emit(10, Some(1000), t0, false));
        // 50ms 後・進捗率 1% 未満増加は抑止する
        assert!(!throttle.should_emit(15, Some(1000), t0 + Duration::from_millis(50), false));
        // 進捗率が 1% 以上増加すれば 100ms 未満でも通知する
        assert!(throttle.should_emit(20, Some(1000), t0 + Duration::from_millis(60), false));
        // 進捗率変化なしでも 100ms 以上経過すれば通知する
        assert!(throttle.should_emit(20, Some(1000), t0 + Duration::from_millis(165), false));
        // force = true なら即時通知する
        assert!(throttle.should_emit(20, Some(1000), t0 + Duration::from_millis(170), true));
    }

    #[test]
    fn sanitize_error_message_strips_url_queries_and_credentials() {
        let raw = "request failed for https://user:secret@example.com/dl/app.exe?token=abc123#frag\nwith details";
        let sanitized = sanitize_error_message(raw);
        assert!(sanitized.contains("https://example.com/dl/app.exe"));
        assert!(!sanitized.contains("user"));
        assert!(!sanitized.contains("secret"));
        assert!(!sanitized.contains("token=abc123"));
        assert!(!sanitized.contains("#frag"));
        assert!(!sanitized.contains('\n'));
    }

    #[test]
    fn can_auto_install_for_bundle_rejects_portable_none() {
        assert!(!can_auto_install_for_bundle(None));

        #[cfg(target_os = "windows")]
        {
            assert!(can_auto_install_for_bundle(Some(BundleType::Nsis)));
            assert!(can_auto_install_for_bundle(Some(BundleType::Msi)));
            assert!(!can_auto_install_for_bundle(Some(BundleType::App)));
        }

        #[cfg(target_os = "macos")]
        {
            assert!(can_auto_install_for_bundle(Some(BundleType::App)));
            assert!(!can_auto_install_for_bundle(Some(BundleType::Nsis)));
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert!(can_auto_install_for_bundle(Some(BundleType::Deb)));
            assert!(can_auto_install_for_bundle(Some(BundleType::Rpm)));
            assert!(can_auto_install_for_bundle(Some(BundleType::AppImage)));
            assert!(!can_auto_install_for_bundle(Some(BundleType::Nsis)));
        }
    }

    #[test]
    fn redirect_target_validation_allows_public_https_and_blocks_ssrf_or_excess_hops() {
        let public_url =
            Url::parse("https://objects.githubusercontent.com/release/nexum.exe").expect("url");
        assert!(validate_updater_redirect_target(&public_url, 0).is_ok());
        assert!(
            validate_updater_redirect_target(&public_url, MAX_UPDATER_REDIRECT_HOPS - 1).is_ok()
        );

        let too_many_err = validate_updater_redirect_target(&public_url, MAX_UPDATER_REDIRECT_HOPS)
            .expect_err("must reject when hop limit is reached");
        assert!(too_many_err.contains("too many redirects"));

        let blocked_targets = [
            "https://127.0.0.1/metadata",
            "https://localhost/metadata",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/internal",
            "https://[::1]/internal",
            "https://user:pass@example.com/nexum.exe",
            "http://objects.githubusercontent.com/release/nexum.exe",
        ];
        for raw in blocked_targets {
            let target = Url::parse(raw).expect("valid url");
            assert!(
                validate_updater_redirect_target(&target, 0).is_err(),
                "redirect target must be rejected: {raw}"
            );
        }
    }

    #[tokio::test]
    async fn updater_redirect_policy_blocks_unsafe_http_redirects_in_reqwest_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let blocked_locations = [
            "https://127.0.0.1:443/internal",
            "https://localhost/internal",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/internal",
            "https://[::1]/internal",
            "https://user:pass@example.com/pkg",
            "http://example.com/pkg",
        ];

        let client = reqwest::Client::builder()
            .redirect(build_updater_redirect_policy())
            .build()
            .expect("build reqwest client");

        for location in blocked_locations {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind redirect test server");
            let addr = listener.local_addr().expect("local addr");
            let loc = location.to_owned();

            let server = tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            });

            let err = client
                .get(format!("http://{addr}/latest.json"))
                .send()
                .await
                .expect_err("unsafe redirect must be rejected by redirect policy");
            server.await.expect("server task finished");
            assert!(
                err.is_redirect(),
                "expected redirect error for {location}, got: {err}"
            );
        }
    }

    fn enabled_test_brand() -> BrandConfig {
        // テスト専用の使い捨て Minisign 公開鍵（desktop_tests.rs と同一ベクタ）
        const TEST_PUBKEY_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEE0OUVGN\
Dc0NkZBNkU2RDcKUl\
dUWDVxWnZkUFNlcERHV2cyYno4bjZBclFuQk13Z1FLMWdlVm9zb3JjYkx6Y3VuRCtLSitjWWU=";
        BrandConfig {
            app_name: "TestApp".to_owned(),
            cli_name: "testapp".to_owned(),
            daemon_name: "testappd".to_owned(),
            bundle_identifier: "com.example.testapp".to_owned(),
            repo_url: "https://example.com/testapp".to_owned(),
            data_dir_name: "testapp".to_owned(),
            default_daemon_port: 47820,
            updater_pubkey: Some(TEST_PUBKEY_B64.to_owned()),
            updater_endpoint: Some(
                "https://example.com/releases/latest/download/latest.json".to_owned(),
            ),
        }
    }

    #[tokio::test]
    async fn silent_check_available_populates_snapshot_and_pending_without_checking_flicker() {
        let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_test_brand());
        assert_eq!(coord.snapshot().status, UpdaterPhase::Idle);

        let mut emitted = Vec::new();
        let snap = coord
            .check_with_fetcher(
                true,
                |_pubkey, _url| async {
                    CheckFetchOutcome::Available {
                        update: "verified-pkg-v1.4.0".to_owned(),
                        available_version: "1.4.0".to_owned(),
                        release_notes: Some("Release 1.4".to_owned()),
                        pub_date: Some("2026-06-01T00:00:00Z".to_owned()),
                    }
                },
                |s| emitted.push(s.status),
            )
            .await;

        assert_eq!(emitted, vec![UpdaterPhase::Available]);
        assert_eq!(snap.status, UpdaterPhase::Available);
        assert_eq!(snap.available_version.as_deref(), Some("1.4.0"));
        assert_eq!(snap.release_notes.as_deref(), Some("Release 1.4"));
        assert_eq!(snap.pub_date.as_deref(), Some("2026-06-01T00:00:00Z"));
        assert!(snap.error_message.is_none());
        assert!(snap.checked_at_epoch_ms.is_some());
        assert_eq!(
            coord.pending_update_snapshot().as_deref(),
            Some("verified-pkg-v1.4.0")
        );
    }

    #[tokio::test]
    async fn silent_check_failure_from_idle_keeps_idle_without_error_transition() {
        let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_test_brand());
        let mut emitted = Vec::new();

        let snap = coord
            .check_with_fetcher(
                true,
                |_pubkey, _url| async {
                    CheckFetchOutcome::TransientError("network unreachable: timeout".to_owned())
                },
                |s| emitted.push(s.status),
            )
            .await;

        assert!(emitted.is_empty(), "silent failure must not emit events");
        assert_eq!(snap.status, UpdaterPhase::Idle);
        assert!(snap.error_message.is_none());
        assert!(coord.pending_update_snapshot().is_none());
    }

    #[tokio::test]
    async fn silent_check_failure_preserves_cached_available_and_pending_update() {
        let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_test_brand());

        // 1. 先に Available + pending_update をキャッシュする
        let initial = coord
            .check_with_fetcher(
                true,
                |_pubkey, _url| async {
                    CheckFetchOutcome::Available {
                        update: "cached-pkg-v1.4.0".to_owned(),
                        available_version: "1.4.0".to_owned(),
                        release_notes: Some("Cached notes".to_owned()),
                        pub_date: Some("2026-06-01T00:00:00Z".to_owned()),
                    }
                },
                |_s| {},
            )
            .await;
        assert_eq!(initial.status, UpdaterPhase::Available);
        assert_eq!(
            coord.pending_update_snapshot().as_deref(),
            Some("cached-pkg-v1.4.0")
        );

        // 2. ネットワーク障害によるサイレント再確認失敗でもキャッシュと状態が一切破壊されない
        let mut emitted = Vec::new();
        let after_transient = coord
            .check_with_fetcher(
                true,
                |_pubkey, _url| async {
                    CheckFetchOutcome::TransientError("HTTP 503 Service Unavailable".to_owned())
                },
                |s| emitted.push(s.status),
            )
            .await;

        assert!(emitted.is_empty());
        assert_eq!(after_transient, initial);
        assert_eq!(
            coord.pending_update_snapshot().as_deref(),
            Some("cached-pkg-v1.4.0")
        );

        // 3. セキュリティ検証失敗でも不正更新は採用せず既存キャッシュを保護する
        let after_security = coord
            .check_with_fetcher(
                true,
                |_pubkey, _url| async {
                    CheckFetchOutcome::SecurityError("invalid signature".to_owned())
                },
                |s| emitted.push(s.status),
            )
            .await;

        assert!(emitted.is_empty());
        assert_eq!(after_security, initial);
        assert_eq!(
            coord.pending_update_snapshot().as_deref(),
            Some("cached-pkg-v1.4.0")
        );
    }

    #[tokio::test]
    async fn silent_check_skips_network_while_busy_phases_are_active() {
        use std::sync::atomic::AtomicUsize;

        let busy_phases = [
            UpdaterPhase::Checking,
            UpdaterPhase::Downloading,
            UpdaterPhase::Verifying,
            UpdaterPhase::ShuttingDownDaemon,
            UpdaterPhase::Installing,
            UpdaterPhase::Restarting,
        ];

        for phase in busy_phases {
            let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_test_brand());
            coord.set_phase_for_test(phase);

            let fetch_calls = AtomicUsize::new(0);
            let mut emitted = Vec::new();
            let snap = coord
                .check_with_fetcher(
                    true,
                    |_pubkey, _url| {
                        fetch_calls.fetch_add(1, Ordering::SeqCst);
                        async { CheckFetchOutcome::UpToDate }
                    },
                    |s| emitted.push(s.status),
                )
                .await;

            assert_eq!(
                fetch_calls.load(Ordering::SeqCst),
                0,
                "silent check must skip network during {phase:?}"
            );
            assert!(emitted.is_empty());
            assert_eq!(snap.status, phase);
        }
    }

    #[tokio::test]
    async fn manual_check_failure_transitions_to_error_as_before() {
        let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_test_brand());
        let mut emitted = Vec::new();

        let snap = coord
            .check_with_fetcher(
                false,
                |_pubkey, _url| async {
                    CheckFetchOutcome::TransientError(
                        "request failed for https://user:secret@example.com/latest.json?tok=1"
                            .to_owned(),
                    )
                },
                |s| emitted.push(s.status),
            )
            .await;

        assert_eq!(emitted, vec![UpdaterPhase::Checking, UpdaterPhase::Error]);
        assert_eq!(snap.status, UpdaterPhase::Error);
        let err_msg = snap.error_message.as_deref().expect("error message set");
        assert!(err_msg.contains("https://example.com/latest.json"));
        assert!(!err_msg.contains("secret"));
        assert!(!err_msg.contains("tok=1"));
        assert!(snap.checked_at_epoch_ms.is_some());
    }
}

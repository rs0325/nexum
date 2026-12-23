//! Loopback / Remote Passkey 二層認証・トークン定数時間比較・安全なファイル保存。

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
use axum::http::{HeaderMap, Method, StatusCode};
use nexum_contracts::{ErrorCode, RemoteAuthMode};
use nexum_core::id::unix_time_ms;
use tokio::sync::watch;

use crate::remote_auth::{self, RemoteSessionRegistry};
use crate::{AppState, is_allowed_origin};

/// 認証済みリクエストの認可コンテキスト。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthContext {
    /// ローカルループバック専用 `daemon.token` 認証（全操作許可）。
    Loopback,
    /// リモート Passkey (`__Host-nexum_session` Cookie) 認証。
    RemotePasskey {
        device_id: String,
        remote_session_id: String,
    },
}

impl AuthContext {
    /// 共有契約の `RemoteAuthMode` へ変換する。
    pub fn auth_mode(&self) -> RemoteAuthMode {
        match self {
            Self::Loopback => RemoteAuthMode::LoopbackToken,
            Self::RemotePasskey { .. } => RemoteAuthMode::RemotePasskey,
        }
    }

    /// リモート Passkey 認証時の端末 ID を返す。
    pub fn device_id(&self) -> Option<&str> {
        match self {
            Self::Loopback => None,
            Self::RemotePasskey { device_id, .. } => Some(device_id.as_str()),
        }
    }
}

/// HTTP 認証拒否結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRejection {
    Unauthorized(String),
    Forbidden(String),
    Internal(String),
}

impl AuthRejection {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::Unauthorized(_) => ErrorCode::Unauthorized,
            Self::Forbidden(_) => ErrorCode::ForbiddenOrigin,
            Self::Internal(_) => ErrorCode::InternalError,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Unauthorized(m) | Self::Forbidden(m) | Self::Internal(m) => m.as_str(),
        }
    }
}

/// WebSocket 接続終了時に必ず `RemoteSessionRegistry::unregister_session` を呼ぶ RAII ガード。
pub struct RemoteSessionGuard {
    registry: RemoteSessionRegistry,
    remote_session_id: String,
}

impl RemoteSessionGuard {
    pub fn new(registry: RemoteSessionRegistry, remote_session_id: String) -> Self {
        Self {
            registry,
            remote_session_id,
        }
    }
}

impl Drop for RemoteSessionGuard {
    fn drop(&mut self) {
        let _ = self.registry.unregister_session(&self.remote_session_id);
    }
}

/// WebSocket Upgrade 用の認証結果。
pub enum WsAuthContext {
    Loopback,
    RemotePasskey {
        guard: RemoteSessionGuard,
        revoke_rx: watch::Receiver<bool>,
    },
}

/// ピア IP がループバック（IPv4-mapped IPv6 を含む）かを判定する。
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// 純ローカル接続（`daemon.token` Bearer 認証を許可する最小境界）かを厳密判定する。
///
/// 1. ピア IP がループバックであること
/// 2. プロキシ転送ヘッダ（`X-Forwarded-*` / `Forwarded` / `Tailscale-*` 等）が一切無いこと
/// 3. `Origin` ヘッダが存在する場合は単一かつローカル許可オリジン（`is_allowed_origin`）であること
pub fn is_pure_loopback_request(peer_addr: Option<SocketAddr>, headers: &HeaderMap) -> bool {
    let Some(addr) = peer_addr else {
        return false;
    };
    if !is_loopback_ip(addr.ip()) {
        return false;
    }
    if remote_auth::has_proxy_forwarding_headers(headers) {
        return false;
    }

    let mut origins = headers.get_all(ORIGIN).iter();
    if let Some(first) = origins.next() {
        if origins.next().is_some() {
            return false;
        }
        if !first.to_str().is_ok_and(is_allowed_origin) {
            return false;
        }
    }

    true
}

fn single_trimmed_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut iter = headers.get_all(name).iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    let s = first.to_str().ok()?.trim();
    if s.is_empty() { None } else { Some(s) }
}

/// リバースプロキシ（`X-Forwarded-Proto: https` + `X-Forwarded-Host` / `Host`）から
/// 有効な `https://` 非 IP・非 localhost RP Origin を解決する。
pub fn resolve_proxy_https_origin(headers: &HeaderMap) -> Option<String> {
    let proto = single_trimmed_header(headers, "x-forwarded-proto")?;
    if !proto.eq_ignore_ascii_case("https") {
        return None;
    }

    let host = single_trimmed_header(headers, "x-forwarded-host").or_else(|| {
        let mut iter = headers.get_all(HOST).iter();
        let first = iter.next()?;
        if iter.next().is_some() {
            return None;
        }
        let s = first.to_str().ok()?.trim();
        if s.is_empty() { None } else { Some(s) }
    })?;

    if host.contains(',') || host.contains(char::is_whitespace) {
        return None;
    }

    let candidate = format!("https://{host}");
    let normalized = remote_auth::validate_rp_origin(&candidate).ok()?;
    if normalized.rp_id == "localhost" || normalized.rp_id.ends_with(".localhost") {
        return None;
    }
    Some(normalized.origin)
}

/// CSRF 検証・ログイン RP 解決で使用する許可済み RP Origin 集合を構築する。
///
/// リクエストの `X-Forwarded-Host` / `Host` を反射許可せず、サーバー側の信頼済みソースのみから構築する:
/// 1. `DaemonOptions.allowed_remote_origins` / `--remote-origin` / `NEXUM_REMOTE_ORIGINS` / ペアリング開始済み RP Origin
/// 2. DB の完了済み `remote_pairing_tokens.rp_origin`（非 443 ポートの再起動後復元を含む）
/// 3. DB に登録済みの有効 `passkey_credentials.rp_id`（同一 `rp_id` に完了済みペアリング Origin が無い旧互換ケースのみ `https://<rp_id>` を補完）
pub async fn collect_allowed_remote_origins(state: &AppState) -> Vec<String> {
    let mut set = BTreeSet::new();
    let mut paired_rp_ids = HashSet::new();

    if let Ok(guard) = state.known_rp_origins.lock() {
        for origin in guard.iter() {
            set.insert(origin.clone());
        }
    }

    if let Ok(origins) = state.storage.list_completed_pairing_origins().await {
        for origin in origins {
            if let Ok(normalized) = remote_auth::validate_rp_origin(&origin) {
                paired_rp_ids.insert(normalized.rp_id);
                set.insert(normalized.origin);
            }
        }
    }

    if let Ok(creds) = state.storage.list_active_passkey_credentials(None).await {
        for cred in creds {
            let candidate = format!("https://{}", cred.rp_id);
            if let Ok(normalized) = remote_auth::validate_rp_origin(&candidate)
                && !paired_rp_ids.contains(&normalized.rp_id)
            {
                set.insert(normalized.origin);
            }
        }
    }

    set.into_iter().collect()
}

/// レート制限用のクライアント識別キー（ループバックピア経由時は転送ヘッダ右端、非ループバック時はピア IP）を抽出する。
pub fn extract_client_key(peer_addr: Option<SocketAddr>, headers: &HeaderMap) -> String {
    let Some(addr) = peer_addr else {
        return "unknown".to_owned();
    };
    if !is_loopback_ip(addr.ip()) {
        return addr.ip().to_string();
    }

    if let Some(xff) = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        && let Some(rightmost) = xff.split(',').rev().map(str::trim).find(|s| !s.is_empty())
    {
        return rightmost.to_owned();
    }
    if let Some(real_ip) = single_trimmed_header(headers, "x-real-ip") {
        return real_ip.to_owned();
    }
    addr.ip().to_string()
}

/// HTTP リクエスト（`POST /api/rpc` 等）に対して二層認証を実行する。
pub async fn authenticate_http_request(
    state: &AppState,
    peer_addr: Option<SocketAddr>,
    headers: &HeaderMap,
    method: &Method,
) -> Result<AuthContext, AuthRejection> {
    if is_pure_loopback_request(peer_addr, headers) {
        if verify_token(&state.token, extract_bearer_token(headers)) {
            return Ok(AuthContext::Loopback);
        }
        if remote_auth::extract_session_cookie(headers).is_none() {
            return Err(AuthRejection::Unauthorized(
                "missing or invalid bearer token".to_owned(),
            ));
        }
    }

    // リモート経路（または Cookie フォールバック）: daemon.token は無条件で無効化し CSRF + Cookie を強制する。
    // 1. 構造的 CSRF ヘッダ（Sec-Fetch-Site・重複 Origin・POST Content-Type）を最優先で検証する。
    if let Err(err) = remote_auth::validate_remote_csrf_headers(headers, method, false) {
        return Err(AuthRejection::Forbidden(err.to_string()));
    }

    let is_remote_transport = !peer_addr.is_some_and(|a| is_loopback_ip(a.ip()))
        || remote_auth::has_proxy_forwarding_headers(headers);
    let has_cookie = remote_auth::extract_session_cookie(headers).is_some();
    let allowed_origins = collect_allowed_remote_origins(state).await;

    // 2. Cookie あり・サーバー側 allowed_origins 非空・または直接ループバック上の不許可 Origin 時は
    //    サーバー側 allowed_origins との厳密一致を強制する（リクエストヘッダ反射許可なし）。
    if has_cookie || !allowed_origins.is_empty() || !is_remote_transport {
        if let Err(err) =
            remote_auth::validate_remote_csrf(headers, method, &allowed_origins, false)
        {
            return Err(AuthRejection::Forbidden(err.to_string()));
        }
    } else {
        // 3. リモート経路かつ Cookie なし & allowed_origins 空（初回未ペアリング状態）は認証を通さず 401 を返す。
        return Err(AuthRejection::Unauthorized(
            "missing or invalid remote session".to_owned(),
        ));
    }

    match state
        .remote_auth
        .validate_session_from_headers(&state.storage, headers, unix_time_ms())
        .await
    {
        Ok(Some(session)) => Ok(AuthContext::RemotePasskey {
            device_id: session.device_id,
            remote_session_id: session.remote_session_id,
        }),
        Ok(None) => Err(AuthRejection::Unauthorized(
            "missing or invalid remote session".to_owned(),
        )),
        Err(err) => Err(AuthRejection::Internal(err.to_string())),
    }
}

/// WebSocket Upgrade（`/ws`, `/ws/pty/{pty_id}`）に対して二層認証を実行する。
pub async fn authenticate_ws_upgrade(
    state: &AppState,
    peer_addr: Option<SocketAddr>,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<WsAuthContext, StatusCode> {
    if is_pure_loopback_request(peer_addr, headers) {
        let candidate = extract_bearer_token(headers).or(query_token);
        if verify_token(&state.token, candidate) {
            return Ok(WsAuthContext::Loopback);
        }
        if remote_auth::extract_session_cookie(headers).is_none() {
            return Err(StatusCode::UNAUTHORIZED);
        }
    }

    // リモート経路: daemon.token を無効化し CSRF + Cookie + TOCTOU 閉鎖登録を強制する。
    // 1. 構造的 CSRF ヘッダを最優先で検証する。
    if remote_auth::validate_remote_csrf_headers(headers, &Method::GET, true).is_err() {
        return Err(StatusCode::FORBIDDEN);
    }

    let is_remote_transport = !peer_addr.is_some_and(|a| is_loopback_ip(a.ip()))
        || remote_auth::has_proxy_forwarding_headers(headers);
    let has_cookie = remote_auth::extract_session_cookie(headers).is_some();
    let allowed_origins = collect_allowed_remote_origins(state).await;

    // 2. Cookie あり・サーバー側 allowed_origins 非空・または直接ループバック上の不許可 Origin 時は厳密一致を強制する。
    if has_cookie || !allowed_origins.is_empty() || !is_remote_transport {
        if remote_auth::validate_remote_csrf(headers, &Method::GET, &allowed_origins, true).is_err()
        {
            return Err(StatusCode::FORBIDDEN);
        }
    } else {
        // 3. リモート経路かつ初回未ペアリング状態（Cookie なし & allowed_origins 空）は認証を通さず 401 を返す。
        return Err(StatusCode::UNAUTHORIZED);
    }

    match state
        .remote_auth
        .validate_and_register_session(
            &state.storage,
            &state.remote_sessions,
            headers,
            unix_time_ms(),
        )
        .await
    {
        Ok(Some((session, revoke_rx))) => Ok(WsAuthContext::RemotePasskey {
            guard: RemoteSessionGuard::new(
                state.remote_sessions.clone(),
                session.remote_session_id,
            ),
            revoke_rx,
        }),
        Ok(None) => Err(StatusCode::UNAUTHORIZED),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// 暗号学的乱数から 32 バイト（64 文字 hex）の認証トークンを生成する。
pub fn generate_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(format!("CSPRNG failed: {err}")))?;
    Ok(hex_encode(&bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// タイミング攻撃を防ぐための定数時間バイト列比較。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = black_box(a.len() ^ b.len());
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = black_box(if i < a.len() { a[i] } else { 0 });
        let y = black_box(if i < b.len() { b[i] } else { 0 });
        diff = black_box(diff | usize::from(x ^ y));
    }
    black_box(diff) == 0
}

/// `Authorization: Bearer <token>` ヘッダからトークンを抽出する。
pub fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    } else {
        None
    }
}

/// トークン検証（定数時間比較）。
pub fn verify_token(expected: &str, candidate: Option<&str>) -> bool {
    match candidate {
        Some(value) => constant_time_eq(expected.as_bytes(), value.as_bytes()),
        None => false,
    }
}

/// データディレクトリを作成し、新規作成時は Unix で権限 `0o700` を設定する。
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;

    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }

    #[cfg(not(unix))]
    let _ = existed;

    Ok(())
}

/// ランダム hex サフィックス付きの一時ファイルパスを生成する。
fn generate_temp_path(parent: &Path, dest_path: &Path) -> io::Result<PathBuf> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|err| io::Error::other(format!("CSPRNG failed: {err}")))?;
    let file_name = dest_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("runtime");
    Ok(parent.join(format!(".{file_name}.{}.tmp", hex_encode(&nonce))))
}

/// 任意バイト列を予測不能な一時ファイル経由でアトミックに保存する。
/// Unix ではファイル権限 `0o600`（親ディレクトリ新規作成時は `0o700`）を設定する。
pub fn write_atomic_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "target path has no parent dir")
    })?;
    ensure_private_dir(parent)?;

    let tmp_path = generate_temp_path(parent, path)?;
    let write_result = (|| -> io::Result<()> {
        let mut file = create_private_file(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    replace_file(&tmp_path, path)
}

/// トークンファイルを一時ファイル経由でアトミックに保存する。
/// Unix では権限 `0o600` を設定する。
pub fn write_token_file(path: &Path, token: &str) -> io::Result<()> {
    write_atomic_file(path, token.as_bytes())
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// ファイルをアトミックに置き換える。
/// `std::fs::rename` は Windows でも既存ファイルを直接置換するため、事前削除を行わない。
pub fn replace_file(tmp_path: &Path, dest_path: &Path) -> io::Result<()> {
    fs::rename(tmp_path, dest_path).inspect_err(|_| {
        let _ = fs::remove_file(tmp_path);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn constant_time_eqの動作検証() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abcde"));
        assert!(!constant_time_eq(b"abcde", b"abcdef"));
        assert!(!constant_time_eq(b"a", b""));
    }

    #[test]
    fn extract_bearer_tokenの動作検証() {
        let mut headers = HeaderMap::new();
        assert_eq!(extract_bearer_token(&headers), None);

        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc123"));
        assert_eq!(extract_bearer_token(&headers), Some("abc123"));

        headers.insert(AUTHORIZATION, HeaderValue::from_static("bearer   xyz789  "));
        assert_eq!(extract_bearer_token(&headers), Some("xyz789"));

        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        assert_eq!(extract_bearer_token(&headers), None);

        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer    "));
        assert_eq!(extract_bearer_token(&headers), None);
    }

    #[test]
    fn extract_client_keyは非ループバックピアで転送ヘッダを無視しループバック時はxff右端を採用する()
    {
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.1, 100.64.0.9"),
        );
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.2"));

        let remote_peer: SocketAddr = "203.0.113.42:54321".parse().unwrap();
        assert_eq!(
            extract_client_key(Some(remote_peer), &headers),
            "203.0.113.42"
        );

        let loopback_peer: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        assert_eq!(
            extract_client_key(Some(loopback_peer), &headers),
            "100.64.0.9"
        );

        // 複数 X-Forwarded-For ヘッダがある場合は末尾ヘッダの右端を採用する
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.99, 100.64.0.77"),
        );
        assert_eq!(
            extract_client_key(Some(loopback_peer), &headers),
            "100.64.0.77"
        );

        // XFF なし・ループバック時は単一 X-Real-IP にフォールバックする
        let mut real_ip_only = HeaderMap::new();
        real_ip_only.insert("x-real-ip", HeaderValue::from_static("100.64.0.5"));
        assert_eq!(
            extract_client_key(Some(loopback_peer), &real_ip_only),
            "100.64.0.5"
        );
    }
}

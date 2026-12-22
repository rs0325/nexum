#![forbid(unsafe_code)]
//! リモート認証 REST エンドポイント (`/api/auth/*`)、動的 `/manifest.webmanifest`、`/sw.js`、
//! およびビルド済み PWA 静的アセット配信 + SPA フォールバック。

use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use flate2::read::GzDecoder;
use nexum_contracts::{
    DaemonEvent, ErrorCode, PairingRedeemRequest, RemoteAuthLogoutResponse, RemoteAuthMode,
    RemoteAuthStatusResponse, WebAuthnLoginFinishRequest, WebAuthnLoginFinishResponse,
    WebAuthnRegisterFinishRequest, WebAuthnRegisterFinishResponse, WebAuthnRegisterStartRequest,
};
use nexum_core::id::unix_time_ms;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::remote_auth::{self, RemoteAuthError};
use crate::{AppState, auth};

/// `/api/auth/*` エンドポイント共通のエラーレスポンス形式。
#[derive(Debug, Serialize)]
struct AuthErrorResponse {
    code: ErrorCode,
    message: String,
}

fn auth_error_response(
    status: StatusCode,
    code: ErrorCode,
    message: impl Into<String>,
) -> Response {
    (
        status,
        Json(AuthErrorResponse {
            code,
            message: message.into(),
        }),
    )
        .into_response()
}

fn from_remote_auth_error(err: RemoteAuthError) -> Response {
    auth_error_response(err.http_status(), err.error_code(), err.to_string())
}

fn json_with_set_cookie<T: Serialize>(body: T, set_cookie: &str) -> Response {
    let mut response = (StatusCode::OK, Json(body)).into_response();
    if let Ok(val) = HeaderValue::from_str(set_cookie) {
        response.headers_mut().append(SET_COOKIE, val);
    }
    response
}

// =========================================================================
// 1. /api/auth/* REST 認証セレモニー
// =========================================================================

/// `GET /api/auth/status` — 現在の認証状態・認証モード・Passkey 登録有無を返す（認証不要）。
pub(crate) async fn handle_auth_status(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let has_registered_passkeys = state.storage.has_active_passkeys().await.unwrap_or(false);

    if auth::is_pure_loopback_request(Some(peer_addr), &headers)
        && auth::verify_token(&state.token, auth::extract_bearer_token(&headers))
    {
        return (
            StatusCode::OK,
            Json(RemoteAuthStatusResponse {
                authenticated: true,
                auth_mode: RemoteAuthMode::LoopbackToken,
                device_id: None,
                has_registered_passkeys,
            }),
        )
            .into_response();
    }

    if let Ok(Some(session)) = state
        .remote_auth
        .validate_session_from_headers(&state.storage, &headers, unix_time_ms())
        .await
    {
        return (
            StatusCode::OK,
            Json(RemoteAuthStatusResponse {
                authenticated: true,
                auth_mode: RemoteAuthMode::RemotePasskey,
                device_id: Some(session.device_id),
                has_registered_passkeys,
            }),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        Json(RemoteAuthStatusResponse {
            authenticated: false,
            auth_mode: RemoteAuthMode::Unauthenticated,
            device_id: None,
            has_registered_passkeys,
        }),
    )
        .into_response()
}

/// JSON の抽出や認証状態の変更より先に全認証 POST のヘッダを検証する。
pub(crate) struct AuthPost {
    local_bearer: bool,
}

impl axum::extract::FromRequestParts<Arc<AppState>> for AuthPost {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Response> {
        let headers = &parts.headers;
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|addr| addr.0);
        let local_bearer = auth::is_pure_loopback_request(peer, headers)
            && auth::verify_token(&state.token, auth::extract_bearer_token(headers));
        if !local_bearer {
            remote_auth::validate_remote_csrf_headers(headers, &Method::POST, false)
                .map_err(from_remote_auth_error)?;
            if let Some(origin) = headers.get(ORIGIN)
                && !auth::collect_allowed_remote_origins(state)
                    .await
                    .iter()
                    .any(|allowed| origin == allowed.as_str())
            {
                return Err(from_remote_auth_error(RemoteAuthError::ForbiddenOrigin(
                    "Origin header does not match allowed RP origins".to_owned(),
                )));
            }
        }
        Ok(Self { local_bearer })
    }
}

/// `POST /api/auth/pairing/redeem` — 60 秒単回 QR ペアリングトークンを登録チケットへ引換する。
pub(crate) async fn handle_pairing_redeem(
    _: AuthPost,
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<PairingRedeemRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(req) => req,
        Err(err) => {
            return auth_error_response(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidParams,
                format!("invalid pairing redeem payload: {err}"),
            );
        }
    };

    let client_key = auth::extract_client_key(Some(peer_addr), &headers);
    match state
        .remote_auth
        .redeem_pairing(&state.storage, &req.token, unix_time_ms(), &client_key)
        .await
    {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => from_remote_auth_error(err),
    }
}

/// `POST /api/auth/webauthn/register/start` — WebAuthn 登録 Challenge を発行する。
pub(crate) async fn handle_webauthn_register_start(
    _: AuthPost,
    State(state): State<Arc<AppState>>,
    body: Result<Json<WebAuthnRegisterStartRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(req) => req,
        Err(err) => {
            return auth_error_response(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidParams,
                format!("invalid webauthn register start payload: {err}"),
            );
        }
    };

    match state
        .remote_auth
        .start_registration(
            &state.storage,
            &req.registration_ticket,
            &req.device_name,
            unix_time_ms(),
        )
        .await
    {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => from_remote_auth_error(err),
    }
}

/// `POST /api/auth/webauthn/register/finish` — WebAuthn 登録応答を検証し Cookie 発行 + イベント配信。
pub(crate) async fn handle_webauthn_register_finish(
    _: AuthPost,
    State(state): State<Arc<AppState>>,
    body: Result<Json<WebAuthnRegisterFinishRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(req) => req,
        Err(err) => {
            return auth_error_response(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidParams,
                format!("invalid webauthn register finish payload: {err}"),
            );
        }
    };

    match state
        .remote_auth
        .finish_registration(&state.storage, &req, unix_time_ms())
        .await
    {
        Ok(completion) => {
            let _ = state
                .events
                .publish_daemon_event(
                    None,
                    DaemonEvent::RemoteDevicePaired {
                        device: completion.device.clone(),
                    },
                )
                .await;
            json_with_set_cookie(
                WebAuthnRegisterFinishResponse {
                    authenticated: true,
                    device: completion.device,
                },
                &completion.session_cookie_header,
            )
        }
        Err(err) => from_remote_auth_error(err),
    }
}

#[derive(Debug, Default, Deserialize)]
struct WebAuthnLoginStartBody {
    #[serde(default)]
    rp_origin: Option<String>,
}

/// `POST /api/auth/webauthn/login/start` — WebAuthn ログイン Challenge を発行する（空 JSON `{}` 受理）。
pub(crate) async fn handle_webauthn_login_start(
    _: AuthPost,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed_body: WebAuthnLoginStartBody = if body.iter().all(u8::is_ascii_whitespace) {
        WebAuthnLoginStartBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                return auth_error_response(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::InvalidParams,
                    format!("invalid webauthn login start payload: {err}"),
                );
            }
        }
    };

    let allowed_origins = auth::collect_allowed_remote_origins(&state).await;

    let mut origin_iter = headers.get_all(ORIGIN).iter();
    let origin_header = match (origin_iter.next(), origin_iter.next()) {
        (_, Some(_)) => {
            return auth_error_response(
                StatusCode::FORBIDDEN,
                ErrorCode::ForbiddenOrigin,
                "duplicate Origin header",
            );
        }
        (Some(val), None) => match val.to_str().ok().map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => Some(s),
            None => {
                return auth_error_response(
                    StatusCode::FORBIDDEN,
                    ErrorCode::ForbiddenOrigin,
                    "invalid Origin header",
                );
            }
        },
        (None, None) => None,
    };

    let resolved_origin = if let Some(origin) = origin_header {
        if allowed_origins.iter().any(|allowed| allowed == origin) {
            Some(origin.to_owned())
        } else {
            return auth_error_response(
                StatusCode::FORBIDDEN,
                ErrorCode::ForbiddenOrigin,
                "Origin header does not match allowed RP origins",
            );
        }
    } else if let Some(explicit) = parsed_body
        .rp_origin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match remote_auth::validate_rp_origin(explicit) {
            Ok(normalized) if allowed_origins.iter().any(|a| a == &normalized.origin) => {
                Some(normalized.origin)
            }
            Ok(_) => {
                return auth_error_response(
                    StatusCode::FORBIDDEN,
                    ErrorCode::ForbiddenOrigin,
                    "requested rp_origin is not in allowed RP origins",
                );
            }
            Err(err) => return from_remote_auth_error(err),
        }
    } else {
        auth::resolve_proxy_https_origin(&headers)
            .filter(|candidate| allowed_origins.iter().any(|allowed| allowed == candidate))
            .or_else(|| allowed_origins.first().cloned())
    };

    let Some(rp_origin) = resolved_origin else {
        let has_passkeys = state.storage.has_active_passkeys().await.unwrap_or(false);
        return if !has_passkeys {
            from_remote_auth_error(RemoteAuthError::NoRegisteredPasskeys)
        } else {
            auth_error_response(
                StatusCode::FORBIDDEN,
                ErrorCode::ForbiddenOrigin,
                "unable to resolve allowed RP origin for login",
            )
        };
    };

    match state
        .remote_auth
        .start_login(&state.storage, &rp_origin, unix_time_ms())
        .await
    {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => from_remote_auth_error(err),
    }
}

/// `POST /api/auth/webauthn/login/finish` — WebAuthn 認証応答を検証し Cookie を発行する。
pub(crate) async fn handle_webauthn_login_finish(
    _: AuthPost,
    State(state): State<Arc<AppState>>,
    body: Result<Json<WebAuthnLoginFinishRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(req) => req,
        Err(err) => {
            return auth_error_response(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidParams,
                format!("invalid webauthn login finish payload: {err}"),
            );
        }
    };

    match state
        .remote_auth
        .finish_login(&state.storage, &req, unix_time_ms())
        .await
    {
        Ok(completion) => json_with_set_cookie(
            WebAuthnLoginFinishResponse {
                authenticated: true,
                device_id: completion.device.device_id,
            },
            &completion.session_cookie_header,
        ),
        Err(err) => from_remote_auth_error(err),
    }
}

/// `POST /api/auth/logout` — CSRF 検証の上でリモートセッションを DB + WS 双方で即時失効させ、Cookie を消去する。
pub(crate) async fn handle_logout(
    State(state): State<Arc<AppState>>,
    post: AuthPost,
    headers: HeaderMap,
    _body: Bytes,
) -> Response {
    if !post.local_bearer {
        let allowed_origins = auth::collect_allowed_remote_origins(&state).await;
        if let Err(err) =
            remote_auth::validate_remote_csrf(&headers, &Method::POST, &allowed_origins, false)
        {
            return from_remote_auth_error(err);
        }
    }

    match state
        .remote_auth
        .logout_from_headers(
            &state.storage,
            &state.remote_sessions,
            &headers,
            unix_time_ms(),
        )
        .await
    {
        Ok((logged_out, clear_cookie)) => {
            json_with_set_cookie(RemoteAuthLogoutResponse { logged_out }, &clear_cookie)
        }
        Err(err) => from_remote_auth_error(err),
    }
}

// =========================================================================
// 2. 動的 /manifest.webmanifest, /sw.js, 静的 PWA 配信 & SPA フォールバック
// =========================================================================

/// `GET /manifest.webmanifest` — `BrandConfig` から動的に Web App Manifest JSON を生成して返す。
pub(crate) async fn handle_manifest(State(state): State<Arc<AppState>>) -> Response {
    let manifest = json!({
        "name": state.brand.app_name,
        "short_name": state.brand.app_name,
        "id": "/",
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "background_color": "#0b1020",
        "theme_color": "#0b1020",
        "description": format!("{} remote control workspace", state.brand.app_name),
        "icons": [{
            "src": "/icon.svg",
            "sizes": "any",
            "type": "image/svg+xml",
            "purpose": "any",
        }],
    });

    let body = match serde_json::to_vec(&manifest) {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/manifest+json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    secure(response)
}

include!(concat!(env!("OUT_DIR"), "/embedded_web_dist.rs"));

const HTML_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; media-src 'self' blob:; font-src 'self' data:; connect-src 'self'; worker-src 'self'; manifest-src 'self'; frame-src 'self' https: http:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

#[test]
fn 動画の配信元を自身とblobに限定する() {
    assert!(HTML_CSP.contains("; media-src 'self' blob:;"));
}

fn secure(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response
}

fn diagnostic(state: &AppState) -> Response {
    let reason = if state.web_dist_dir.is_some() {
        "Web UI の配信設定が無効です。--web-dist-dir または NEXUM_WEB_DIST_DIR を確認してください。"
    } else {
        "Web UI が組み込まれていません。Web UI をビルドしてから再コンパイルするか、--web-dist-dir を指定してください。"
    };
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let html = format!(
        r#"<!doctype html><html lang="ja"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark">
<title>{0}</title><h1>{0}</h1><p>{1} — {reason}</p></html>"#,
        escape(&state.brand.app_name),
        escape(&state.brand.daemon_name)
    );
    secure((StatusCode::SERVICE_UNAVAILABLE, [
        ("cache-control", "no-store"),
        ("content-security-policy", "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
    ], axum::response::Html(html)).into_response())
}

fn decoded_path(raw: &str) -> Option<String> {
    let mut path = String::new();
    for part in raw.split('/').filter(|s| !s.is_empty()) {
        let segment = percent_decode_str(part).decode_utf8().ok()?;
        let stem = segment.split('.').next()?.trim_end().to_ascii_uppercase();
        if segment.contains(['/', '\\', ':'])
            || segment.ends_with(['.', ' '])
            || segment.chars().any(char::is_control)
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
        {
            return None;
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&segment);
    }
    Some(path)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all("accept-encoding")
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| {
            let mut fields = value.split(';');
            fields
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("gzip")
                && fields.all(|field| {
                    field.split_once('=').is_some_and(|(key, q)| {
                        key.trim().eq_ignore_ascii_case("q")
                            && q.trim().parse::<f32>().is_ok_and(|q| q > 0. && q <= 1.)
                    })
                })
        })
}

fn mime(path: &str) -> &'static str {
    match path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn disk_asset(root: &Path, path: &str) -> Result<Option<Bytes>, StatusCode> {
    use tokio::fs;
    let file = match fs::canonicalize(root.join(path)).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StatusCode::NOT_FOUND),
    };
    if !file.starts_with(root) {
        return Err(StatusCode::NOT_FOUND);
    }
    if !fs::metadata(&file).await.is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    fs::read(file)
        .await
        .map(Bytes::from)
        .map(Some)
        .map_err(|_| StatusCode::NOT_FOUND)
}

async fn asset(
    root: Option<&Path>,
    path: &str,
    gzip: bool,
) -> Result<Option<Response>, StatusCode> {
    let bytes = if let Some(root) = root {
        let Some(bytes) = disk_asset(root, path).await? else {
            return Ok(None);
        };
        bytes
    } else {
        let Ok(i) = EMBEDDED_WEB_ASSETS.binary_search_by_key(&path, |(name, _)| *name) else {
            return Ok(None);
        };
        let data = EMBEDDED_WEB_ASSETS[i].1;
        if gzip {
            Bytes::from_static(data)
        } else {
            let mut bytes = Vec::new();
            GzDecoder::new(data)
                .read_to_end(&mut bytes)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Bytes::from(bytes)
        }
    };
    let cache = match path {
        "index.html" | "sw.js" | "manifest.webmanifest" => "no-cache",
        _ if path.starts_with("assets/") => "public, max-age=31536000, immutable",
        _ => "public, max-age=3600",
    };
    let content_type = mime(path);
    let mut response = secure(
        (
            [(CONTENT_TYPE, content_type), (CACHE_CONTROL, cache)],
            bytes,
        )
            .into_response(),
    );
    let headers = response.headers_mut();
    if root.is_none() {
        headers.append("vary", HeaderValue::from_static("Accept-Encoding"));
        if gzip {
            headers.insert("content-encoding", HeaderValue::from_static("gzip"));
        }
    }
    if content_type.starts_with("text/html") {
        headers.insert(
            "content-security-policy",
            HeaderValue::from_static(HTML_CSP),
        );
    }
    if path == "sw.js" {
        headers.insert("service-worker-allowed", HeaderValue::from_static("/"));
    }
    Ok(Some(response))
}

pub(crate) async fn handle_service_worker(
    state: State<Arc<AppState>>,
    request: Request,
) -> Response {
    handle_spa_or_static(state, request).await
}

pub(crate) async fn handle_spa_or_static(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let Some(path) = decoded_path(request.uri().path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if matches!(path.as_str(), "api" | "ws" | "health" | "assets")
        || path.starts_with("api/")
        || path.starts_with("ws/")
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let mut response = serve(&state, &path, accepts_gzip(request.headers()))
        .await
        .into_response();
    if request.method() == Method::HEAD {
        use axum::body::HttpBody;
        if let Some(len) = response.body().size_hint().exact() {
            response.headers_mut().insert("content-length", len.into());
        }
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}

async fn serve(state: &AppState, path: &str, gzip: bool) -> Result<Response, StatusCode> {
    let strict = path == "sw.js" || path.starts_with("assets/");
    let root = if let Some(dir) = &state.web_dist_dir {
        match tokio::fs::canonicalize(dir).await {
            Ok(root) if root.is_dir() => Some(root),
            _ if strict => return Err(StatusCode::NOT_FOUND),
            _ => return Ok(diagnostic(state)),
        }
    } else {
        None
    };
    if !path.is_empty() && path != "index.html" {
        if let Some(response) = asset(root.as_deref(), path, gzip).await? {
            return Ok(response);
        }
        if strict {
            return Err(StatusCode::NOT_FOUND);
        }
    }
    Ok(asset(root.as_deref(), "index.html", gzip)
        .await?
        .unwrap_or_else(|| diagnostic(state)))
}

#[test]
fn spa_path_rejects_traversal_before_normalization() {
    for raw in [
        "/../",
        "/./",
        "/%2e%2E/",
        "/a/.%2e/b",
        "/COM%C2%B9.txt",
        "/CONOUT$",
    ] {
        assert_eq!(decoded_path(raw), None, "{raw}");
    }
}

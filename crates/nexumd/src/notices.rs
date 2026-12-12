#![forbid(unsafe_code)]
//! 第三者ソフトウェアライセンス通知 (`THIRD_PARTY_NOTICES.html`) の読取専用配信エンドポイント。

use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

/// ビルド時に組み込む決定論的生成済み `THIRD_PARTY_NOTICES.html`。
const THIRD_PARTY_NOTICES_HTML: &str = include_str!("../../../THIRD_PARTY_NOTICES.html");

/// `/notices`・`/third-party-notices.html` 共通の厳格 CSP（外部資源・スクリプト全面禁止、`iframe sandbox=""` 埋め込み許可）。
pub const NOTICES_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'";

/// `GET /notices` および `GET /third-party-notices.html` — 認証不要の読取専用ライセンス通知配信。
pub(crate) async fn handle_third_party_notices() -> Response {
    (
        StatusCode::OK,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(NOTICES_CSP),
            ),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        THIRD_PARTY_NOTICES_HTML,
    )
        .into_response()
}

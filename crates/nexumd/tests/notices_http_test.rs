//! `/notices` および `/third-party-notices.html` HTTP 配信結合テスト。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nexum_core::secrets::InMemorySecretStore;
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use reqwest::Client;

async fn start_test_daemon(config: ServerConfig) -> std::io::Result<RunningDaemon> {
    start_daemon_with_options(
        config,
        Vec::new(),
        DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            ..DaemonOptions::default()
        },
    )
    .await
}

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

const EXPECTED_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'";

fn temp_data_dir(label: &str) -> PathBuf {
    let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nexumd-notices-test-{}-{}-{seq}",
        std::process::id(),
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn assert_notices_headers_and_body(
    headers: &reqwest::header::HeaderMap,
    body: &str,
    route_label: &str,
) {
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8"),
        "{route_label}: Content-Type mismatch"
    );
    assert_eq!(
        headers
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some(EXPECTED_CSP),
        "{route_label}: CSP mismatch"
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff"),
        "{route_label}: X-Content-Type-Options mismatch"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("public, max-age=3600"),
        "{route_label}: Cache-Control mismatch"
    );
    assert!(
        headers.get("x-frame-options").is_none(),
        "{route_label}: X-Frame-Options must not be set so sandboxed iframe works"
    );

    assert!(
        body.contains("<!DOCTYPE html>"),
        "{route_label}: missing DOCTYPE"
    );
    assert!(
        body.contains("Third-Party Software Notices"),
        "{route_label}: missing notices heading"
    );
    assert!(
        !body.to_ascii_lowercase().contains("<script"),
        "{route_label}: must not contain <script"
    );
    for forbidden in [
        ":\\",
        "/Users/",
        "/home/",
        ".cargo/registry",
        "node_modules/",
    ] {
        assert!(
            !body.contains(forbidden),
            "{route_label}: must not leak local path pattern '{forbidden}'"
        );
    }
}

#[tokio::test]
async fn notices_routes_serve_identical_csp_safe_html_without_auth() {
    let data_dir = temp_data_dir("routes");
    let daemon = start_test_daemon(ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: data_dir.clone(),
        heartbeat_interval: Duration::from_secs(30),
    })
    .await
    .expect("start daemon");

    let base_url = format!("http://{}", daemon.addr);
    let client = Client::new();

    // 1. ループバック未認証リクエスト: /notices と /third-party-notices.html
    let resp_notices = client
        .get(format!("{base_url}/notices"))
        .send()
        .await
        .expect("GET /notices");
    assert_eq!(resp_notices.status(), reqwest::StatusCode::OK);
    let headers_notices = resp_notices.headers().clone();
    let body_notices = resp_notices.text().await.expect("body /notices");
    assert_notices_headers_and_body(&headers_notices, &body_notices, "loopback /notices");

    let resp_html = client
        .get(format!("{base_url}/third-party-notices.html"))
        .send()
        .await
        .expect("GET /third-party-notices.html");
    assert_eq!(resp_html.status(), reqwest::StatusCode::OK);
    let headers_html = resp_html.headers().clone();
    let body_html = resp_html
        .text()
        .await
        .expect("body /third-party-notices.html");
    assert_notices_headers_and_body(
        &headers_html,
        &body_html,
        "loopback /third-party-notices.html",
    );

    assert_eq!(
        body_notices, body_html,
        "/notices and /third-party-notices.html must return identical HTML"
    );

    // 2. 遠隔（リバースプロキシ経由想定・未認証）リクエストでも 200 OK で同一 HTML を返すこと
    let resp_remote_notices = client
        .get(format!("{base_url}/notices"))
        .header("X-Forwarded-For", "203.0.113.10")
        .header("X-Forwarded-Proto", "https")
        .header("Origin", "https://remote.example.test")
        .send()
        .await
        .expect("remote GET /notices");
    assert_eq!(resp_remote_notices.status(), reqwest::StatusCode::OK);
    let headers_remote_notices = resp_remote_notices.headers().clone();
    let body_remote_notices = resp_remote_notices
        .text()
        .await
        .expect("remote body /notices");
    assert_notices_headers_and_body(
        &headers_remote_notices,
        &body_remote_notices,
        "remote /notices",
    );
    assert_eq!(body_remote_notices, body_notices);

    let resp_remote_html = client
        .get(format!("{base_url}/third-party-notices.html"))
        .header("Forwarded", "for=203.0.113.10;proto=https")
        .header("Origin", "https://remote.example.test")
        .send()
        .await
        .expect("remote GET /third-party-notices.html");
    assert_eq!(resp_remote_html.status(), reqwest::StatusCode::OK);
    let headers_remote_html = resp_remote_html.headers().clone();
    let body_remote_html = resp_remote_html
        .text()
        .await
        .expect("remote body /third-party-notices.html");
    assert_notices_headers_and_body(
        &headers_remote_html,
        &body_remote_html,
        "remote /third-party-notices.html",
    );
    assert_eq!(body_remote_html, body_notices);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
    let _ = fs::remove_dir_all(&data_dir);
}

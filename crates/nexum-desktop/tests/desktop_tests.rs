use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nexum_contracts::{DaemonRuntimeInfo, NexumBootstrapConfig};
use nexum_desktop::bench::{BenchState, StartupBenchReport};
use nexum_desktop::brand::{BrandConfig, manifest_version, simver};
use nexum_desktop::daemon::{
    ensure_daemon_running_with_binary, fetch_health, shutdown_daemon, try_connect_existing,
};
use nexum_desktop::state::{AppRuntimeState, ExitDisposition, exit_disposition};
use nexum_desktop::window::{build_initialization_script, is_allowed_webview_url};
use nexumd::{ServerConfig, start_daemon};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("nexum-desktop-test-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn brand_version_and_tauri_conf_are_consistent() {
    let brand = BrandConfig::load();
    let conf_text = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
        .expect("read tauri.conf.json");
    let conf: serde_json::Value = serde_json::from_str(&conf_text).expect("parse tauri.conf.json");

    assert_eq!(conf["productName"].as_str(), Some(brand.app_name.as_str()));
    assert_eq!(
        conf["identifier"].as_str(),
        Some(brand.bundle_identifier.as_str())
    );
    assert_eq!(conf["version"].as_str(), Some(manifest_version().as_str()));
    assert_eq!(
        conf["app"]["windows"].as_array().map(Vec::len),
        Some(0),
        "static windows must be empty so Rust injects bootstrap config dynamically"
    );
}

#[test]
fn initialization_script_escapes_json_and_defines_bridge() {
    let config = NexumBootstrapConfig {
        daemon_http_url: "http://127.0.0.1:47820".to_owned(),
        daemon_ws_url: "ws://127.0.0.1:47820/ws".to_owned(),
        auth_token: "tok\"</script>\u{2028}xyz".to_owned(),
        launched_at_epoch_ms: Some(1_700_000_000_000),
    };

    let script = build_initialization_script(&config);
    assert!(script.contains("window.location && window.location.origin"));
    assert!(script.contains("\"tauri://localhost\""));
    assert!(script.contains("\"http://tauri.localhost\""));
    assert!(script.contains("\"https://tauri.localhost\""));
    assert!(script.contains("window.__NEXUM_BOOTSTRAP__ = "));
    assert!(script.contains("window.__NEXUM_ON_UI_READY__ = function(detail)"));
    assert!(script.contains("report_ui_ready"));
    assert!(script.contains("uiReadyEpochMs"));
    assert!(script.contains(".catch(function(){})"));
    assert!(
        !script.contains("</script>"),
        "script closing tag must be escaped"
    );
    assert!(script.contains("\\u003c/script\\u003e"));
    assert!(script.contains("\\u2028"));

    let json_part = script
        .lines()
        .find(|line| line.starts_with("window.__NEXUM_BOOTSTRAP__ = "))
        .expect("bootstrap line")
        .strip_prefix("window.__NEXUM_BOOTSTRAP__ = ")
        .expect("prefix")
        .strip_suffix(';')
        .expect("semicolon");
    let decoded: NexumBootstrapConfig = serde_json::from_str(json_part).expect("valid JSON");
    assert_eq!(decoded, config);
}

#[test]
fn webview_navigation_allows_only_tauri_origins() {
    let allowed = [
        "tauri://localhost/index.html",
        "http://tauri.localhost/",
        "https://tauri.localhost/settings",
    ];
    for raw in allowed {
        let url = tauri::Url::parse(raw).expect("valid url");
        assert!(is_allowed_webview_url(&url), "should allow {raw}");
    }

    let denied = [
        "https://example.com/",
        "http://127.0.0.1:47820/",
        "http://tauri.localhost:8080/",
        "https://tauri.localhost:8443/",
        "tauri://evil.localhost/",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
    ];
    for raw in denied {
        let url = tauri::Url::parse(raw).expect("valid url");
        assert!(!is_allowed_webview_url(&url), "should deny {raw}");
    }
}

#[tokio::test]
async fn try_connect_existing_rejects_invalid_daemon_metadata() {
    let tmp = TempDirGuard::new("invalid-meta");
    let token_path = tmp.path.join("daemon.token");
    fs::write(&token_path, "validtoken123").expect("write token");

    let outside = TempDirGuard::new("outside-token");
    let outside_token = outside.path.join("secret.token");
    fs::write(&outside_token, "secretvalue").expect("write outside token");

    let write_info = |info: &DaemonRuntimeInfo| {
        let json = serde_json::to_string(info).expect("serialize daemon info");
        fs::write(tmp.path.join("daemon.json"), json).expect("write daemon.json");
    };

    let base_info = DaemonRuntimeInfo {
        pid: 1,
        port: 47820,
        http_url: "http://127.0.0.1:47820".to_owned(),
        ws_url: "ws://127.0.0.1:47820/ws".to_owned(),
        token_path: token_path.to_string_lossy().into_owned(),
        version: simver().to_owned(),
    };

    // 外部 ws_url
    let mut bad = base_info.clone();
    bad.ws_url = "ws://evil.example:47820/ws".to_owned();
    write_info(&bad);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    // ホスト不一致 ws_url
    let mut bad = base_info.clone();
    bad.ws_url = "ws://localhost:47820/ws".to_owned();
    write_info(&bad);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    // ポート不一致 ws_url
    let mut bad = base_info.clone();
    bad.ws_url = "ws://127.0.0.1:47821/ws".to_owned();
    write_info(&bad);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    // data_dir 外の token_path
    let mut bad = base_info.clone();
    bad.token_path = outside_token.to_string_lossy().into_owned();
    write_info(&bad);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    // 不正ポート (+47820 / 0)
    let mut bad = base_info.clone();
    bad.http_url = "http://127.0.0.1:+47820".to_owned();
    write_info(&bad);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    let mut bad = base_info.clone();
    bad.http_url = "http://127.0.0.1:0".to_owned();
    bad.ws_url = "ws://127.0.0.1:0/ws".to_owned();
    write_info(&bad);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    // CRLF 混入トークン
    fs::write(&token_path, "tok\r\nX-Injected: 1").expect("write crlf token");
    write_info(&base_info);
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());
}

#[test]
fn exit_requested_stays_resident_until_explicit_exit() {
    assert_eq!(
        exit_disposition(false),
        ExitDisposition::PreventAndStayResident
    );
    assert_eq!(exit_disposition(true), ExitDisposition::AllowExit);

    let state = AppRuntimeState::new(
        NexumBootstrapConfig {
            daemon_http_url: "http://127.0.0.1:1".to_owned(),
            daemon_ws_url: "ws://127.0.0.1:1/ws".to_owned(),
            auth_token: "dummy".to_owned(),
            launched_at_epoch_ms: None,
        },
        false,
        BenchState::disabled(),
    );

    assert_eq!(
        state.exit_disposition(),
        ExitDisposition::PreventAndStayResident
    );
    state.request_explicit_exit();
    assert_eq!(state.exit_disposition(), ExitDisposition::AllowExit);
}

#[test]
fn bench_state_records_cold_and_warm_and_serializes_json_line() {
    let bench = BenchState::start_cold(Instant::now());
    assert!(bench.is_enabled());

    let cold_ms = bench
        .record_ui_ready(Some(1_700_000_000_123))
        .expect("cold start recorded");
    assert!(bench.record_ui_ready(Some(1_700_000_000_124)).is_none());

    bench.begin_warm_reopen(Instant::now());
    let warm_ms = bench
        .record_ui_ready(Some(1_700_000_000_456))
        .expect("warm reopen recorded");

    let timings = bench.timings();
    assert_eq!(timings.cold_start_ms, Some(cold_ms));
    assert_eq!(timings.warm_reopen_ms, Some(warm_ms));
    assert_eq!(timings.last_ui_ready_epoch_ms, Some(1_700_000_000_456));

    let report = StartupBenchReport {
        cold_start_ms: cold_ms,
        warm_reopen_ms: warm_ms,
        daemon_spawned: true,
    };
    let line = report.to_json_line().expect("serialize report");
    assert!(!line.contains('\n'));
    let parsed: serde_json::Value = serde_json::from_str(&line).expect("parse report JSON");
    assert_eq!(parsed["cold_start_ms"], cold_ms);
    assert_eq!(parsed["warm_reopen_ms"], warm_ms);
    assert_eq!(parsed["daemon_spawned"], true);
}

#[tokio::test]
async fn daemon_reuse_and_graceful_shutdown_work() {
    let tmp = TempDirGuard::new("reuse");
    let cfg = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path.clone(),
        heartbeat_interval: Duration::from_secs(30),
    };

    let running = start_daemon(cfg).await.expect("start_daemon");
    let expected_url = format!("http://{}", running.addr);
    let expected_token = running.token.clone();

    let session = ensure_daemon_running_with_binary(
        std::path::Path::new("nonexistent-nexumd-binary"),
        &tmp.path,
        None,
        simver(),
        Duration::from_secs(2),
    )
    .await
    .expect("should reuse running daemon");

    assert!(!session.daemon_spawned);
    assert_eq!(session.bootstrap.daemon_http_url, expected_url);
    assert_eq!(session.bootstrap.auth_token, expected_token);

    let health = fetch_health(&session.bootstrap.daemon_http_url, Duration::from_secs(1))
        .await
        .expect("fetch_health");
    assert_eq!(health.status, "ok");
    assert_eq!(health.version, simver());

    let shutdown_resp = shutdown_daemon(&session.bootstrap)
        .await
        .expect("shutdown_daemon");
    assert!(shutdown_resp.error.is_none());
    assert_eq!(
        shutdown_resp
            .result
            .as_ref()
            .and_then(|v| v["shutting_down"].as_bool()),
        Some(true)
    );

    tokio::time::timeout(Duration::from_secs(3), running.wait())
        .await
        .expect("daemon wait timed out")
        .expect("daemon exited with error");

    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());
}

fn find_daemon_binary(exe_name: &str) -> PathBuf {
    let current_exe = std::env::current_exe().expect("current_exe");
    for ancestor in current_exe.ancestors().skip(1) {
        let candidate = ancestor.join(exe_name);
        if candidate.is_file() {
            return candidate;
        }
    }

    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let target = PathBuf::from(target_dir);
        for profile in ["debug", "release"] {
            let candidate = target.join(profile).join(exe_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    let manifest_candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(exe_name);
    if manifest_candidate.is_file() {
        return manifest_candidate;
    }

    panic!(
        "could not locate built daemon binary '{exe_name}' near {} (run `cargo build -p nexumd` first)",
        current_exe.display()
    );
}

#[tokio::test]
async fn daemon_auto_spawns_real_binary_when_available() {
    let brand = BrandConfig::load();
    let exe_name = brand.daemon_binary_name();
    let binary_path = find_daemon_binary(&exe_name);
    eprintln!(
        "auto-spawn test using daemon binary: {}",
        binary_path.display()
    );

    let tmp = TempDirGuard::new("spawn");
    let session = ensure_daemon_running_with_binary(
        &binary_path,
        &tmp.path,
        Some(0),
        simver(),
        Duration::from_secs(5),
    )
    .await
    .expect("auto-spawn nexumd");

    assert!(session.daemon_spawned);
    let health = fetch_health(&session.bootstrap.daemon_http_url, Duration::from_secs(1))
        .await
        .expect("health after spawn");
    assert_eq!(health.status, "ok");
    assert_eq!(health.version, simver());

    let shutdown_resp = shutdown_daemon(&session.bootstrap)
        .await
        .expect("shutdown spawned daemon");
    assert!(shutdown_resp.error.is_none());

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if try_connect_existing(&tmp.path, simver()).await.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("spawned daemon was still reachable after system.shutdown");
}

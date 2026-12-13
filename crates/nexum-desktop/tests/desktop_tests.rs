use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nexum_contracts::{DaemonRuntimeInfo, NexumBootstrapConfig};
use nexum_core::secrets::InMemorySecretStore;
use nexum_desktop::bench::{BenchState, StartupBenchReport};
use nexum_desktop::brand::{BrandConfig, manifest_version, simver};
use nexum_desktop::daemon::{
    ensure_daemon_running_with_binary, fetch_health, shutdown_daemon, try_connect_existing,
};
use nexum_desktop::state::{
    AppRuntimeState, DEFAULT_IDLE_RELEASE_SECS, ExitDisposition, MainWindowPhase, ShowAction,
    WindowResidency, exit_disposition, parse_cli_args,
};
use nexum_desktop::window::{build_initialization_script, is_allowed_webview_url};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};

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

const UPSTREAM_BUNDLE_ID: &str = "dev.nexum.desktop";

#[test]
fn brand_version_and_tauri_conf_are_consistent() {
    let brand = BrandConfig::load();
    assert!(!brand.app_name.trim().is_empty());
    assert!(!brand.daemon_name.trim().is_empty());
    assert!(!brand.bundle_identifier.trim().is_empty());
    assert!(brand.daemon_binary_name().starts_with(&brand.daemon_name));

    let conf_text = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
        .expect("read tauri.conf.json");
    let conf: serde_json::Value = serde_json::from_str(&conf_text).expect("parse tauri.conf.json");

    assert_eq!(conf["version"].as_str(), Some(manifest_version().as_str()));
    assert_eq!(
        conf["app"]["windows"].as_array().map(Vec::len),
        Some(0),
        "static windows must be empty so Rust injects bootstrap config dynamically"
    );

    if brand.bundle_identifier == UPSTREAM_BUNDLE_ID {
        assert_eq!(conf["productName"].as_str(), Some(brand.app_name.as_str()));
        assert_eq!(
            conf["identifier"].as_str(),
            Some(brand.bundle_identifier.as_str())
        );
    } else {
        assert!(
            conf["productName"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "base tauri.conf.json must keep a non-empty productName for --config override"
        );
        assert!(
            conf["identifier"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "base tauri.conf.json must keep a non-empty identifier for --config override"
        );
    }
}

#[test]
fn initialization_script_escapes_json_and_defines_bridge() {
    let config = NexumBootstrapConfig {
        daemon_http_url: "http://127.0.0.1:47820".to_owned(),
        daemon_ws_url: "ws://127.0.0.1:47820/ws".to_owned(),
        auth_token: "tok\"</script>\u{2028}xyz".to_owned(),
        launched_at_epoch_ms: Some(1_700_000_000_000),
    };

    let script = build_initialization_script(Some(&config));
    assert!(script.contains("window.location && window.location.origin"));
    assert!(script.contains("\"tauri://localhost\""));
    assert!(script.contains("\"http://tauri.localhost\""));
    assert!(script.contains("\"https://tauri.localhost\""));
    assert!(script.contains("window.__NEXUM_BOOTSTRAP__ = "));
    assert!(script.contains("window.__NEXUM_GET_BOOTSTRAP__ = function(opts)"));
    assert!(script.contains("get_bootstrap_config"));
    assert!(script.contains("window.__NEXUM_ON_UI_READY__ = function(detail)"));
    assert!(script.contains("report_ui_ready"));
    assert!(script.contains("uiReadyEpochMs"));
    assert!(script.contains("window.__NEXUM_ON_WARM_SHOWN__ = function(cb)"));
    assert!(
        script.contains("window.__NEXUM_TRIGGER_WARM_SHOWN__ = function(reopenSeq, isHiddenBench)")
    );
    assert!(script.contains("hiddenBench: !!isHiddenBench"));
    assert!(script.contains("window.__NEXUM_REPORT_WARM_READY__ = function(detail)"));
    assert!(script.contains("report_warm_ready"));
    assert!(script.contains("warmReadyEpochMs"));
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

    let null_script = build_initialization_script(None);
    assert!(null_script.contains("window.__NEXUM_BOOTSTRAP__ = null;"));
    assert!(null_script.contains("window.__NEXUM_GET_BOOTSTRAP__ = function(opts)"));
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

#[test]
fn cli_args_parse_idle_release_secs_and_validate_errors() {
    let default_opts = parse_cli_args(Vec::<&str>::new())
        .expect("default args")
        .expect("not help");
    assert_eq!(default_opts.idle_release_secs, DEFAULT_IDLE_RELEASE_SECS);
    assert!(!default_opts.bench_startup);

    let zero_opts = parse_cli_args(["--idle-release-secs", "0"])
        .expect("zero idle release")
        .expect("not help");
    assert_eq!(zero_opts.idle_release_secs, 0);

    let custom_opts = parse_cli_args(["--idle-release-secs", "45", "--bench-startup"])
        .expect("custom idle release")
        .expect("not help");
    assert_eq!(custom_opts.idle_release_secs, 45);
    assert!(custom_opts.bench_startup);

    assert!(parse_cli_args(["--idle-release-secs"]).is_err());
    assert!(parse_cli_args(["--idle-release-secs", "-5"]).is_err());
    assert!(parse_cli_args(["--idle-release-secs", "abc"]).is_err());
    assert!(parse_cli_args(["--bench-hidden"]).is_err());
    assert!(parse_cli_args(["--bench-startup", "--idle-release-secs", "0"]).is_err());
    assert!(parse_cli_args(["--help"]).expect("help ok").is_none());
}

#[test]
fn window_residency_handles_generation_cancel_immediate_release_and_pending_reopen() {
    let residency = WindowResidency::new(300);
    assert_eq!(residency.phase(), MainWindowPhase::Released);
    assert_eq!(residency.idle_release_secs(), 300);

    // 初回表示（Released -> Creating -> Visible）
    assert_eq!(residency.begin_show_or_reopen(true), ShowAction::CreateNew);
    assert_eq!(residency.phase(), MainWindowPhase::Creating);
    // Creating 中の並列呼び出しは二重生成を抑止する
    assert_eq!(
        residency.begin_show_or_reopen(true),
        ShowAction::AlreadyCreating
    );
    assert!(residency.enter_hidden_warm().is_none());
    let (seq1, _promote) = residency.complete_create();
    assert_eq!(seq1, 1);
    assert_eq!(residency.phase(), MainWindowPhase::Visible);

    // Stage 1 非表示化 → 再表示すると旧世代タイマーは無効化される
    let gen_hide_1 = residency.enter_hidden_warm().expect("enter hidden warm 1");
    assert_eq!(residency.phase(), MainWindowPhase::HiddenWarm);
    assert_eq!(residency.next_reopen_seq(), 2);

    assert_eq!(
        residency.begin_show_or_reopen(true),
        ShowAction::ReuseExisting {
            was_hidden: true,
            reopen_seq: 2
        }
    );
    assert!(residency.try_begin_idle_release(gen_hide_1).is_none());
    assert_eq!(residency.phase(), MainWindowPhase::Visible);

    // 再度非表示化 → 世代一致で Stage 2 破棄開始
    let gen_hide_2 = residency.enter_hidden_warm().expect("enter hidden warm 2");
    assert_ne!(gen_hide_1, gen_hide_2);
    assert!(residency.try_begin_idle_release(gen_hide_1).is_none());
    let release_gen = residency
        .try_begin_idle_release(gen_hide_2)
        .expect("begin idle release");
    assert_eq!(residency.phase(), MainWindowPhase::Releasing);
    assert!(residency.is_releasing_generation(release_gen));
    assert!(!residency.is_releasing_generation(gen_hide_2));

    // Releasing 中の再表示要求は単一ロック内で予約され、enter_visible / enter_hidden_warm で上書きされない
    assert_eq!(
        residency.begin_show_or_reopen(false),
        ShowAction::QueuedAfterRelease
    );
    assert_eq!(
        residency.begin_show_or_reopen(true),
        ShowAction::QueuedAfterRelease
    );
    assert!(residency.enter_visible().is_none());
    assert!(residency.enter_hidden_warm().is_none());
    assert_eq!(residency.phase(), MainWindowPhase::Releasing);
    assert!(residency.is_releasing_generation(release_gen));

    let pending = residency.complete_release();
    assert_eq!(pending, Some(true));
    assert_eq!(residency.phase(), MainWindowPhase::Released);
    assert!(!residency.is_releasing_generation(release_gen));

    // complete_release フォールバック経路でも予約再表示が失われず CreateNew へ遷移できる
    assert_eq!(residency.begin_show_or_reopen(true), ShowAction::CreateNew);
    residency.abort_create();
    assert_eq!(residency.phase(), MainWindowPhase::Released);
    let _ = residency.enter_visible().expect("enter visible");
    let explicit_gen = residency
        .begin_explicit_release()
        .expect("begin explicit release");
    assert!(residency.is_releasing_generation(explicit_gen));
    assert_eq!(
        residency.begin_show_or_reopen(true),
        ShowAction::QueuedAfterRelease
    );
    // destroy 失敗フォールバックを模擬: 世代一致確認後に complete_release() で予約を取り出して再生成へ渡す
    assert!(residency.is_releasing_generation(explicit_gen));
    let fallback_reopen = residency.complete_release();
    assert_eq!(fallback_reopen, Some(true));
    assert_eq!(
        residency.begin_show_or_reopen(fallback_reopen.unwrap()),
        ShowAction::CreateNew
    );
    let _ = residency.complete_create();
    assert_eq!(residency.phase(), MainWindowPhase::Visible);

    // 0 秒設定時の即時破棄フロー
    let immediate = WindowResidency::new(0);
    assert_eq!(immediate.idle_release_secs(), 0);
    let _ = immediate.enter_visible().expect("immediate visible");
    assert!(immediate.begin_explicit_release().is_some());
    assert_eq!(immediate.phase(), MainWindowPhase::Releasing);
    assert!(immediate.begin_explicit_release().is_none());
    assert!(immediate.enter_hidden_warm().is_none());
    assert_eq!(immediate.complete_release(), None);
    assert_eq!(immediate.phase(), MainWindowPhase::Released);
}

#[test]
fn cached_bootstrap_if_disk_matches_requires_matching_json_and_token() {
    let tmp = TempDirGuard::new("cache-disk-match");
    let state = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );

    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    let cfg = NexumBootstrapConfig {
        daemon_http_url: "http://127.0.0.1:47820".to_owned(),
        daemon_ws_url: "ws://127.0.0.1:47820/ws".to_owned(),
        auth_token: "token-match-0123456789".to_owned(),
        launched_at_epoch_ms: None,
    };
    state.store_bootstrap(cfg.clone(), false);

    let write_meta = |http_url: &str, ws_url: &str| {
        let info = DaemonRuntimeInfo {
            pid: 1234,
            port: 47820,
            http_url: http_url.to_owned(),
            ws_url: ws_url.to_owned(),
            token_path: token_path.to_string_lossy().into_owned(),
            version: simver().to_owned(),
        };
        let text = serde_json::to_string(&info).expect("serialize daemon info");
        fs::write(&json_path, text).expect("write daemon.json");
    };

    // すべて一致時は Some を返す
    fs::write(&token_path, &cfg.auth_token).expect("write token");
    write_meta(&cfg.daemon_http_url, &cfg.daemon_ws_url);
    let matched = state
        .cached_bootstrap_if_disk_matches()
        .expect("matching json and token must return Some");
    assert_eq!(matched.daemon_http_url, cfg.daemon_http_url);
    assert_eq!(matched.daemon_ws_url, cfg.daemon_ws_url);
    assert_eq!(matched.auth_token, cfg.auth_token);
    assert!(matched.launched_at_epoch_ms.is_some());

    // トークン変更時は None
    fs::write(&token_path, "token-other-9999999999").expect("write changed token");
    assert!(state.cached_bootstrap_if_disk_matches().is_none());
    fs::write(&token_path, &cfg.auth_token).expect("restore token");

    // 別ポートに書き換わった daemon.json で None
    write_meta("http://127.0.0.1:47821", "ws://127.0.0.1:47821/ws");
    assert!(state.cached_bootstrap_if_disk_matches().is_none());
    write_meta(&cfg.daemon_http_url, &cfg.daemon_ws_url);
    assert!(state.cached_bootstrap_if_disk_matches().is_some());

    // daemon.json 削除済み・daemon.token のみ残存時は None
    fs::remove_file(&json_path).expect("remove daemon.json");
    assert!(state.cached_bootstrap_if_disk_matches().is_none());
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

    let tmp = TempDirGuard::new("exit-disp");
    let state = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );

    assert_eq!(
        state.exit_disposition(),
        ExitDisposition::PreventAndStayResident
    );
    state.request_explicit_exit();
    assert_eq!(state.exit_disposition(), ExitDisposition::AllowExit);

    // daemon_spawned は一度 true になったら後の更新で false に戻らない
    let dummy_cfg = NexumBootstrapConfig {
        daemon_http_url: "http://127.0.0.1:1".to_owned(),
        daemon_ws_url: "ws://127.0.0.1:1/ws".to_owned(),
        auth_token: "dummy".to_owned(),
        launched_at_epoch_ms: None,
    };
    assert!(!state.daemon_spawned());
    state.store_bootstrap(dummy_cfg.clone(), true);
    assert!(state.daemon_spawned());
    state.store_bootstrap(dummy_cfg, false);
    assert!(state.daemon_spawned());
}

#[test]
fn bench_state_matches_reopen_seq_and_serializes_json_line() {
    let bench = BenchState::start_cold(Instant::now());
    assert!(bench.is_enabled());

    let cold_ms = bench
        .record_ui_ready(Some(1_700_000_000_123))
        .expect("cold start recorded");
    assert!(bench.record_ui_ready(Some(1_700_000_000_124)).is_none());

    bench.begin_warm_reopen(Instant::now(), 2);
    // 不一致の reopen_seq は無視される
    assert!(
        bench
            .record_warm_ready(1, Some(1_700_000_000_200))
            .is_none()
    );
    assert!(
        bench
            .record_warm_ready(3, Some(1_700_000_000_201))
            .is_none()
    );
    let warm_ms = bench
        .record_warm_ready(2, Some(1_700_000_000_456))
        .expect("warm reopen recorded");
    // 完了後の重複呼び出しも無視される
    assert!(
        bench
            .record_warm_ready(2, Some(1_700_000_000_500))
            .is_none()
    );

    let timings = bench.timings();
    assert_eq!(timings.cold_start_ms, Some(cold_ms));
    assert_eq!(timings.warm_reopen_ms, Some(warm_ms));
    assert_eq!(timings.last_ui_ready_epoch_ms, Some(1_700_000_000_123));
    assert_eq!(timings.last_warm_ready_epoch_ms, Some(1_700_000_000_456));

    let report = StartupBenchReport {
        cold_start_ms: cold_ms,
        warm_reopen_ms: warm_ms,
        daemon_spawned: true,
        stage2_release_ms: 42,
        webview_released: true,
    };
    let line = report.to_json_line().expect("serialize report");
    assert!(!line.contains('\n'));
    let parsed: serde_json::Value = serde_json::from_str(&line).expect("parse report JSON");
    assert_eq!(parsed["cold_start_ms"], cold_ms);
    assert_eq!(parsed["warm_reopen_ms"], warm_ms);
    assert_eq!(parsed["daemon_spawned"], true);
    assert_eq!(parsed["stage2_release_ms"], 42);
    assert_eq!(parsed["webview_released"], true);
}

#[tokio::test]
async fn runtime_state_redetects_token_after_external_daemon_restart() {
    let tmp = TempDirGuard::new("external-restart");
    let state = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );

    // 1 台目のデーモンを起動して初回キャッシュを取得
    let first = start_test_daemon(ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path.clone(),
        heartbeat_interval: Duration::from_secs(30),
    })
    .await
    .expect("start first daemon");
    let first_token = first.token.clone();

    let boot1 = state
        .get_or_refresh_bootstrap(false)
        .await
        .expect("bootstrap first daemon");
    assert_eq!(boot1.auth_token, first_token);
    assert!(state.cached_bootstrap_if_disk_matches().is_some());

    // 外部再起動をシミュレート（1 台目停止 → 2 台目起動で新トークン生成）
    let _ = shutdown_daemon(&boot1).await.expect("shutdown first");
    tokio::time::timeout(Duration::from_secs(3), first.wait())
        .await
        .expect("first daemon wait timed out")
        .expect("first daemon exited with error");

    let second = start_test_daemon(ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path.clone(),
        heartbeat_interval: Duration::from_secs(30),
    })
    .await
    .expect("start second daemon");
    let second_token = second.token.clone();
    assert_ne!(first_token, second_token);

    // ディスク上のトークンが変わっているため同期注入キャッシュは None を返す
    assert!(state.cached_bootstrap_if_disk_matches().is_none());

    // refresh = true で新トークンを再検出してキャッシュ更新する
    let boot2 = state
        .get_or_refresh_bootstrap(true)
        .await
        .expect("refresh bootstrap for second daemon");
    assert_eq!(boot2.auth_token, second_token);
    assert!(state.cached_bootstrap_if_disk_matches().is_some());

    let latest = state
        .latest_bootstrap_for_shutdown()
        .await
        .expect("latest bootstrap");
    assert_eq!(latest.auth_token, second_token);

    let _ = shutdown_daemon(&latest).await.expect("shutdown second");
    tokio::time::timeout(Duration::from_secs(3), second.wait())
        .await
        .expect("second daemon wait timed out")
        .expect("second daemon exited with error");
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

    let running = start_test_daemon(cfg).await.expect("start_daemon");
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

fn find_daemon_binary_by_name(exe_name: &str) -> Option<PathBuf> {
    let current_exe = std::env::current_exe().expect("current_exe");
    for ancestor in current_exe.ancestors().skip(1) {
        let candidate = ancestor.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let target = PathBuf::from(target_dir);
        for profile in ["debug", "release"] {
            let candidate = target.join(profile).join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let manifest_candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(exe_name);
    if manifest_candidate.is_file() {
        return Some(manifest_candidate);
    }

    None
}

fn find_daemon_binary(exe_name: &str) -> PathBuf {
    #[cfg(target_os = "windows")]
    const FALLBACK_NAME: &str = "nexumd.exe";
    #[cfg(not(target_os = "windows"))]
    const FALLBACK_NAME: &str = "nexumd";

    if let Some(found) = find_daemon_binary_by_name(exe_name) {
        return found;
    }
    if exe_name != FALLBACK_NAME
        && let Some(found) = find_daemon_binary_by_name(FALLBACK_NAME)
    {
        return found;
    }

    let current_exe = std::env::current_exe().expect("current_exe");
    panic!(
        "could not locate built daemon binary '{exe_name}' (or fallback '{FALLBACK_NAME}') near {} (run `cargo build -p nexumd` first)",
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

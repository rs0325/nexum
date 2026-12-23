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
    ensure_daemon_running_with_binary, fetch_health, shutdown_daemon, stop_running_daemon_and_wait,
    try_connect_existing,
};
use nexum_desktop::dialog::{
    DialogBusyGuard, DialogFileFilterInput, DialogState, MAX_DIALOG_FILTERS,
    MAX_EXTENSIONS_PER_FILTER, PickPathResult, normalize_picked_file_path,
    resolve_initial_dialog_dir, sanitize_dialog_filters,
};
use nexum_desktop::state::{
    AppRuntimeState, DEFAULT_IDLE_RELEASE_SECS, ExitDisposition, MainWindowPhase, ShowAction,
    WindowResidency, exit_disposition, parse_cli_args,
};
use nexum_desktop::updater::{
    CheckFetchOutcome, UpdaterCoordinator, UpdaterPhase, UpdaterStateSnapshot,
    validate_https_public_url, validate_minisign_pubkey, validate_minisign_signature,
};
use nexum_desktop::window::{
    build_initialization_script, build_updater_state_push_script, is_allowed_webview_url,
};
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
    assert_eq!(
        conf["bundle"]["macOS"]["signingIdentity"].as_str(),
        Some("-"),
        "base tauri.conf.json must enable ad-hoc macOS bundle signing so CodeResources is sealed"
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
    assert!(null_script.contains("window.__NEXUM_UPDATER__ = {"));
    assert!(null_script.contains("window.__NEXUM_TRIGGER_UPDATER_STATE__ = function(snapshot)"));
    assert!(null_script.contains("updater_get_state"));
    assert!(null_script.contains("check: function(opts)"));
    assert!(null_script.contains("updater_check"));
    assert!(null_script.contains("silent: !!(opts && opts.silent)"));
    assert!(null_script.contains("updater_download_and_install"));
    assert!(null_script.contains("Promise.reject(new Error(\"tauri invoke unavailable\"))"));
    assert!(!null_script.contains("return Promise.resolve(null);"));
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
    let _ = shutdown_daemon(&boot1, false)
        .await
        .expect("shutdown first");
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

    let _ = shutdown_daemon(&latest, false)
        .await
        .expect("shutdown second");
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

    let shutdown_resp = shutdown_daemon(&session.bootstrap, false)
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

    let shutdown_resp = shutdown_daemon(&session.bootstrap, false)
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

#[test]
fn validate_https_public_url_enforces_https_and_blocks_ssrf_targets() {
    // 本番モードで許可される公開 HTTPS URL
    let allowed = [
        "https://github.com/rs0325/nexum/releases/latest/download/latest.json",
        "https://objects.githubusercontent.com/release/app.exe",
        "https://93.184.216.34/latest.json",
        "https://[2606:2800:220:1:248:1893:25c8:1946]/latest.json",
    ];
    for raw in allowed {
        let url = tauri::Url::parse(raw).expect("valid url");
        assert!(
            validate_https_public_url(&url, false).is_ok(),
            "should allow public https url: {raw}"
        );
    }

    // 本番モードで必ず拒否すべき危険 URL
    let denied = [
        "http://github.com/rs0325/nexum/releases/latest/download/latest.json",
        "https://user:pass@github.com/latest.json",
        "https://user@github.com/latest.json",
        "https://localhost/latest.json",
        "https://sub.localhost/latest.json",
        "https://localhost./latest.json",
        "https://127.0.0.1/latest.json",
        "https://127.0.0.2:8443/latest.json",
        "https://10.0.0.1/latest.json",
        "https://172.16.0.1/latest.json",
        "https://192.168.1.1/latest.json",
        "https://169.254.169.254/latest/meta-data/",
        "https://0.0.0.0/latest.json",
        "https://100.64.0.1/latest.json",
        "https://[::1]/latest.json",
        "https://[::]/latest.json",
        "https://[fc00::1]/latest.json",
        "https://[fd12:3456:789a::1]/latest.json",
        "https://[fe80::1]/latest.json",
        "https://[::ffff:127.0.0.1]/latest.json",
        "https://[::ffff:10.0.0.1]/latest.json",
        "https://[::ffff:93.184.216.34]/latest.json",
        "file:///etc/passwd",
    ];
    for raw in denied {
        let url = tauri::Url::parse(raw).expect("valid url");
        assert!(
            validate_https_public_url(&url, false).is_err(),
            "should deny unsafe url in production mode: {raw}"
        );
    }

    // テスト専用ループバック許可モードでも、非ループバック http:// や userinfo は拒否する
    let loopback_ok = [
        "http://127.0.0.1:18080/latest.json",
        "http://localhost:18080/latest.json",
        "http://[::1]:18080/latest.json",
    ];
    for raw in loopback_ok {
        let url = tauri::Url::parse(raw).expect("valid url");
        assert!(
            validate_https_public_url(&url, true).is_ok(),
            "should allow loopback in test mode: {raw}"
        );
    }

    let still_denied = [
        "http://example.com/latest.json",
        "http://10.0.0.1/latest.json",
        "http://user:pass@127.0.0.1:18080/latest.json",
    ];
    for raw in still_denied {
        let url = tauri::Url::parse(raw).expect("valid url");
        assert!(
            validate_https_public_url(&url, true).is_err(),
            "should deny non-loopback or userinfo even in test mode: {raw}"
        );
    }
}

#[test]
fn updater_state_snapshot_matches_json_contract_and_escapes_push_script() {
    let phases = [
        (UpdaterPhase::Disabled, "\"disabled\""),
        (UpdaterPhase::Idle, "\"idle\""),
        (UpdaterPhase::Checking, "\"checking\""),
        (UpdaterPhase::UpToDate, "\"up_to_date\""),
        (UpdaterPhase::Available, "\"available\""),
        (UpdaterPhase::Downloading, "\"downloading\""),
        (UpdaterPhase::Verifying, "\"verifying\""),
        (UpdaterPhase::ShuttingDownDaemon, "\"shutting_down_daemon\""),
        (UpdaterPhase::Installing, "\"installing\""),
        (UpdaterPhase::Restarting, "\"restarting\""),
        (UpdaterPhase::Error, "\"error\""),
    ];
    for (phase, expected_json) in phases {
        assert_eq!(
            serde_json::to_string(&phase).expect("serialize phase"),
            expected_json
        );
    }

    let snapshot = UpdaterStateSnapshot {
        enabled: true,
        can_auto_install: false,
        status: UpdaterPhase::Available,
        current_version: "1.1.0".to_owned(),
        available_version: Some("1.2.0".to_owned()),
        release_notes: Some("notes </script>\u{2028}\u{2029} <ok>".to_owned()),
        pub_date: Some("2026-01-01T00:00:00Z".to_owned()),
        downloaded_bytes: 512,
        total_bytes: Some(2048),
        error_message: None,
        checked_at_epoch_ms: Some(1_700_000_000_000),
    };

    let value = serde_json::to_value(&snapshot).expect("serialize snapshot");
    assert_eq!(value["enabled"], true);
    assert_eq!(value["canAutoInstall"], false);
    assert_eq!(value["status"], "available");
    assert_eq!(value["currentVersion"], "1.1.0");
    assert_eq!(value["availableVersion"], "1.2.0");
    assert_eq!(value["pubDate"], "2026-01-01T00:00:00Z");
    assert_eq!(value["downloadedBytes"], 512);
    assert_eq!(value["totalBytes"], 2048);
    assert!(value["errorMessage"].is_null());
    assert_eq!(value["checkedAtEpochMs"], 1_700_000_000_000u64);

    let push_script = build_updater_state_push_script(&snapshot).expect("build push script");
    assert!(push_script.contains("window.__NEXUM_TRIGGER_UPDATER_STATE__"));
    assert!(!push_script.contains("</script>"));
    assert!(push_script.contains("\\u003c/script\\u003e"));
    assert!(push_script.contains("\\u2028"));
    assert!(push_script.contains("\\u2029"));

    // BrandConfig でアップデータ未構成時は Disabled になる
    let disabled_brand = BrandConfig {
        app_name: "TestApp".to_owned(),
        cli_name: "testapp".to_owned(),
        daemon_name: "testappd".to_owned(),
        bundle_identifier: "com.example.testapp".to_owned(),
        repo_url: "https://example.com/testapp".to_owned(),
        data_dir_name: "testapp".to_owned(),
        default_daemon_port: 47820,
        updater_pubkey: None,
        updater_endpoint: None,
    };
    let coord = UpdaterCoordinator::new(disabled_brand);
    let init_snap = coord.snapshot();
    assert!(!init_snap.enabled);
    assert_eq!(init_snap.status, UpdaterPhase::Disabled);
    assert_eq!(init_snap.current_version, manifest_version());

    // explicit_exit 解除とキャッシュクリアのロールバック操作を検証
    let tmp = TempDirGuard::new("updater-state-rollback");
    let state = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    state.request_explicit_exit();
    assert_eq!(state.exit_disposition(), ExitDisposition::AllowExit);
    state.cancel_explicit_exit();
    assert_eq!(
        state.exit_disposition(),
        ExitDisposition::PreventAndStayResident
    );
    state.store_bootstrap(
        NexumBootstrapConfig {
            daemon_http_url: "http://127.0.0.1:47820".to_owned(),
            daemon_ws_url: "ws://127.0.0.1:47820/ws".to_owned(),
            auth_token: "tok123".to_owned(),
            launched_at_epoch_ms: None,
        },
        false,
    );
    assert!(state.bootstrap_snapshot().is_some());
    state.clear_cached_bootstrap();
    assert!(state.bootstrap_snapshot().is_none());
}

#[test]
fn minisign_signature_validation_accepts_valid_and_rejects_tampered_or_mismatched() {
    // テスト専用の使い捨て Minisign 公開鍵・バージョン付き署名ベクタ（`tauri signer` 形式、payload="test", version="2.0.0"）
    let test_pubkey_b64 = encode_std_base64(
        b"untrusted comment: minisign public key: A49EF4746FA6E6D7\n\
RWTX5qZvdPSepDGWg2bz8n6ArQnBMwgQK1geVosorcbLzcunD+KJ+cYe",
    );
    let other_pubkey_b64 = encode_std_base64(
        b"untrusted comment: minisign public key E7620F1842B4E81F\n\
RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3",
    );
    let valid_sig_b64 = encode_std_base64(
        b"untrusted comment: signature from tauri secret key\n\
RUTX5qZvdPSepPF2zsjvP/L/TQtBLRnWRvaq+4omK1UEugtQp/USrGiI1v762sDy3id3aor7bRC9ETyeot6lMHHrWoZ5hjUM1Qc=\n\
trusted comment: timestamp:1791649051\tfile:payload\tversion:2.0.0\n\
DDq2CLOEl5cQmC2eJRHlnZPVViOZsu1CjpPKQoei4A/XBfkDqGO0B+QMrcrHgEQ5qV3mne75tdFWhJpqUXh9AA==",
    );
    let unversioned_sig_b64 = encode_std_base64(
        b"untrusted comment: signature from minisign secret key\n\
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n\
trusted comment: timestamp:1633700835\tfile:test\tprehashed\n\
wLMDjy9FLAuxZ3q4NlEvkgtyhrr0gtTu6KC4KBJdITbbOeAi1zBIYo0v4iTgt8jJpIidRJnp94ABQkJAgAooBQ==",
    );

    assert!(validate_minisign_pubkey(&test_pubkey_b64).is_ok());
    assert!(validate_minisign_pubkey("").is_err());
    assert!(validate_minisign_pubkey("not-valid-base64!!!").is_err());

    // 正当署名（バージョン一致・v 接頭辞許容）を受理
    assert!(validate_minisign_signature(&test_pubkey_b64, &valid_sig_b64, "2.0.0").is_ok());
    assert!(validate_minisign_signature(&test_pubkey_b64, &valid_sig_b64, "v2.0.0").is_ok());

    // バージョン不一致署名を拒否（ダウングレード防止）
    assert!(validate_minisign_signature(&test_pubkey_b64, &valid_sig_b64, "2.1.0").is_err());

    // 鍵 ID 不一致署名を拒否
    assert!(validate_minisign_signature(&other_pubkey_b64, &valid_sig_b64, "2.0.0").is_err());

    // バージョン記載欠落署名を拒否
    assert!(validate_minisign_signature(&other_pubkey_b64, &unversioned_sig_b64, "2.0.0").is_err());

    // 改ざん・不正フォーマット署名を拒否
    assert!(validate_minisign_signature(&test_pubkey_b64, "!!!corrupted!!!", "2.0.0").is_err());
    let truncated_sig = encode_std_base64(b"untrusted comment: short\nAAAA");
    assert!(validate_minisign_signature(&test_pubkey_b64, &truncated_sig, "2.0.0").is_err());
}

fn encode_std_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[tokio::test]
async fn stop_running_daemon_and_wait_stops_running_and_returns_false_when_absent() {
    let empty_tmp = TempDirGuard::new("stop-absent");
    let stopped =
        stop_running_daemon_and_wait(&empty_tmp.path, None, false, Duration::from_secs(2))
            .await
            .expect("absent daemon must return Ok(false)");
    assert!(!stopped);

    let tmp = TempDirGuard::new("stop-running");
    let running = start_test_daemon(ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path.clone(),
        heartbeat_interval: Duration::from_secs(30),
    })
    .await
    .expect("start_test_daemon");

    let stopped = stop_running_daemon_and_wait(&tmp.path, None, false, Duration::from_secs(5))
        .await
        .expect("stop_running_daemon_and_wait should succeed");
    assert!(stopped);
    assert!(
        !tmp.path.join("daemon.json").exists(),
        "daemon.json must be removed after stop_running_daemon_and_wait"
    );

    tokio::time::timeout(Duration::from_secs(3), running.wait())
        .await
        .expect("daemon wait timed out")
        .expect("daemon exited with error");

    // 停止完了後に再呼び出しすると Ok(false)
    let stopped_again =
        stop_running_daemon_and_wait(&tmp.path, None, false, Duration::from_secs(2))
            .await
            .expect("already stopped daemon must return Ok(false)");
    assert!(!stopped_again);
}

/// モック HTTP サーバー用に、ヘッダ終端（`\r\n\r\n`）および `Content-Length` 分のボディを完読する。
async fn read_mock_http_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt;

    const MAX_MOCK_REQUEST_BYTES: usize = 64 * 1024;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let mut header_end: Option<usize> = None;
    let mut expected_total_len: Option<usize> = None;

    loop {
        if let Some(total_len) = expected_total_len
            && buf.len() >= total_len
        {
            break;
        }
        if buf.len() >= MAX_MOCK_REQUEST_BYTES {
            return None;
        }

        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);

        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let body_start = pos + 4;
            let header_text = String::from_utf8_lossy(&buf[..pos]);
            let content_length = header_text
                .lines()
                .skip(1)
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.trim().eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            let total_len = body_start.checked_add(content_length)?;
            if total_len > MAX_MOCK_REQUEST_BYTES {
                return None;
            }
            header_end = Some(pos);
            expected_total_len = Some(total_len);
        }
    }

    let total_len = expected_total_len?;
    if buf.len() < total_len {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..total_len]).into_owned())
}

#[tokio::test]
async fn outdated_daemon_is_gracefully_swapped_to_new_version_on_same_port() {
    use std::sync::atomic::AtomicBool;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let brand = BrandConfig::load();
    let binary_path = find_daemon_binary(&brand.daemon_binary_name());
    let tmp = TempDirGuard::new("version-swap");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for mock old daemon");
    let port = listener.local_addr().expect("local addr").port();
    let token = "old-version-daemon-token-012345";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write old token");

    let old_info = DaemonRuntimeInfo {
        pid: 999_999,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: "1.0".to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&old_info).expect("serialize old daemon info"),
    )
    .expect("write old daemon.json");

    let shutdown_called = Arc::new(AtomicBool::new(false));
    let shutdown_flag = Arc::clone(&shutdown_called);
    let captured_shutdown_payload = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let captured_payload_for_task = Arc::clone(&captured_shutdown_payload);
    let json_path_for_task = json_path.clone();
    let expected_auth = format!("authorization: bearer {token}");
    let expected_daemon_name = brand.daemon_name.clone();

    let mock_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = r#"{"status":"ok","version":"1.0","pid":999999,"uptime_ms":100}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            } else if req.starts_with("POST /api/rpc ")
                && req.to_ascii_lowercase().contains(&expected_auth)
                && req.contains("system.info")
            {
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"app_name":"Nexum","daemon_name":"{expected_daemon_name}","version":"1.0","pid":999999,"uptime_ms":100}}}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            } else if req.starts_with("POST /api/rpc ")
                && req.to_ascii_lowercase().contains(&expected_auth)
                && req.contains("system.shutdown")
            {
                let json_body = extract_mock_http_json_body(&req);
                *captured_payload_for_task.lock().expect("lock payload") = Some(json_body);
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"shutting_down":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
                shutdown_flag.store(true, Ordering::SeqCst);
                let _ = fs::remove_file(&json_path_for_task);
                break;
            } else {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        }
    });

    // 旧版（1.0）が同一ポートで稼働中の状態から、現行版（simver）へ自動入替する
    let session = ensure_daemon_running_with_binary(
        &binary_path,
        &tmp.path,
        Some(port),
        simver(),
        Duration::from_secs(5),
    )
    .await
    .expect("should swap outdated daemon and start new version on same port");

    mock_task.await.expect("mock task completed");
    assert!(
        shutdown_called.load(Ordering::SeqCst),
        "old daemon must receive system.shutdown"
    );
    let payload = captured_shutdown_payload
        .lock()
        .expect("lock payload")
        .clone()
        .expect("must capture system.shutdown JSON payload");
    assert_eq!(payload["method"], "system.shutdown");
    assert_eq!(
        payload["params"]["preserve_workers"], true,
        "VersionMismatch swap must send preserve_workers=true"
    );
    assert!(session.daemon_spawned);
    assert_eq!(
        session.bootstrap.daemon_http_url,
        format!("http://127.0.0.1:{port}")
    );

    let health = fetch_health(&session.bootstrap.daemon_http_url, Duration::from_secs(1))
        .await
        .expect("new daemon health");
    assert_eq!(health.status, "ok");
    assert_eq!(health.version, simver());

    let stopped = stop_running_daemon_and_wait(
        &tmp.path,
        Some(&session.bootstrap),
        false,
        Duration::from_secs(5),
    )
    .await
    .expect("stop swapped daemon");
    assert!(stopped);
}

#[tokio::test]
async fn outdated_daemon_swap_returns_timed_out_with_version_and_pid_details() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("version-swap-timeout");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    let token = "stuck-old-daemon-token-987654";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write token");

    let old_pid = 424_242u32;
    let old_info = DaemonRuntimeInfo {
        pid: old_pid,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: "0.9".to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&old_info).expect("serialize old daemon info"),
    )
    .expect("write daemon.json");

    // system.shutdown を受けても終了せず /health を返し続けるスタックモック
    let expected_daemon_name = BrandConfig::load().daemon_name;
    let stuck_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = r#"{"status":"ok","version":"0.9","pid":424242,"uptime_ms":100}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") && req.contains("system.info") {
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"app_name":"Nexum","daemon_name":"{expected_daemon_name}","version":"0.9","pid":424242,"uptime_ms":100}}}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") {
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"shutting_down":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
            let _ = stream.flush().await;
        }
    });

    let err = ensure_daemon_running_with_binary(
        std::path::Path::new("nonexistent-nexumd-binary"),
        &tmp.path,
        Some(port),
        simver(),
        Duration::from_millis(200),
    )
    .await
    .expect_err("stuck outdated daemon must fail with TimedOut");

    stuck_task.abort();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    let msg = err.to_string();
    assert!(
        msg.contains("0.9"),
        "error must include running_version: {msg}"
    );
    assert!(
        msg.contains(simver()),
        "error must include expected_version: {msg}"
    );
    assert!(
        msg.contains(&old_pid.to_string()),
        "error must include pid: {msg}"
    );
}

#[tokio::test]
async fn stop_running_daemon_waits_for_daemon_json_removal_when_shutdown_rpc_closes_early() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("stop-race-early-close");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    let token = "race-daemon-token-012345";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write token");

    let info = DaemonRuntimeInfo {
        pid: 313_370,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: simver().to_owned(),
    };
    fs::write(&json_path, serde_json::to_string(&info).expect("serialize")).expect("write json");

    let json_path_for_task = json_path.clone();
    let mock_task = tokio::spawn(async move {
        // 1 回目の /health は 200 OK
        if let Ok((mut stream, _)) = listener.accept().await
            && let Some(req) = read_mock_http_request(&mut stream).await
            && req.starts_with("GET /health ")
        {
            let body = format!(
                r#"{{"status":"ok","version":"{}","pid":313370,"uptime_ms":50}}"#,
                simver()
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.flush().await;
        }
        // 2 回目の POST /api/rpc は応答せず切断し（RPC 失敗を模擬）、リスナーを閉じた後に遅延して daemon.json を削除する
        if let Ok((mut stream, _)) = listener.accept().await {
            let _ = read_mock_http_request(&mut stream).await;
            drop(stream);
        }
        drop(listener);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = fs::remove_file(&json_path_for_task);
    });

    let stopped = stop_running_daemon_and_wait(&tmp.path, None, false, Duration::from_secs(3))
        .await
        .expect("should wait for daemon.json removal instead of failing early");
    assert!(stopped);
    assert!(!json_path.exists());
    mock_task.await.expect("mock task completed");
}

#[tokio::test]
async fn outdated_daemon_swap_preserves_non_timeout_error_kind() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("version-swap-http-500");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    let token = "err-kind-daemon-token-987654";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write token");

    let old_info = DaemonRuntimeInfo {
        pid: 515_151,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: "0.8".to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&old_info).expect("serialize"),
    )
    .expect("write json");

    let expected_daemon_name = BrandConfig::load().daemon_name;
    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = r#"{"status":"ok","version":"0.8","pid":515151,"uptime_ms":100}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") && req.contains("system.info") {
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"app_name":"Nexum","daemon_name":"{expected_daemon_name}","version":"0.8","pid":515151,"uptime_ms":100}}}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
            let _ = stream.flush().await;
        }
    });

    let err = ensure_daemon_running_with_binary(
        std::path::Path::new("nonexistent-nexumd-binary"),
        &tmp.path,
        Some(port),
        simver(),
        Duration::from_secs(2),
    )
    .await
    .expect_err("HTTP 500 on shutdown must fail without collapsing to TimedOut");

    server_task.abort();
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert!(err.to_string().contains("HTTP 500"));
}

/// モック HTTP リクエスト文字列から JSON ボディ部を抽出してパースする。
fn extract_mock_http_json_body(raw_req: &str) -> serde_json::Value {
    let (_, body) = raw_req
        .split_once("\r\n\r\n")
        .expect("HTTP request must contain header/body separator");
    serde_json::from_str(body).expect("HTTP request body must be valid JSON")
}

#[tokio::test]
async fn shutdown_daemon_sends_preserve_workers_flag_in_json_rpc_params() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    for preserve_workers in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port for shutdown payload test");
        let port = listener.local_addr().expect("local addr").port();
        let token = "shutdown-payload-test-token-012345";
        let expected_auth = format!("authorization: bearer {token}");

        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let req = read_mock_http_request(&mut stream)
                .await
                .expect("read mock HTTP request");
            assert!(req.starts_with("POST /api/rpc "));
            assert!(req.to_ascii_lowercase().contains(&expected_auth));
            let json_body = extract_mock_http_json_body(&req);

            let resp_body = r#"{"jsonrpc":"2.0","id":1,"result":{"shutting_down":true}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            stream
                .write_all(resp.as_bytes())
                .await
                .expect("write response");
            stream.flush().await.expect("flush response");
            json_body
        });

        let bootstrap = NexumBootstrapConfig {
            daemon_http_url: format!("http://127.0.0.1:{port}"),
            daemon_ws_url: format!("ws://127.0.0.1:{port}/ws"),
            auth_token: token.to_owned(),
            launched_at_epoch_ms: None,
        };

        let rpc_resp = shutdown_daemon(&bootstrap, preserve_workers)
            .await
            .expect("shutdown_daemon must succeed");
        assert!(rpc_resp.error.is_none());

        let received = server_task.await.expect("mock server completed");
        assert_eq!(received["jsonrpc"], "2.0");
        assert_eq!(received["method"], "system.shutdown");
        assert_eq!(received["params"]["preserve_workers"], preserve_workers);
    }
}

#[tokio::test]
async fn updater_handoff_sends_preserve_workers_true_and_triggers_recovery_on_install_failure() {
    use std::sync::atomic::AtomicBool;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("updater-handoff-uac-cancel");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for mock daemon");
    let port = listener.local_addr().expect("local addr").port();
    let token = "updater-handoff-daemon-token-987654";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write daemon.token");

    let info = DaemonRuntimeInfo {
        pid: 818_181,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: simver().to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&info).expect("serialize daemon.json"),
    )
    .expect("write daemon.json");

    let captured_payload = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let captured_payload_for_task = Arc::clone(&captured_payload);
    let json_path_for_task = json_path.clone();
    let expected_auth = format!("authorization: bearer {token}");

    let mock_daemon = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = format!(
                    r#"{{"status":"ok","version":"{}","pid":818181,"uptime_ms":250}}"#,
                    simver()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            } else if req.starts_with("POST /api/rpc ")
                && req.to_ascii_lowercase().contains(&expected_auth)
            {
                let json_body = extract_mock_http_json_body(&req);
                *captured_payload_for_task.lock().expect("lock payload") = Some(json_body);
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"shutting_down":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
                let _ = fs::remove_file(&json_path_for_task);
                break;
            }
        }
    });

    let brand = BrandConfig::load();
    let runtime_state = AppRuntimeState::new(
        brand.clone(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    runtime_state.store_bootstrap(
        NexumBootstrapConfig {
            daemon_http_url: info.http_url.clone(),
            daemon_ws_url: info.ws_url.clone(),
            auth_token: token.to_owned(),
            launched_at_epoch_ms: None,
        },
        false,
    );

    let coord = UpdaterCoordinator::new(brand);
    let mut emitted_phases = Vec::new();
    let restart_called = Arc::new(AtomicBool::new(false));
    let recovery_called = Arc::new(AtomicBool::new(false));
    let restart_flag = Arc::clone(&restart_called);
    let recovery_flag = Arc::clone(&recovery_called);

    // インストール失敗（Windows UAC キャンセル相当）を模擬する
    let final_snap = coord
        .execute_install_with_daemon_handoff(
            &runtime_state,
            Duration::from_secs(3),
            |snap| emitted_phases.push(snap.status),
            || Err("Windows UAC prompt cancelled by user".to_owned()),
            move || {
                restart_flag.store(true, Ordering::SeqCst);
            },
            move || {
                recovery_flag.store(true, Ordering::SeqCst);
            },
        )
        .await;

    mock_daemon.await.expect("mock daemon task completed");

    // 1. system.shutdown が preserve_workers = true で送信されたことを検証
    let payload = captured_payload
        .lock()
        .expect("lock payload")
        .clone()
        .expect("updater must send system.shutdown");
    assert_eq!(payload["method"], "system.shutdown");
    assert_eq!(
        payload["params"]["preserve_workers"], true,
        "updater Step 3 must stop daemon with preserve_workers=true"
    );

    // 2. 状態遷移とエラー詳細を検証
    assert_eq!(
        emitted_phases,
        vec![
            UpdaterPhase::ShuttingDownDaemon,
            UpdaterPhase::Installing,
            UpdaterPhase::Error,
        ]
    );
    assert_eq!(final_snap.status, UpdaterPhase::Error);
    assert!(
        final_snap
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("Windows UAC prompt cancelled by user")),
        "error message must include sanitized install failure reason: {:?}",
        final_snap.error_message
    );

    // 3. ロールバック再起動コールバックが呼ばれ、常駐状態が復帰・キャッシュがクリアされていることを検証
    assert!(
        !restart_called.load(Ordering::SeqCst),
        "restart must not be called when install fails"
    );
    assert!(
        recovery_called.load(Ordering::SeqCst),
        "daemon recovery callback must be invoked on install failure"
    );
    assert_eq!(
        runtime_state.exit_disposition(),
        ExitDisposition::PreventAndStayResident,
        "explicit exit must be cancelled on install failure"
    );
    assert!(
        runtime_state.bootstrap_snapshot().is_none(),
        "stale cached bootstrap must remain cleared for recovery refresh"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn updater_handoff_step3_timeout_rolls_back_and_unlocks_before_recovery() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("updater-handoff-step3-timeout");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for stuck mock daemon");
    let port = listener.local_addr().expect("local addr").port();
    let token = "updater-step3-timeout-token-012345";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write daemon.token");

    let info = DaemonRuntimeInfo {
        pid: 828_282,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: simver().to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&info).expect("serialize daemon.json"),
    )
    .expect("write daemon.json");

    // system.shutdown を受けても終了せず /health を返し続けるスタックモック
    let stuck_daemon = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = format!(
                    r#"{{"status":"ok","version":"{}","pid":828282,"uptime_ms":300}}"#,
                    simver()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") {
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"shutting_down":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
            let _ = stream.flush().await;
        }
    });

    let brand = BrandConfig::load();
    let runtime_state = Arc::new(AppRuntimeState::new(
        brand.clone(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    ));
    runtime_state.store_bootstrap(
        NexumBootstrapConfig {
            daemon_http_url: info.http_url.clone(),
            daemon_ws_url: info.ws_url.clone(),
            auth_token: token.to_owned(),
            launched_at_epoch_ms: None,
        },
        false,
    );

    let coord = UpdaterCoordinator::new(brand);
    let mut emitted_phases = Vec::new();
    let install_count = Arc::new(AtomicUsize::new(0));
    let restart_count = Arc::new(AtomicUsize::new(0));
    let recovery_count = Arc::new(AtomicUsize::new(0));
    let recovery_acquired_lock = Arc::new(AtomicBool::new(false));

    let install_counter = Arc::clone(&install_count);
    let restart_counter = Arc::clone(&restart_count);
    let recovery_counter = Arc::clone(&recovery_count);
    let recovery_lock_flag = Arc::clone(&recovery_acquired_lock);
    let state_for_recovery = Arc::clone(&runtime_state);
    let rt_handle = tokio::runtime::Handle::current();

    let final_snap = coord
        .execute_install_with_daemon_handoff(
            &runtime_state,
            Duration::from_millis(120),
            |snap| emitted_phases.push(snap.status),
            move || {
                install_counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move || {
                restart_counter.fetch_add(1, Ordering::SeqCst);
            },
            move || {
                recovery_counter.fetch_add(1, Ordering::SeqCst);
                // bootstrap_op_lock が解放済みであることをデッドロックせず獲得して証明する
                let acquired = std::thread::spawn(move || {
                    rt_handle.block_on(async move {
                        let guard = tokio::time::timeout(
                            Duration::from_secs(1),
                            state_for_recovery.lock_bootstrap_op(),
                        )
                        .await;
                        guard.is_ok()
                    })
                })
                .join()
                .expect("recovery lock probe thread must not panic");
                recovery_lock_flag.store(acquired, Ordering::SeqCst);
            },
        )
        .await;

    stuck_daemon.abort();

    assert_eq!(
        emitted_phases,
        vec![UpdaterPhase::ShuttingDownDaemon, UpdaterPhase::Error]
    );
    assert_eq!(final_snap.status, UpdaterPhase::Error);
    assert!(
        final_snap
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("failed to stop running daemon before install")),
        "error message must describe Step 3 failure: {:?}",
        final_snap.error_message
    );
    assert!(
        runtime_state.bootstrap_snapshot().is_none(),
        "cached bootstrap must be cleared on Step 3 failure"
    );
    assert_eq!(
        runtime_state.exit_disposition(),
        ExitDisposition::PreventAndStayResident,
        "residency must remain PreventAndStayResident on Step 3 failure"
    );
    assert_eq!(install_count.load(Ordering::SeqCst), 0);
    assert_eq!(restart_count.load(Ordering::SeqCst), 0);
    assert_eq!(recovery_count.load(Ordering::SeqCst), 1);
    assert!(
        recovery_acquired_lock.load(Ordering::SeqCst),
        "on_recovery must be invoked after bootstrap_op_lock is released"
    );
}

#[tokio::test]
async fn updater_handoff_install_success_transitions_to_restarting_and_allows_exit() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("updater-handoff-success");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for mock daemon");
    let port = listener.local_addr().expect("local addr").port();
    let token = "updater-handoff-success-token-012345";
    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, token).expect("write daemon.token");

    let info = DaemonRuntimeInfo {
        pid: 838_383,
        port,
        http_url: format!("http://127.0.0.1:{port}"),
        ws_url: format!("ws://127.0.0.1:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: simver().to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&info).expect("serialize daemon.json"),
    )
    .expect("write daemon.json");

    let captured_payload = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let captured_payload_for_task = Arc::clone(&captured_payload);
    let json_path_for_task = json_path.clone();
    let expected_auth = format!("authorization: bearer {token}");

    let mock_daemon = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = format!(
                    r#"{{"status":"ok","version":"{}","pid":838383,"uptime_ms":150}}"#,
                    simver()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            } else if req.starts_with("POST /api/rpc ")
                && req.to_ascii_lowercase().contains(&expected_auth)
            {
                let json_body = extract_mock_http_json_body(&req);
                *captured_payload_for_task.lock().expect("lock payload") = Some(json_body);
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"shutting_down":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
                let _ = fs::remove_file(&json_path_for_task);
                break;
            }
        }
    });

    let brand = BrandConfig::load();
    let runtime_state = AppRuntimeState::new(
        brand.clone(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    runtime_state.store_bootstrap(
        NexumBootstrapConfig {
            daemon_http_url: info.http_url.clone(),
            daemon_ws_url: info.ws_url.clone(),
            auth_token: token.to_owned(),
            launched_at_epoch_ms: None,
        },
        false,
    );

    let coord = UpdaterCoordinator::new(brand);
    let mut emitted_phases = Vec::new();
    let restart_count = Arc::new(AtomicUsize::new(0));
    let recovery_count = Arc::new(AtomicUsize::new(0));
    let restart_counter = Arc::clone(&restart_count);
    let recovery_counter = Arc::clone(&recovery_count);

    let final_snap = coord
        .execute_install_with_daemon_handoff(
            &runtime_state,
            Duration::from_secs(3),
            |snap| emitted_phases.push(snap.status),
            || Ok(()),
            move || {
                restart_counter.fetch_add(1, Ordering::SeqCst);
            },
            move || {
                recovery_counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;

    mock_daemon.await.expect("mock daemon task completed");

    let payload = captured_payload
        .lock()
        .expect("lock payload")
        .clone()
        .expect("updater must send system.shutdown");
    assert_eq!(payload["method"], "system.shutdown");
    assert_eq!(payload["params"]["preserve_workers"], true);

    assert_eq!(
        emitted_phases,
        vec![
            UpdaterPhase::ShuttingDownDaemon,
            UpdaterPhase::Installing,
            UpdaterPhase::Restarting,
        ]
    );
    assert_eq!(final_snap.status, UpdaterPhase::Restarting);
    assert_eq!(restart_count.load(Ordering::SeqCst), 1);
    assert_eq!(recovery_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime_state.exit_disposition(),
        ExitDisposition::AllowExit,
        "explicit exit must remain enabled after successful install"
    );
    assert!(runtime_state.bootstrap_snapshot().is_none());
}

#[tokio::test]
async fn updater_handoff_proceeds_when_daemon_json_and_fallback_bootstrap_are_absent() {
    use std::sync::atomic::AtomicUsize;

    let tmp = TempDirGuard::new("updater-handoff-no-daemon");
    assert!(!tmp.path.join("daemon.json").exists());

    // fallback_bootstrap == None かつ daemon.json 不在時は Ok(false) を返すことを直接検証する
    let stopped = stop_running_daemon_and_wait(&tmp.path, None, true, Duration::from_secs(1))
        .await
        .expect("absent daemon must return Ok(false)");
    assert!(!stopped);

    let brand = BrandConfig::load();
    let runtime_state = AppRuntimeState::new(
        brand.clone(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    assert!(runtime_state.bootstrap_snapshot().is_none());

    let coord = UpdaterCoordinator::new(brand);
    let mut emitted_phases = Vec::new();
    let install_count = Arc::new(AtomicUsize::new(0));
    let restart_count = Arc::new(AtomicUsize::new(0));
    let recovery_count = Arc::new(AtomicUsize::new(0));

    let install_counter = Arc::clone(&install_count);
    let restart_counter = Arc::clone(&restart_count);
    let recovery_counter = Arc::clone(&recovery_count);

    let final_snap = coord
        .execute_install_with_daemon_handoff(
            &runtime_state,
            Duration::from_secs(1),
            |snap| emitted_phases.push(snap.status),
            move || {
                install_counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move || {
                restart_counter.fetch_add(1, Ordering::SeqCst);
            },
            move || {
                recovery_counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;

    assert_eq!(
        emitted_phases,
        vec![
            UpdaterPhase::ShuttingDownDaemon,
            UpdaterPhase::Installing,
            UpdaterPhase::Restarting,
        ]
    );
    assert_eq!(final_snap.status, UpdaterPhase::Restarting);
    assert_eq!(install_count.load(Ordering::SeqCst), 1);
    assert_eq!(restart_count.load(Ordering::SeqCst), 1);
    assert_eq!(recovery_count.load(Ordering::SeqCst), 0);
    assert_eq!(runtime_state.exit_disposition(), ExitDisposition::AllowExit);
}

fn enabled_updater_test_brand() -> BrandConfig {
    let pubkey_b64 = encode_std_base64(
        b"untrusted comment: minisign public key: A49EF4746FA6E6D7\n\
RWTX5qZvdPSepDGWg2bz8n6ArQnBMwgQK1geVosorcbLzcunD+KJ+cYe",
    );
    BrandConfig {
        app_name: "TestApp".to_owned(),
        cli_name: "testapp".to_owned(),
        daemon_name: "testappd".to_owned(),
        bundle_identifier: "com.example.testapp".to_owned(),
        repo_url: "https://example.com/testapp".to_owned(),
        data_dir_name: "testapp".to_owned(),
        default_daemon_port: 47820,
        updater_pubkey: Some(pubkey_b64),
        updater_endpoint: Some(
            "https://example.com/releases/latest/download/latest.json".to_owned(),
        ),
    }
}

#[tokio::test]
async fn updater_silent_mode_preserves_state_on_failure_and_skips_when_busy() {
    use std::sync::atomic::AtomicUsize;

    let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_updater_test_brand());
    assert_eq!(coord.snapshot().status, UpdaterPhase::Idle);

    // 1. silent = true で初期 Idle から通信失敗 → Error に遷移せず Idle を維持
    let mut emitted = Vec::new();
    let idle_after_err = coord
        .check_with_fetcher(
            true,
            |_pk, _url| async { CheckFetchOutcome::TransientError("DNS lookup failed".to_owned()) },
            |s| emitted.push(s.status),
        )
        .await;
    assert_eq!(idle_after_err.status, UpdaterPhase::Idle);
    assert!(idle_after_err.error_message.is_none());
    assert!(emitted.is_empty());

    // 2. silent = true で更新検出成功 → Checking を挟まず Available + pending_update 保持
    let available = coord
        .check_with_fetcher(
            true,
            |_pk, _url| async {
                CheckFetchOutcome::Available {
                    update: "pkg-1.4.0".to_owned(),
                    available_version: "1.4.0".to_owned(),
                    release_notes: Some("v1.4 notes".to_owned()),
                    pub_date: Some("2026-07-01T00:00:00Z".to_owned()),
                }
            },
            |s| emitted.push(s.status),
        )
        .await;
    assert_eq!(emitted, vec![UpdaterPhase::Available]);
    assert_eq!(available.status, UpdaterPhase::Available);
    assert_eq!(available.available_version.as_deref(), Some("1.4.0"));
    assert_eq!(
        coord.pending_update_snapshot().as_deref(),
        Some("pkg-1.4.0")
    );

    // 3. silent = true で既存 Available + pending_update がある状態で通信失敗 → 完全維持
    emitted.clear();
    let preserved = coord
        .check_with_fetcher(
            true,
            |_pk, _url| async { CheckFetchOutcome::TransientError("request timed out".to_owned()) },
            |s| emitted.push(s.status),
        )
        .await;
    assert!(emitted.is_empty());
    assert_eq!(preserved, available);
    assert_eq!(
        coord.pending_update_snapshot().as_deref(),
        Some("pkg-1.4.0")
    );

    // 4. silent = true で Installing 進行中 → ネットワーク確認をスキップして現在状態を維持
    coord.set_phase_for_test(UpdaterPhase::Installing);
    let fetch_count = AtomicUsize::new(0);
    let skipped = coord
        .check_with_fetcher(
            true,
            |_pk, _url| {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                async { CheckFetchOutcome::UpToDate }
            },
            |s| emitted.push(s.status),
        )
        .await;
    assert_eq!(fetch_count.load(Ordering::SeqCst), 0);
    assert!(emitted.is_empty());
    assert_eq!(skipped.status, UpdaterPhase::Installing);
    assert_eq!(
        coord.pending_update_snapshot().as_deref(),
        Some("pkg-1.4.0")
    );

    // 5. silent = false（手動確認）で通信失敗 → 従来どおり Checking -> Error 遷移
    coord.set_phase_for_test(UpdaterPhase::Idle);
    let manual_err = coord
        .check_with_fetcher(
            false,
            |_pk, _url| async {
                CheckFetchOutcome::TransientError("HTTP 502 Bad Gateway".to_owned())
            },
            |s| emitted.push(s.status),
        )
        .await;
    assert_eq!(emitted, vec![UpdaterPhase::Checking, UpdaterPhase::Error]);
    assert_eq!(manual_err.status, UpdaterPhase::Error);
    assert!(
        manual_err
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("HTTP 502 Bad Gateway"))
    );

    // 6. silent = false でセキュリティエラー時は pending_update が確実に破棄される
    emitted.clear();
    let sec_err = coord
        .check_with_fetcher(
            false,
            |_pk, _url| async { CheckFetchOutcome::SecurityError("signature mismatch".to_owned()) },
            |s| emitted.push(s.status),
        )
        .await;
    assert_eq!(emitted, vec![UpdaterPhase::Checking, UpdaterPhase::Error]);
    assert_eq!(sec_err.status, UpdaterPhase::Error);
    assert!(coord.pending_update_snapshot().is_none());

    // 7. silent = true で最新応答（UpToDate）を受けた場合は前回の手動 Error からも回復する
    emitted.clear();
    let up_to_date = coord
        .check_with_fetcher(
            true,
            |_pk, _url| async { CheckFetchOutcome::UpToDate },
            |s| emitted.push(s.status),
        )
        .await;
    assert_eq!(emitted, vec![UpdaterPhase::UpToDate]);
    assert_eq!(up_to_date.status, UpdaterPhase::UpToDate);
    assert!(up_to_date.error_message.is_none());
}

#[tokio::test]
async fn updater_concurrent_silent_checks_skip_second_without_blocking() {
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_updater_test_brand());
    let entered_first = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let fetch_calls = Arc::new(AtomicUsize::new(0));

    let mut emitted_first = Vec::new();
    let mut emitted_second = Vec::new();

    let first = {
        let entered_first = Arc::clone(&entered_first);
        let release_first = Arc::clone(&release_first);
        let fetch_calls = Arc::clone(&fetch_calls);
        coord.check_with_fetcher(
            true,
            move |_pk, _url| {
                fetch_calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    entered_first.notify_one();
                    release_first.notified().await;
                    CheckFetchOutcome::Available {
                        update: "silent-pkg-1.5.0".to_owned(),
                        available_version: "1.5.0".to_owned(),
                        release_notes: Some("Release 1.5".to_owned()),
                        pub_date: Some("2026-08-01T00:00:00Z".to_owned()),
                    }
                }
            },
            |s| emitted_first.push(s.status),
        )
    };

    let second = async {
        entered_first.notified().await;
        let fetch_calls = Arc::clone(&fetch_calls);
        let snap = coord
            .check_with_fetcher(
                true,
                move |_pk, _url| {
                    fetch_calls.fetch_add(1, Ordering::SeqCst);
                    async { CheckFetchOutcome::UpToDate }
                },
                |s| emitted_second.push(s.status),
            )
            .await;
        // 2 回目がロック待機せず即時リターンした後に 1 回目を解放する（待機していればタイムアウトする）
        release_first.notify_one();
        snap
    };

    let (snap_first, snap_second) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(first, second)
    })
    .await
    .expect("concurrent silent checks must not deadlock");

    assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    assert!(emitted_second.is_empty());
    assert_eq!(snap_second.status, UpdaterPhase::Idle);
    assert_eq!(emitted_first, vec![UpdaterPhase::Available]);
    assert_eq!(snap_first.status, UpdaterPhase::Available);
    assert_eq!(snap_first.available_version.as_deref(), Some("1.5.0"));
    assert_eq!(
        coord.pending_update_snapshot().as_deref(),
        Some("silent-pkg-1.5.0")
    );
}

#[tokio::test]
async fn updater_silent_check_skips_immediately_while_manual_check_is_in_flight() {
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_updater_test_brand());
    let entered_manual = Arc::new(Notify::new());
    let release_manual = Arc::new(Notify::new());
    let silent_fetch_calls = Arc::new(AtomicUsize::new(0));

    let mut emitted_manual = Vec::new();
    let mut emitted_silent = Vec::new();

    let manual = {
        let entered_manual = Arc::clone(&entered_manual);
        let release_manual = Arc::clone(&release_manual);
        coord.check_with_fetcher(
            false,
            move |_pk, _url| async move {
                entered_manual.notify_one();
                release_manual.notified().await;
                CheckFetchOutcome::Available {
                    update: "manual-pkg-1.6.0".to_owned(),
                    available_version: "1.6.0".to_owned(),
                    release_notes: Some("Manual 1.6".to_owned()),
                    pub_date: Some("2026-09-01T00:00:00Z".to_owned()),
                }
            },
            |s| emitted_manual.push(s.status),
        )
    };

    let silent = async {
        entered_manual.notified().await;
        let silent_fetch_calls = Arc::clone(&silent_fetch_calls);
        let snap = coord
            .check_with_fetcher(
                true,
                move |_pk, _url| {
                    silent_fetch_calls.fetch_add(1, Ordering::SeqCst);
                    async { CheckFetchOutcome::UpToDate }
                },
                |s| emitted_silent.push(s.status),
            )
            .await;
        // 手動確認のネットワーク待機中にサイレント確認が即スキップされたことを解放順序で証明する
        release_manual.notify_one();
        snap
    };

    let (manual_snap, silent_snap) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(manual, silent)
    })
    .await
    .expect("silent check during manual check must not deadlock");

    assert_eq!(silent_fetch_calls.load(Ordering::SeqCst), 0);
    assert!(emitted_silent.is_empty());
    assert_eq!(silent_snap.status, UpdaterPhase::Checking);
    assert_eq!(
        emitted_manual,
        vec![UpdaterPhase::Checking, UpdaterPhase::Available]
    );
    assert_eq!(manual_snap.status, UpdaterPhase::Available);
    assert_eq!(manual_snap.available_version.as_deref(), Some("1.6.0"));
    assert_eq!(coord.snapshot().status, UpdaterPhase::Available);
    assert_eq!(
        coord.pending_update_snapshot().as_deref(),
        Some("manual-pkg-1.6.0")
    );
}

#[tokio::test]
async fn updater_manual_check_serializes_after_in_flight_silent_check_and_wins_final_state() {
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;

    let coord = UpdaterCoordinator::<String>::new_with_mock_storage(enabled_updater_test_brand());
    let entered_silent = Arc::new(Notify::new());
    let manual_queued = Arc::new(Notify::new());
    let release_silent = Arc::new(Notify::new());
    let silent_finished = Arc::new(AtomicBool::new(false));
    let manual_started = Arc::new(AtomicBool::new(false));
    let manual_saw_silent_finished = Arc::new(AtomicBool::new(false));

    let mut emitted_silent = Vec::new();
    let mut emitted_manual = Vec::new();

    let silent = {
        let entered_silent = Arc::clone(&entered_silent);
        let release_silent = Arc::clone(&release_silent);
        let silent_finished = Arc::clone(&silent_finished);
        coord.check_with_fetcher(
            true,
            move |_pk, _url| async move {
                entered_silent.notify_one();
                release_silent.notified().await;
                silent_finished.store(true, Ordering::SeqCst);
                CheckFetchOutcome::Available {
                    update: "stale-silent-pkg-1.4.0".to_owned(),
                    available_version: "1.4.0".to_owned(),
                    release_notes: Some("Stale silent".to_owned()),
                    pub_date: Some("2026-07-01T00:00:00Z".to_owned()),
                }
            },
            |s| emitted_silent.push(s.status),
        )
    };

    let manual = async {
        entered_silent.notified().await;
        manual_queued.notify_one();
        let silent_finished = Arc::clone(&silent_finished);
        let manual_started = Arc::clone(&manual_started);
        let manual_saw_silent_finished = Arc::clone(&manual_saw_silent_finished);
        coord
            .check_with_fetcher(
                false,
                move |_pk, _url| {
                    manual_started.store(true, Ordering::SeqCst);
                    manual_saw_silent_finished
                        .store(silent_finished.load(Ordering::SeqCst), Ordering::SeqCst);
                    async {
                        CheckFetchOutcome::Available {
                            update: "fresh-manual-pkg-1.5.0".to_owned(),
                            available_version: "1.5.0".to_owned(),
                            release_notes: Some("Fresh manual".to_owned()),
                            pub_date: Some("2026-08-01T00:00:00Z".to_owned()),
                        }
                    }
                },
                |s| emitted_manual.push(s.status),
            )
            .await
    };

    let releaser = async {
        manual_queued.notified().await;
        // manual が op_lock.lock().await に入って待機するまでポーリング機会を与える
        tokio::task::yield_now().await;
        assert!(
            !manual_started.load(Ordering::SeqCst),
            "manual check must wait for in-flight silent check to release op_lock"
        );
        release_silent.notify_one();
    };

    let (silent_snap, manual_snap, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(silent, manual, releaser)
    })
    .await
    .expect("serialized silent then manual check must complete");

    assert!(
        manual_saw_silent_finished.load(Ordering::SeqCst),
        "manual fetcher must execute only after silent check completes"
    );
    assert_eq!(emitted_silent, vec![UpdaterPhase::Available]);
    assert_eq!(
        emitted_manual,
        vec![UpdaterPhase::Checking, UpdaterPhase::Available]
    );
    assert_eq!(silent_snap.available_version.as_deref(), Some("1.4.0"));
    assert_eq!(manual_snap.available_version.as_deref(), Some("1.5.0"));

    let final_snap = coord.snapshot();
    assert_eq!(final_snap.status, UpdaterPhase::Available);
    assert_eq!(final_snap.available_version.as_deref(), Some("1.5.0"));
    assert_eq!(final_snap.release_notes.as_deref(), Some("Fresh manual"));
    assert_eq!(
        coord.pending_update_snapshot().as_deref(),
        Some("fresh-manual-pkg-1.5.0")
    );
}

#[test]
fn dialog_resolve_initial_dir_handles_existing_ancestor_tilde_and_unsafe_paths() {
    let tmp = TempDirGuard::new("dialog-initial-dir");
    let nested_dir = tmp.path.join("project").join("sub");
    fs::create_dir_all(&nested_dir).expect("create nested dir");
    let existing_file = nested_dir.join("sample.sqlite");
    fs::write(&existing_file, b"sqlite-placeholder").expect("create sample file");

    // 1. 既存ディレクトリ → そのまま返す
    let dir_str = nested_dir.to_string_lossy().into_owned();
    assert_eq!(
        resolve_initial_dialog_dir(Some(&dir_str)),
        Some(nested_dir.clone())
    );

    // 2. 既存ファイル → 親ディレクトリを返す
    let file_str = existing_file.to_string_lossy().into_owned();
    assert_eq!(
        resolve_initial_dialog_dir(Some(&file_str)),
        Some(nested_dir.clone())
    );

    // 3. 未存在の多段子パス → 最寄りの既存祖先ディレクトリを返す
    let missing_child = nested_dir.join("not-yet").join("deep").join("id_ed25519");
    let missing_str = missing_child.to_string_lossy().into_owned();
    assert_eq!(
        resolve_initial_dialog_dir(Some(&missing_str)),
        Some(nested_dir.clone())
    );

    // 3b. Windows では `/` 混在パスも OS 正規区切り文字 (`\`) へ統一して返す
    #[cfg(windows)]
    {
        let slash_existing = dir_str.replace('\\', "/");
        assert!(slash_existing.contains('/'));
        let resolved_existing = resolve_initial_dialog_dir(Some(&slash_existing))
            .expect("slash-separated existing dir must resolve");
        assert_eq!(resolved_existing, nested_dir);
        assert!(
            !resolved_existing.to_string_lossy().contains('/'),
            "resolved existing dir must not contain '/': {resolved_existing:?}"
        );

        let slash_missing = format!("{slash_existing}/not-yet/deep/id_ed25519");
        let resolved_missing = resolve_initial_dialog_dir(Some(&slash_missing))
            .expect("slash-separated missing child must resolve to nearest ancestor");
        assert_eq!(resolved_missing, nested_dir);
        assert!(
            !resolved_missing.to_string_lossy().contains('/'),
            "resolved ancestor dir must not contain '/': {resolved_missing:?}"
        );
    }

    // 4. None / 空文字 → ホームディレクトリへフォールバック
    let home = resolve_initial_dialog_dir(None);
    assert_eq!(resolve_initial_dialog_dir(Some("")), home);
    assert_eq!(resolve_initial_dialog_dir(Some("   \t  ")), home);

    // 5. ~ / ~/... 展開
    if let Some(expected_home) = home.as_ref() {
        assert_eq!(
            resolve_initial_dialog_dir(Some("~")),
            Some(expected_home.clone())
        );
        assert_eq!(
            resolve_initial_dialog_dir(Some("~/__nexum_nonexistent_child_dir__/file.key")),
            Some(expected_home.clone())
        );
        assert_eq!(
            resolve_initial_dialog_dir(Some(r"~\__nexum_nonexistent_child_dir__\file.key")),
            Some(expected_home.clone())
        );
    }

    // 6. NUL バイト・制御文字・UNC・デバイス名前空間・予約デバイス名は拒否してホームへ安全フォールバック
    let unsafe_inputs = [
        format!("{dir_str}\0injected"),
        format!("{dir_str}\ninjected"),
        r"\\192.0.2.1\share\repo".to_owned(),
        "//192.0.2.1/share/repo".to_owned(),
        r"\\.\PhysicalDrive0".to_owned(),
        r"\\?\C:\Windows\System32".to_owned(),
        r"\\?\UNC\192.0.2.1\share".to_owned(),
        "CON".to_owned(),
        "NUL.txt".to_owned(),
        "CON ".to_owned(),
        format!("{dir_str}/CON /nested"),
    ];
    for raw in &unsafe_inputs {
        assert_eq!(
            resolve_initial_dialog_dir(Some(raw)),
            home,
            "unsafe path must be rejected and fall back to home: {raw:?}"
        );
    }
}

#[test]
fn dialog_sanitize_filters_normalizes_and_enforces_limits() {
    assert!(sanitize_dialog_filters(None).is_empty());

    let filters = vec![
        // 先頭ドット除去・小文字化・重複排除・不正文字除外
        DialogFileFilterInput {
            name: "  SQLite\tDatabase\n ".to_owned(),
            extensions: vec![
                ".sqlite".to_owned(),
                "DB".to_owned(),
                "..sqlite3".to_owned(),
                "db".to_owned(),
                "*".to_owned(),
                "bad/ext".to_owned(),
                r"bad\ext".to_owned(),
                "has space".to_owned(),
                "has\0nul".to_owned(),
                "my-ext_2".to_owned(),
                "日本語".to_owned(),
                "".to_owned(),
            ],
        },
        // 有効拡張子が 0 件のフィルタはスキップされる
        DialogFileFilterInput {
            name: "Invalid Only".to_owned(),
            extensions: vec!["*.*".to_owned(), ".".to_owned(), "a/b".to_owned()],
        },
        // 空ラベルは "Files" にフォールバックし、極端に長い拡張子は除外される
        DialogFileFilterInput {
            name: "   \r\n  ".to_owned(),
            extensions: vec!["a".repeat(64), ".md".to_owned()],
        },
    ];

    let sanitized = sanitize_dialog_filters(Some(filters));
    assert_eq!(
        sanitized,
        vec![
            (
                "SQLiteDatabase".to_owned(),
                vec![
                    "sqlite".to_owned(),
                    "db".to_owned(),
                    "sqlite3".to_owned(),
                    "my-ext_2".to_owned(),
                ],
            ),
            ("Files".to_owned(), vec!["md".to_owned()]),
        ]
    );

    // フィルタ件数上限 (MAX_DIALOG_FILTERS) および 1 フィルタあたり拡張子件数上限 (MAX_EXTENSIONS_PER_FILTER)
    let many_filters: Vec<DialogFileFilterInput> = (0..(MAX_DIALOG_FILTERS + 5))
        .map(|idx| DialogFileFilterInput {
            name: format!("{}-{}", "A".repeat(80), idx),
            extensions: (0..(MAX_EXTENSIONS_PER_FILTER + 6))
                .map(|ext_idx| format!(".ext{ext_idx}"))
                .collect(),
        })
        .collect();
    let bounded = sanitize_dialog_filters(Some(many_filters));
    assert_eq!(bounded.len(), MAX_DIALOG_FILTERS);
    for (name, exts) in &bounded {
        assert!(name.chars().count() <= 64);
        assert_eq!(exts.len(), MAX_EXTENSIONS_PER_FILTER);
    }
}

#[test]
fn dialog_busy_guard_enforces_single_flight_and_releases_on_drop_and_panic() {
    let state = DialogState::default();
    assert!(!state.is_busy());

    {
        let _guard = DialogBusyGuard::try_acquire(&state).expect("first acquire must succeed");
        assert!(state.is_busy());

        let second = DialogBusyGuard::try_acquire(&state);
        assert!(second.is_err(), "concurrent acquire must be rejected");
    }

    assert!(!state.is_busy(), "drop must release busy flag");

    // パニック巻き戻し時にも Drop が確実に解放することを確認する
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = DialogBusyGuard::try_acquire(&state).expect("reacquire after drop");
        assert!(state.is_busy());
        panic!("simulated dialog task panic");
    }));
    assert!(unwind.is_err());
    assert!(!state.is_busy(), "panic unwind must release busy flag");

    let _final_guard = DialogBusyGuard::try_acquire(&state).expect("acquire after panic unwind");
    assert!(state.is_busy());
}

#[test]
fn dialog_types_roundtrip_camel_case_json_and_normalize_file_path() {
    let filter = DialogFileFilterInput {
        name: "Prompt Files".to_owned(),
        extensions: vec!["md".to_owned(), "txt".to_owned()],
    };
    let filter_json = serde_json::to_string(&filter).expect("serialize DialogFileFilterInput");
    assert_eq!(
        filter_json,
        r#"{"name":"Prompt Files","extensions":["md","txt"]}"#
    );
    let decoded_filter: DialogFileFilterInput =
        serde_json::from_str(&filter_json).expect("deserialize DialogFileFilterInput");
    assert_eq!(decoded_filter, filter);

    let default_ext_filter: DialogFileFilterInput =
        serde_json::from_str(r#"{"name":"All"}"#).expect("deserialize without extensions");
    assert!(default_ext_filter.extensions.is_empty());

    let selected = PickPathResult::selected("/workspace/demo".to_owned());
    let selected_json = serde_json::to_string(&selected).expect("serialize PickPathResult");
    assert_eq!(
        selected_json,
        r#"{"canceled":false,"path":"/workspace/demo"}"#
    );
    let decoded_selected: PickPathResult =
        serde_json::from_str(&selected_json).expect("deserialize PickPathResult");
    assert_eq!(decoded_selected, selected);

    let canceled = PickPathResult::canceled();
    let canceled_json = serde_json::to_string(&canceled).expect("serialize canceled result");
    assert_eq!(canceled_json, r#"{"canceled":true,"path":null}"#);
    let decoded_canceled: PickPathResult =
        serde_json::from_str(&canceled_json).expect("deserialize canceled result");
    assert_eq!(decoded_canceled, canceled);

    #[cfg(windows)]
    {
        let picked = tauri_plugin_dialog::FilePath::Path(PathBuf::from(r"\\?\C:\demo\repo"));
        assert_eq!(
            normalize_picked_file_path(picked).expect("normalize windows verbatim path"),
            r"C:\demo\repo"
        );

        let unc_picked =
            tauri_plugin_dialog::FilePath::Path(PathBuf::from(r"\\?\UNC\192.0.2.1\share\repo"));
        assert_eq!(
            normalize_picked_file_path(unc_picked).expect("normalize windows verbatim UNC path"),
            r"\\192.0.2.1\share\repo"
        );
    }

    #[cfg(not(windows))]
    {
        let picked = tauri_plugin_dialog::FilePath::Path(PathBuf::from("/tmp/demo/repo"));
        assert_eq!(
            normalize_picked_file_path(picked).expect("normalize unix path"),
            "/tmp/demo/repo"
        );
    }

    // 非ローカル URL はローカルパス化できないため Err を返す
    let non_local_url = tauri_plugin_dialog::FilePath::Url(
        tauri::Url::parse("https://example.com/a").expect("valid https url"),
    );
    assert!(
        normalize_picked_file_path(non_local_url).is_err(),
        "non-local URL must be rejected"
    );

    // 非 UTF-8 OsString は Err を返す
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let invalid = OsString::from_vec(vec![b'/', 0xff]);
        let picked = tauri_plugin_dialog::FilePath::Path(PathBuf::from(invalid));
        assert!(
            normalize_picked_file_path(picked).is_err(),
            "non-UTF-8 Unix path must be rejected"
        );
    }

    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let invalid = OsString::from_wide(&[0xD800]);
        let picked = tauri_plugin_dialog::FilePath::Path(PathBuf::from(invalid));
        assert!(
            normalize_picked_file_path(picked).is_err(),
            "non-UTF-8 Windows path must be rejected"
        );
    }
}

#[tokio::test]
async fn foreign_app_on_daemon_port_is_not_reused_or_shutdown_and_falls_back_to_ephemeral_port() {
    use std::sync::atomic::AtomicBool;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let brand = BrandConfig::load();
    let binary_path = find_daemon_binary(&brand.daemon_binary_name());
    let tmp = TempDirGuard::new("foreign-app-fallback");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind foreign app listener");
    let foreign_port = listener.local_addr().expect("foreign addr").port();

    let token_path = tmp.path.join("daemon.token");
    let json_path = tmp.path.join("daemon.json");
    fs::write(&token_path, "stale-token-0123456789").expect("write stale token");
    let stale_info = DaemonRuntimeInfo {
        pid: 888_888,
        port: foreign_port,
        http_url: format!("http://127.0.0.1:{foreign_port}"),
        ws_url: format!("ws://127.0.0.1:{foreign_port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: "0.1".to_owned(),
    };
    fs::write(
        &json_path,
        serde_json::to_string(&stale_info).expect("serialize stale info"),
    )
    .expect("write stale daemon.json");

    let shutdown_sent = Arc::new(AtomicBool::new(false));
    let shutdown_flag = Arc::clone(&shutdown_sent);
    let foreign_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.contains("system.shutdown") {
                shutdown_flag.store(true, Ordering::SeqCst);
            }
            if req.starts_with("GET /health ") {
                let body = r#"{"status":"ok","version":"0.1","pid":888888,"uptime_ms":10}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") {
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"app_name":"OtherApp","daemon_name":"otherd","version":"0.1","pid":888888,"uptime_ms":10}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
            let _ = stream.flush().await;
        }
    });

    // 1. 他アプリは既存デーモンとして誤認されない
    assert!(try_connect_existing(&tmp.path, simver()).await.is_none());

    // 2. 占有ポート指定で起動しても他アプリへ system.shutdown を送らず空きエフェメラルポートへフォールバックする
    let session = ensure_daemon_running_with_binary(
        &binary_path,
        &tmp.path,
        Some(foreign_port),
        simver(),
        Duration::from_secs(8),
    )
    .await
    .expect("must fall back to ephemeral port when target port is occupied by foreign app");

    foreign_task.abort();
    assert!(
        !shutdown_sent.load(Ordering::SeqCst),
        "must never send system.shutdown to a foreign app"
    );
    assert!(session.daemon_spawned);
    assert_ne!(
        session.bootstrap.daemon_http_url,
        format!("http://127.0.0.1:{foreign_port}")
    );

    let updated_json: DaemonRuntimeInfo =
        serde_json::from_str(&fs::read_to_string(&json_path).expect("read daemon.json"))
            .expect("parse daemon.json");
    assert_ne!(updated_json.port, foreign_port);
    assert_eq!(updated_json.http_url, session.bootstrap.daemon_http_url);

    let stopped = stop_running_daemon_and_wait(
        &tmp.path,
        Some(&session.bootstrap),
        false,
        Duration::from_secs(5),
    )
    .await
    .expect("stop fallback daemon");
    assert!(stopped);
}

fn compile_fake_daemon_binary(dir: &std::path::Path, name: &str, source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.rs"));
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    let bin_path = dir.join(bin_name);
    fs::write(&src_path, source).expect("write fake daemon source");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let output = std::process::Command::new(rustc)
        .arg("--edition=2024")
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("invoke rustc for fake daemon");
    assert!(
        output.status.success(),
        "rustc failed to compile fake daemon: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    bin_path
}

#[tokio::test]
async fn ensure_daemon_running_waits_for_lock_holding_daemon_without_spawning_duplicate() {
    use nexum_core::daemon_lock::DaemonDataDirLock;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("wait-for-lock-holder");
    // 先に daemon.lock を保持（daemon.json 未作成＝初期化中の既存デーモンを模擬）
    let lock = DaemonDataDirLock::try_acquire(&tmp.path).expect("acquire lock");
    let brand = BrandConfig::load();
    let expected_daemon_name = brand.daemon_name.clone();
    let expected_version = simver().to_owned();

    let data_dir_for_task = tmp.path.clone();
    let mock_init_task = tokio::spawn(async move {
        let _held_lock = lock;
        tokio::time::sleep(Duration::from_millis(150)).await;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock daemon listener");
        let port = listener.local_addr().expect("local addr").port();
        let token = "lock-holder-ready-token-0123456789";
        let token_path = data_dir_for_task.join("daemon.token");
        let json_path = data_dir_for_task.join("daemon.json");
        fs::write(&token_path, token).expect("write token");
        let info = DaemonRuntimeInfo {
            pid: std::process::id(),
            port,
            http_url: format!("http://127.0.0.1:{port}"),
            ws_url: format!("ws://127.0.0.1:{port}/ws"),
            token_path: token_path.to_string_lossy().into_owned(),
            version: expected_version.clone(),
        };
        fs::write(
            &json_path,
            serde_json::to_string(&info).expect("serialize daemon.json"),
        )
        .expect("write daemon.json");

        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Some(req) = read_mock_http_request(&mut stream).await else {
                continue;
            };
            if req.starts_with("GET /health ") {
                let body = format!(
                    r#"{{"status":"ok","version":"{expected_version}","pid":{},"uptime_ms":10}}"#,
                    std::process::id()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            } else if req.starts_with("POST /api/rpc ") && req.contains("system.info") {
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"app_name":"Nexum","daemon_name":"{expected_daemon_name}","version":"{expected_version}","pid":{},"uptime_ms":10}}}}"#,
                    std::process::id()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
            let _ = stream.flush().await;
        }
    });

    // 存在しないバイナリを指定しているため、万一ロック保持中にスポーンを試みれば即失敗する。
    let session = ensure_daemon_running_with_binary(
        std::path::Path::new("nonexistent-binary-must-not-spawn"),
        &tmp.path,
        None,
        simver(),
        Duration::from_secs(5),
    )
    .await
    .expect("must wait for lock-holding daemon and attach without spawning");

    assert!(!session.daemon_spawned);
    mock_init_task.abort();
}

#[tokio::test]
async fn exit_code_lock_conflict_does_not_retry_with_ephemeral_port() {
    let tmp = TempDirGuard::new("lock-conflict-no-retry");
    let bin_dir = TempDirGuard::new("lock-conflict-bin");
    let fake_bin = compile_fake_daemon_binary(
        &bin_dir.path,
        "fake_lock_conflict",
        r#"
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut data_dir = None;
    let mut port_arg = String::from("none");
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            data_dir = args.next().map(PathBuf::from);
        } else if arg == "--port" {
            port_arg = args.next().unwrap_or_default();
        }
    }
    if let Some(dir) = data_dir {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("spawns.log"))
            .expect("open spawns.log");
        writeln!(f, "{port_arg}").expect("write spawn log");
    }
    std::process::exit(73);
}
"#,
    );

    let err = ensure_daemon_running_with_binary(
        &fake_bin,
        &tmp.path,
        Some(47_899),
        simver(),
        Duration::from_secs(2),
    )
    .await
    .expect_err("exit code 73 without ready daemon must fail without retrying --port 0");

    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    let log = fs::read_to_string(tmp.path.join("spawns.log")).expect("read spawns.log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines,
        vec!["47899"],
        "EXIT_CODE_LOCK_CONFLICT (73) must never retry with --port 0"
    );
}

#[tokio::test]
async fn startup_timeout_kills_unready_child_and_releases_daemon_lock() {
    use nexum_core::daemon_lock::{DaemonDataDirLock, probe_daemon_data_dir_lock};

    let tmp = TempDirGuard::new("timeout-reaps-child");
    let bin_dir = TempDirGuard::new("timeout-reaps-bin");
    let fake_bin = compile_fake_daemon_binary(
        &bin_dir.path,
        "fake_hang_with_lock",
        r#"
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut data_dir = None;
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            data_dir = args.next().map(PathBuf::from);
        }
    }
    let dir = data_dir.expect("--data-dir required");
    fs::create_dir_all(&dir).expect("create data_dir");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(dir.join("daemon.lock"))
        .expect("open daemon.lock");
    lock_file.try_lock().expect("acquire daemon.lock");
    fs::write(dir.join("locked.marker"), b"held").expect("write marker");
    std::thread::sleep(Duration::from_secs(30));
    drop(lock_file);
}
"#,
    );

    let err = ensure_daemon_running_with_binary(
        &fake_bin,
        &tmp.path,
        Some(0),
        simver(),
        Duration::from_millis(600),
    )
    .await
    .expect_err("unready child must time out");

    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        tmp.path.join("locked.marker").is_file(),
        "fake child must have acquired daemon.lock before timeout"
    );
    assert!(
        !probe_daemon_data_dir_lock(&tmp.path).expect("probe lock after timeout"),
        "daemon.lock must be released immediately after unready child is killed and waited"
    );
    let reacquired =
        DaemonDataDirLock::try_acquire(&tmp.path).expect("must be able to reacquire daemon.lock");
    drop(reacquired);
}

//! Nexum デスクトップシェル エントリポイント。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;
use std::time::{Duration, Instant};

use nexum_contracts::NexumBootstrapConfig;
use nexum_desktop::bench::{BenchState, StartupBenchReport};
use nexum_desktop::brand::BrandConfig;
use nexum_desktop::browser::IntegratedBrowserState;
use nexum_desktop::close_behavior::{CloseAction, CloseBehavior, DesktopCloseBehaviorSnapshot};
use nexum_desktop::daemon;
use nexum_desktop::dialog::DialogState;
use nexum_desktop::drag_drop::RecentDroppedPaths;
use nexum_desktop::speech::SpeechState;
use nexum_desktop::state::{
    AppRuntimeState, DATA_DIR_ENV_VAR, DEFAULT_IDLE_RELEASE_SECS, ExitDisposition, MainWindowPhase,
    parse_cli_args, resolve_data_dir,
};
use nexum_desktop::tray;
use nexum_desktop::updater::UpdaterStateSnapshot;
use nexum_desktop::window::{
    MAIN_WINDOW_LABEL, emit_maximize_changed, ensure_authorized_main_webview, execute_close_action,
    handle_main_window_close_request, hide_main_window_to_tray, release_main_window_webview,
    show_or_create_main_window,
};
use tauri::{AppHandle, Manager, RunEvent, State, Webview};

/// WebView から初回 UI 描画完了を受け取る Tauri コマンド。
#[tauri::command]
fn report_ui_ready(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    ui_ready_epoch_ms: Option<u64>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    state.set_close_dialog_ready(true);
    let _ = state.bench.record_ui_ready(ui_ready_epoch_ms);
    Ok(())
}

/// WebView から Warm 再表示の次フレーム描画完了を受け取る Tauri コマンド。
#[tauri::command]
fn report_warm_ready(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    reopen_seq: u64,
    warm_ready_epoch_ms: Option<u64>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let _ = state
        .bench
        .record_warm_ready(reopen_seq, warm_ready_epoch_ms);
    Ok(())
}

/// 許可オリジンのメイン WebView からのみブートストラップ設定を返す Tauri コマンド。
#[tauri::command]
async fn get_bootstrap_config(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    refresh: Option<bool>,
) -> Result<NexumBootstrapConfig, String> {
    ensure_authorized_main_webview(&webview)?;

    state
        .get_or_refresh_bootstrap(refresh.unwrap_or(false))
        .await
        .map_err(|err| format!("failed to start or connect daemon: {err}"))
}

/// 現在のアップデータ状態スナップショットを即時返却する Tauri コマンド。
#[tauri::command]
fn updater_get_state(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
) -> Result<UpdaterStateSnapshot, String> {
    ensure_authorized_main_webview(&webview)?;
    Ok(state.updater.snapshot())
}

/// リモートの更新マニフェストを確認する Tauri コマンド（Single-flight）。
#[tauri::command]
async fn updater_check(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
    silent: Option<bool>,
) -> Result<UpdaterStateSnapshot, String> {
    ensure_authorized_main_webview(&webview)?;
    Ok(state
        .updater
        .check_with_mode(&app, silent.unwrap_or(false))
        .await)
}

/// 更新パッケージのダウンロード・署名検証・`nexumd` 停止・インストールを実行する Tauri コマンド。
#[tauri::command]
async fn updater_download_and_install(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
) -> Result<UpdaterStateSnapshot, String> {
    ensure_authorized_main_webview(&webview)?;
    state.updater.download_and_install(&app, &state).await
}

/// 現在のウィンドウ閉鎖動作設定を返却する Tauri コマンド。
#[tauri::command]
fn desktop_get_close_behavior(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
) -> Result<DesktopCloseBehaviorSnapshot, String> {
    ensure_authorized_main_webview(&webview)?;
    Ok(state.close_behavior_snapshot())
}

/// ウィンドウ閉鎖動作設定を検証・永続化・更新する Tauri コマンド。
#[tauri::command]
fn desktop_set_close_behavior(
    webview: Webview,
    state: State<'_, AppRuntimeState>,
    behavior: CloseBehavior,
) -> Result<DesktopCloseBehaviorSnapshot, String> {
    ensure_authorized_main_webview(&webview)?;
    state
        .set_close_behavior(behavior)
        .map_err(|err| format!("failed to persist close behavior: {err}"))
}

/// 選択された閉鎖アクションを実行し、`remember == Some(true)` の場合は設定も同時に永続化する。
#[tauri::command]
fn desktop_execute_close_action(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
    action: CloseAction,
    remember: Option<bool>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    if remember.unwrap_or(false) {
        state
            .set_close_behavior(CloseBehavior::from(action))
            .map_err(|err| format!("failed to persist close behavior: {err}"))?;
    }
    execute_close_action(&app, action);
    Ok(())
}

/// WebView 側に閉鎖確認リスナーが未登録または例外終了だった場合の安全フォールバック（トレイ格納）。
#[tauri::command]
fn desktop_close_fallback_tray(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    if !state.is_shutting_down() {
        hide_main_window_to_tray(&app);
    }
    Ok(())
}

/// メインウィンドウを最小化する Tauri コマンド。
#[tauri::command]
fn desktop_window_minimize(webview: Webview) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    webview
        .window()
        .minimize()
        .map_err(|err| format!("failed to minimize window: {err}"))
}

/// メインウィンドウの最大化 / 復元を切り替え、新しい最大化状態を返す Tauri コマンド。
#[tauri::command]
fn desktop_window_toggle_maximize(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
) -> Result<bool, String> {
    ensure_authorized_main_webview(&webview)?;
    let window = webview.window();
    let currently_maximized = window
        .is_maximized()
        .map_err(|err| format!("failed to query maximized state: {err}"))?;
    if currently_maximized {
        window
            .unmaximize()
            .map_err(|err| format!("failed to unmaximize window: {err}"))?;
    } else {
        window
            .maximize()
            .map_err(|err| format!("failed to maximize window: {err}"))?;
    }
    let next_maximized = window.is_maximized().unwrap_or(!currently_maximized);
    if state.update_maximized_state(next_maximized) {
        emit_maximize_changed(&app, next_maximized);
    }
    Ok(next_maximized)
}

/// メインウィンドウが最大化されているか返す Tauri コマンド。
#[tauri::command]
fn desktop_window_is_maximized(webview: Webview) -> Result<bool, String> {
    ensure_authorized_main_webview(&webview)?;
    webview
        .window()
        .is_maximized()
        .map_err(|err| format!("failed to query maximized state: {err}"))
}

/// カスタムタイトルバーからのウィンドウドラッグ移動を開始する Tauri コマンド。
#[tauri::command]
fn desktop_window_start_dragging(webview: Webview) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    webview
        .window()
        .start_dragging()
        .map_err(|err| format!("failed to start window dragging: {err}"))
}

/// カスタムタイトルバーの `×` ボタン押下時に `CloseRequested` と同一の閉鎖判定を実行する。
#[tauri::command]
fn desktop_window_request_close(webview: Webview, app: AppHandle) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    if handle_main_window_close_request(&app) {
        let _ = webview.window().close();
    }
    Ok(())
}

fn spawn_bench_task(app: AppHandle, brand: BrandConfig, visible: bool) {
    tauri::async_runtime::spawn(async move {
        let result = run_startup_benchmark(&app, &brand, visible).await;
        let state = app.state::<AppRuntimeState>();
        let daemon_spawned = state.daemon_spawned();

        if daemon_spawned && let Some(bootstrap) = state.latest_bootstrap_for_shutdown().await {
            // ベンチマーク終了後クリーンアップのため全ワーカーを含めて停止する。
            let _ = daemon::shutdown_daemon(&bootstrap, false).await;
        }

        state.request_explicit_exit();

        match result {
            Ok(report) => match report.to_json_line() {
                Ok(line) => {
                    println!("{line}");
                    app.exit(0);
                }
                Err(err) => {
                    eprintln!("failed to serialize benchmark report: {err}");
                    app.exit(1);
                }
            },
            Err(err) => {
                eprintln!("startup benchmark failed: {err}");
                app.exit(1);
            }
        }
    });
}

async fn run_startup_benchmark(
    app: &AppHandle,
    brand: &BrandConfig,
    visible: bool,
) -> Result<StartupBenchReport, String> {
    let timeout = Duration::from_secs(15);

    // Phase 1: コールド起動（デーモン並列起動 + ブートストラップ解決 + 初回 rAF 描画）
    let cold_start_ms = {
        let state = app.state::<AppRuntimeState>();
        let mut cold_rx = state.bench.subscribe_cold_done();
        wait_for_value(&mut cold_rx, timeout, "cold start ui ready").await?
    };

    // Phase 2: Stage 1 非表示化 → 安定待機 → Warm 再表示（WebView rAF + report_warm_ready 完走）
    if !hide_main_window_to_tray(app) {
        return Err("failed to hide main window for warm reopen benchmark".to_owned());
    }
    if visible {
        let hide_deadline = Instant::now() + Duration::from_secs(2);
        let mut hidden = false;
        while Instant::now() < hide_deadline {
            if app
                .get_window(MAIN_WINDOW_LABEL)
                .is_some_and(|w| w.is_visible().ok() == Some(false))
            {
                hidden = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !hidden {
            return Err(
                "timed out waiting for main window to hide before warm reopen benchmark".to_owned(),
            );
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut warm_rx = {
        let state = app.state::<AppRuntimeState>();
        let expected_reopen_seq = state.residency.next_reopen_seq();
        let warm_started_at = Instant::now();
        state
            .bench
            .begin_warm_reopen(warm_started_at, expected_reopen_seq);
        state.bench.subscribe_warm_done()
    };

    show_or_create_main_window(app, brand, visible)
        .map_err(|err| format!("warm reopen window show failed: {err}"))?;

    let warm_reopen_ms = wait_for_value(&mut warm_rx, timeout, "warm reopen ready").await?;

    // Phase 3: Stage 2 WebView 完全解放（プロセス終了せず常駐維持）
    let release_started_at = Instant::now();
    if !release_main_window_webview(app) {
        return Err("failed to initiate stage2 webview release".to_owned());
    }
    let destroy_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < destroy_deadline {
        let released = app.get_window(MAIN_WINDOW_LABEL).is_none()
            && app.get_webview(MAIN_WINDOW_LABEL).is_none()
            && app.state::<AppRuntimeState>().residency.phase() == MainWindowPhase::Released;
        if released {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stage2_release_ms =
        u64::try_from(release_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let webview_released = app.get_window(MAIN_WINDOW_LABEL).is_none()
        && app.get_webview(MAIN_WINDOW_LABEL).is_none()
        && app.state::<AppRuntimeState>().residency.phase() == MainWindowPhase::Released;
    if !webview_released {
        return Err("timed out waiting for stage2 webview release".to_owned());
    }

    let daemon_spawned = app.state::<AppRuntimeState>().daemon_spawned();

    Ok(StartupBenchReport {
        cold_start_ms,
        warm_reopen_ms,
        daemon_spawned,
        stage2_release_ms,
        webview_released,
    })
}

async fn wait_for_value(
    rx: &mut tokio::sync::watch::Receiver<Option<u64>>,
    timeout: Duration,
    label: &str,
) -> Result<u64, String> {
    tokio::time::timeout(timeout, async move {
        loop {
            if let Some(value) = *rx.borrow() {
                return Ok(value);
            }
            if rx.changed().await.is_err() {
                return Err(format!("{label} channel closed"));
            }
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for {label}"))?
}

fn main() -> ExitCode {
    let process_started_at = Instant::now();
    let brand = BrandConfig::load();
    let cli = match parse_cli_args(std::env::args().skip(1)) {
        Ok(Some(opts)) => opts,
        Ok(None) => {
            println!(
                "{} desktop shell - usage: {} [--data-dir <path>] [--idle-release-secs <secs>] [--bench-startup] [--bench-hidden] (default idle release: {}s)",
                brand.app_name, brand.cli_name, DEFAULT_IDLE_RELEASE_SECS
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("{}: {err}", brand.app_name);
            return ExitCode::FAILURE;
        }
    };

    let env_data_dir = std::env::var_os(DATA_DIR_ENV_VAR);
    let resolved_data_dir = resolve_data_dir(cli.data_dir, env_data_dir.as_deref(), &brand);
    let data_dir = resolved_data_dir.path;
    let is_isolated_data_dir = resolved_data_dir.is_isolated;

    let mut builder = tauri::Builder::default()
        .manage(DialogState::default())
        .manage(RecentDroppedPaths::default())
        .manage(IntegratedBrowserState::default())
        .manage(SpeechState::new())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            report_ui_ready,
            report_warm_ready,
            get_bootstrap_config,
            updater_get_state,
            updater_check,
            updater_download_and_install,
            desktop_get_close_behavior,
            desktop_set_close_behavior,
            desktop_execute_close_action,
            desktop_close_fallback_tray,
            desktop_window_minimize,
            desktop_window_toggle_maximize,
            desktop_window_is_maximized,
            desktop_window_start_dragging,
            desktop_window_request_close,
            nexum_desktop::dialog::desktop_pick_directory,
            nexum_desktop::dialog::desktop_pick_file,
            nexum_desktop::external_open::desktop_detect_editors,
            nexum_desktop::external_open::desktop_open_file_with,
            nexum_desktop::native_icon::desktop_get_file_icon,
            nexum_desktop::external_open::desktop_reveal_in_explorer,
            nexum_desktop::external_open::desktop_open_image_in_viewer,
            nexum_desktop::external_open::desktop_execute_file,
            nexum_desktop::os_clipboard::desktop_copy_file_to_clipboard,
            nexum_desktop::external_open::desktop_open_external_url,
            nexum_desktop::external_open::desktop_open_local_html_in_browser,
            nexum_desktop::drag_drop::desktop_read_dropped_file,
            nexum_desktop::browser::desktop_browser_open,
            nexum_desktop::browser::desktop_browser_navigate,
            nexum_desktop::browser::desktop_browser_set_bounds,
            nexum_desktop::browser::desktop_browser_set_visible,
            nexum_desktop::browser::desktop_browser_go_back,
            nexum_desktop::browser::desktop_browser_go_forward,
            nexum_desktop::browser::desktop_browser_reload,
            nexum_desktop::browser::desktop_browser_close,
            nexum_desktop::speech::desktop_speech_status,
            nexum_desktop::speech::desktop_speech_start,
            nexum_desktop::speech::desktop_speech_stop
        ]);

    // 隔離データ起動時は稼働中の通常インスタンスへ干渉しないよう単一インスタンス抑止をバイパスする。
    if !cli.bench_startup && !is_isolated_data_dir {
        let brand_for_single = brand.clone();
        builder = builder.plugin(tauri_plugin_single_instance::init(
            move |app, _args, _cwd| {
                if let Err(err) = show_or_create_main_window(app, &brand_for_single, true) {
                    eprintln!("failed to focus main window on second instance: {err}");
                }
            },
        ));
    }

    let bench_startup = cli.bench_startup;
    let idle_release_secs = cli.idle_release_secs;
    let initial_visible = !(cli.bench_startup && cli.bench_hidden);
    let brand_for_setup = brand.clone();

    let app = match builder
        .setup(move |app| {
            let bench_state = if bench_startup {
                BenchState::start_cold(process_started_at)
            } else {
                BenchState::disabled()
            };
            let runtime_state = AppRuntimeState::new(
                brand_for_setup.clone(),
                data_dir.clone(),
                idle_release_secs,
                bench_state,
            );
            app.manage(runtime_state);

            // 単一インスタンス判定通過直後にデーモン起動・接続を非同期並列開始する。
            let app_for_bootstrap = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = app_for_bootstrap.state::<AppRuntimeState>();
                if let Err(err) = state.get_or_refresh_bootstrap(false).await {
                    eprintln!("background daemon bootstrap failed: {err}");
                }
            });

            if !bench_startup {
                tray::setup_tray(app.handle(), &brand_for_setup)?;
            }

            show_or_create_main_window(app.handle(), &brand_for_setup, initial_visible)?;

            if bench_startup {
                spawn_bench_task(
                    app.handle().clone(),
                    brand_for_setup.clone(),
                    initial_visible,
                );
            }

            Ok(())
        })
        .build(tauri::generate_context!())
    {
        Ok(app) => app,
        Err(err) => {
            eprintln!("{}: failed to build desktop app: {err}", brand.app_name);
            return ExitCode::FAILURE;
        }
    };

    app.run(|app_handle, event| match event {
        RunEvent::ExitRequested { api, .. } => {
            let state = app_handle.state::<AppRuntimeState>();
            if state.exit_disposition() == ExitDisposition::PreventAndStayResident {
                api.prevent_exit();
            } else {
                nexum_desktop::speech::stop_active_recognition(app_handle);
                nexum_desktop::browser::close_integrated_browser(app_handle);
            }
        }
        RunEvent::Exit => {
            nexum_desktop::speech::stop_active_recognition(app_handle);
            nexum_desktop::browser::close_integrated_browser(app_handle);
        }
        _ => {}
    });

    ExitCode::SUCCESS
}

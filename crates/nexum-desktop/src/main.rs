//! Nexum デスクトップシェル エントリポイント。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use nexum_desktop::bench::{BenchState, StartupBenchReport};
use nexum_desktop::brand::{BrandConfig, default_data_dir};
use nexum_desktop::daemon;
use nexum_desktop::state::{AppRuntimeState, ExitDisposition};
use nexum_desktop::tray;
use nexum_desktop::window::{
    MAIN_WINDOW_LABEL, close_and_release_main_window, show_or_create_main_window,
};
use tauri::{AppHandle, Manager, RunEvent, State};

/// CLI 起動引数。
#[derive(Debug, Clone)]
struct CliOptions {
    data_dir: Option<PathBuf>,
    bench_startup: bool,
    bench_hidden: bool,
}

fn parse_cli_options(brand: &BrandConfig) -> Result<Option<CliOptions>, String> {
    let mut opts = CliOptions {
        data_dir: None,
        bench_startup: false,
        bench_hidden: false,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--data-dir requires a value".to_owned())?;
                opts.data_dir = Some(PathBuf::from(raw));
            }
            "--bench-startup" => {
                opts.bench_startup = true;
            }
            "--bench-hidden" => {
                opts.bench_hidden = true;
            }
            "-h" | "--help" => {
                println!(
                    "{} desktop shell - usage: {} [--data-dir <path>] [--bench-startup] [--bench-hidden]",
                    brand.app_name, brand.cli_name
                );
                return Ok(None);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    if opts.bench_hidden && !opts.bench_startup {
        return Err("--bench-hidden requires --bench-startup".to_owned());
    }

    Ok(Some(opts))
}

/// WebView から UI 初期化完了を受け取る Tauri コマンド。
#[tauri::command]
fn report_ui_ready(state: State<'_, AppRuntimeState>, ui_ready_epoch_ms: Option<u64>) {
    let _ = state.bench.record_ui_ready(ui_ready_epoch_ms);
}

fn spawn_bench_task(app: AppHandle, brand: BrandConfig, visible: bool) {
    tauri::async_runtime::spawn(async move {
        let result = run_startup_benchmark(&app, &brand, visible).await;
        let state = app.state::<AppRuntimeState>();
        let daemon_spawned = state.daemon_spawned();
        let bootstrap = state.bootstrap_snapshot();

        if daemon_spawned {
            let _ = daemon::shutdown_daemon(&bootstrap).await;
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

    let cold_start_ms = {
        let state = app.state::<AppRuntimeState>();
        let mut cold_rx = state.bench.subscribe_cold_done();
        wait_for_value(&mut cold_rx, timeout, "cold start ui ready").await?
    };

    // 実際に WebView ウィンドウを破棄して解放する。
    close_and_release_main_window(app);
    let destroy_deadline = Instant::now() + Duration::from_secs(5);
    while app.get_webview_window(MAIN_WINDOW_LABEL).is_some() && Instant::now() < destroy_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if app.get_webview_window(MAIN_WINDOW_LABEL).is_some() {
        return Err("timed out waiting for main window destruction".to_owned());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut warm_rx = {
        let state = app.state::<AppRuntimeState>();
        let warm_started_at = Instant::now();
        state.bench.begin_warm_reopen(warm_started_at);
        state.bench.subscribe_warm_done()
    };

    show_or_create_main_window(app, brand, visible)
        .map_err(|err| format!("warm reopen window creation failed: {err}"))?;

    let warm_reopen_ms = wait_for_value(&mut warm_rx, timeout, "warm reopen ui ready").await?;
    let daemon_spawned = app.state::<AppRuntimeState>().daemon_spawned();

    Ok(StartupBenchReport {
        cold_start_ms,
        warm_reopen_ms,
        daemon_spawned,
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
    let cli = match parse_cli_options(&brand) {
        Ok(Some(opts)) => opts,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}: {err}", brand.app_name);
            return ExitCode::FAILURE;
        }
    };

    let data_dir = cli.data_dir.unwrap_or_else(|| default_data_dir(&brand));

    let mut builder =
        tauri::Builder::default().invoke_handler(tauri::generate_handler![report_ui_ready]);

    if !cli.bench_startup {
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
    let initial_visible = !(cli.bench_startup && cli.bench_hidden);
    let brand_for_setup = brand.clone();

    let app = match builder
        .setup(move |app| {
            // 単一インスタンス判定後にデーモン接続・自動起動を実行し、二重起動時の無駄な通信を避ける。
            let session = tauri::async_runtime::block_on(daemon::ensure_daemon_running(
                &brand_for_setup,
                &data_dir,
            ))
            .map_err(|err| format!("failed to start or connect daemon: {err}"))?;

            let bench_state = if bench_startup {
                BenchState::start_cold(process_started_at)
            } else {
                BenchState::disabled()
            };
            let runtime_state =
                AppRuntimeState::new(session.bootstrap, session.daemon_spawned, bench_state);
            app.manage(runtime_state);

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

    app.run(|app_handle, event| {
        if let RunEvent::ExitRequested { api, .. } = event {
            let state = app_handle.state::<AppRuntimeState>();
            if state.exit_disposition() == ExitDisposition::PreventAndStayResident {
                api.prevent_exit();
            }
        }
    });

    ExitCode::SUCCESS
}

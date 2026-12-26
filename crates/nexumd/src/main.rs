//! Nexum 常駐デーモン エントリポイント（`worker` デタッチサブコマンド分岐対応）。

use std::path::PathBuf;
use std::process::ExitCode;

use nexum_core::daemon_lock::{EXIT_CODE_LOCK_CONFLICT, EXIT_CODE_PORT_IN_USE};
use nexum_worker::WorkerMode;
use nexumd::{BrandConfig, DaemonOptions, ServerConfig, ShutdownMode, start_daemon_with_options};

struct CliArgs {
    config: ServerConfig,
    options: DaemonOptions,
}

fn parse_args(brand: &BrandConfig, raw_args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut config = ServerConfig::from_brand(brand);
    let mut options = DaemonOptions::default();
    let mut args = raw_args.iter();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                config.host = args
                    .next()
                    .ok_or_else(|| "--host requires a value".to_owned())?
                    .clone();
            }
            "--port" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--port requires a value".to_owned())?;
                config.port = raw
                    .parse::<u16>()
                    .map_err(|err| format!("invalid --port '{raw}': {err}"))?;
            }
            "--data-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--data-dir requires a value".to_owned())?;
                config.data_dir = PathBuf::from(raw);
            }
            "--web-dist-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--web-dist-dir requires a value".to_owned())?;
                options.web_dist_dir = Some(PathBuf::from(raw));
            }
            "--remote-origin" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--remote-origin requires a value".to_owned())?;
                let mut added = 0usize;
                for part in raw.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let normalized = nexumd::remote_auth::validate_rp_origin(trimmed)
                        .map_err(|err| format!("invalid --remote-origin '{trimmed}': {err}"))?;
                    options.allowed_remote_origins.push(normalized.origin);
                    added += 1;
                }
                if added == 0 {
                    return Err(
                        "--remote-origin requires at least one valid https origin".to_owned()
                    );
                }
            }
            "-h" | "--help" => {
                println!(
                    "{} ({}) - usage: {} [--host <addr>] [--port <u16>] [--data-dir <path>] [--web-dist-dir <path>] [--remote-origin <url>]",
                    brand.daemon_name, brand.app_name, brand.daemon_name
                );
                return Ok(None);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(Some(CliArgs { config, options }))
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    // `worker` サブコマンド時は axum / sqlx / sysinfo / russh 等を一切初期化せず、
    // 2 ワーカースレッドの軽量 Tokio ランタイム上でデタッチワーカープロセスのみを実行する。
    if raw_args.first().map(String::as_str) == Some("worker") {
        let worker_args = match nexum_worker::parse_worker_cli_args(&raw_args[1..]) {
            Ok(args) => args,
            Err(err) => {
                eprintln!("worker: {err}");
                return ExitCode::FAILURE;
            }
        };
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("worker runtime failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        return match rt.block_on(nexum_worker::run_worker_process(
            worker_args,
            nexum_extensions::extra_drivers(),
        )) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("worker failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let brand = BrandConfig::load();
    let mut cli = match parse_args(&brand, &raw_args) {
        Ok(Some(cli)) => cli,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{}: {msg}", brand.daemon_name);
            return ExitCode::FAILURE;
        }
    };

    // 本番バイナリ起動時は常にシャドウランタイム経由のデタッチワーカー実行・公式リモート使用量プローブ・Peer LAN 非ループバックバインドを有効化する。
    cli.options.allow_remote_usage_probe = true;
    cli.options.allow_peer_lan_non_loopback = true;
    match std::env::current_exe() {
        Ok(source_binary) => {
            cli.options.worker_mode = WorkerMode::Detached { source_binary };
        }
        Err(err) => {
            eprintln!(
                "{}: failed to resolve current executable path: {err}",
                brand.daemon_name
            );
            return ExitCode::FAILURE;
        }
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("{}: failed to build runtime: {err}", brand.daemon_name);
            return ExitCode::FAILURE;
        }
    };

    rt.block_on(async move {
        let daemon = match start_daemon_with_options(cli.config, Vec::new(), cli.options).await {
            Ok(daemon) => daemon,
            Err(err) => {
                eprintln!("{}: failed to start: {err}", brand.daemon_name);
                return match err.kind() {
                    std::io::ErrorKind::AlreadyExists => ExitCode::from(EXIT_CODE_LOCK_CONFLICT),
                    std::io::ErrorKind::AddrInUse => ExitCode::from(EXIT_CODE_PORT_IN_USE),
                    _ => ExitCode::FAILURE,
                };
            }
        };

        eprintln!("{} listening on http://{}", brand.daemon_name, daemon.addr);

        let shutdown_tx = daemon.shutdown_sender();
        let signal_task = tokio::spawn(async move {
            wait_for_termination_signal().await;
            let _ = shutdown_tx.send(Some(ShutdownMode::TerminateWorkers));
        });

        let wait_result = daemon.wait().await;
        signal_task.abort();

        match wait_result {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{}: shutdown error: {err}", brand.daemon_name);
                ExitCode::FAILURE
            }
        }
    })
}

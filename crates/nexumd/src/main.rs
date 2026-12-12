//! Nexum 常駐デーモン エントリポイント。

use std::path::PathBuf;
use std::process::ExitCode;

use nexumd::{BrandConfig, DaemonOptions, ServerConfig, start_daemon_with_options};

struct CliArgs {
    config: ServerConfig,
    options: DaemonOptions,
}

fn parse_args(brand: &BrandConfig) -> Result<Option<CliArgs>, String> {
    let mut config = ServerConfig::from_brand(brand);
    let mut options = DaemonOptions::default();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                config.host = args
                    .next()
                    .ok_or_else(|| "--host requires a value".to_owned())?;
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

#[tokio::main]
async fn main() -> ExitCode {
    let brand = BrandConfig::load();
    let cli = match parse_args(&brand) {
        Ok(Some(cli)) => cli,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{}: {msg}", brand.daemon_name);
            return ExitCode::FAILURE;
        }
    };

    let daemon = match start_daemon_with_options(cli.config, Vec::new(), cli.options).await {
        Ok(daemon) => daemon,
        Err(err) => {
            eprintln!("{}: failed to start: {err}", brand.daemon_name);
            return ExitCode::FAILURE;
        }
    };

    eprintln!("{} listening on http://{}", brand.daemon_name, daemon.addr);

    let shutdown_tx = daemon.shutdown_sender();
    let signal_task = tokio::spawn(async move {
        wait_for_termination_signal().await;
        let _ = shutdown_tx.send(true);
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
}

//! Nexum 常駐デーモン エントリポイント。

use std::path::PathBuf;
use std::process::ExitCode;

use nexumd::{BrandConfig, ServerConfig, start_daemon};

fn parse_args(brand: &BrandConfig) -> Result<Option<ServerConfig>, String> {
    let mut config = ServerConfig::from_brand(brand);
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
            "-h" | "--help" => {
                println!(
                    "{} ({}) - usage: {} [--host <addr>] [--port <u16>] [--data-dir <path>]",
                    brand.daemon_name, brand.app_name, brand.daemon_name
                );
                return Ok(None);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(Some(config))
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
    let config = match parse_args(&brand) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{}: {msg}", brand.daemon_name);
            return ExitCode::FAILURE;
        }
    };

    let daemon = match start_daemon(config).await {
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

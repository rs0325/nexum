//! 決定論的 CI テスト用モック stdio トンネルおよびモック SSM シェル（標準ライブラリのみ・`rustc` 動的コンパイル用）。
//!
//! 1. `NEXUM_TEST_RECORD_FILE` が指定されていれば、受信した `argv`・PID・`NEXUM_*` 環境変数の有無を記録する。
//! 2. `NEXUM_TEST_SSM_SHELL_MODE=1` の場合は、`stdin` からスクリプトを読み取って決定論的シェル応答を行う。
//! 3. それ以外は `NEXUM_TEST_TUNNEL_ADDR`（`127.0.0.1:<port>`）へ TCP 接続し、`stdin` / `stdout` を双方向バイト中継する。

use std::env;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process;
use std::thread;
use std::time::Duration;

fn main() {
    if let Ok(record_path) = env::var("NEXUM_TEST_RECORD_FILE")
        && let Ok(mut file) = File::create(&record_path)
    {
        let _ = writeln!(file, "PID={}", process::id());
        let has_auth_token = env::var_os("NEXUM_AUTH_TOKEN").is_some();
        let _ = writeln!(file, "HAS_NEXUM_AUTH_TOKEN={has_auth_token}");
        let has_daemon_secret = env::var_os("NEXUM_DAEMON_SECRET").is_some();
        let _ = writeln!(file, "HAS_NEXUM_DAEMON_SECRET={has_daemon_secret}");
        let has_parent_test_leak = env::var_os("NEXUM_TEST_PARENT_LEAK").is_some();
        let _ = writeln!(file, "HAS_NEXUM_TEST_PARENT_LEAK={has_parent_test_leak}");
        for arg in env::args().skip(1) {
            let _ = writeln!(file, "ARG={arg}");
        }
        let _ = file.flush();
    }

    if env::var("NEXUM_TEST_SSM_SHELL_MODE").as_deref() == Ok("1") {
        let mut input = String::new();
        let _ = io::stdin().read_to_string(&mut input);
        if input.contains("sleep_forever") {
            let _ = io::stdout().write_all(b"ssm-sleeping\n");
            let _ = io::stdout().flush();
            thread::sleep(Duration::from_secs(30));
            process::exit(0);
        }
        if input.contains("echo_test") {
            let _ = io::stdout().write_all(b"ssm-stdout-ok\n");
            let _ = io::stdout().flush();
            let _ = io::stderr().write_all(b"ssm-stderr-warn\n");
            let _ = io::stderr().flush();
            process::exit(7);
        }
        let first_line = input.lines().next().unwrap_or_default();
        let _ = writeln!(io::stdout(), "ssm-exec:{first_line}");
        let _ = io::stdout().flush();
        process::exit(0);
    }

    let addr = match env::var("NEXUM_TEST_TUNNEL_ADDR") {
        Ok(val) if !val.trim().is_empty() => val,
        _ => {
            eprintln!("NEXUM_TEST_TUNNEL_ADDR is not set");
            process::exit(2);
        }
    };

    let stream = match TcpStream::connect(&addr) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to connect to {addr}: {err}");
            process::exit(3);
        }
    };
    let _ = stream.set_nodelay(true);

    let mut read_half = match stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to clone tcp stream: {err}");
            process::exit(4);
        }
    };
    let mut write_half = stream;

    let stdin_to_tcp = thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if write_half.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = write_half.flush();
                }
            }
        }
        let _ = write_half.shutdown(Shutdown::Write);
    });

    let tcp_to_stdout = thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match read_half.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = stdout.flush();
                }
            }
        }
        let _ = read_half.shutdown(Shutdown::Read);
    });

    let _ = tcp_to_stdout.join();
    let _ = stdin_to_tcp.join();
}

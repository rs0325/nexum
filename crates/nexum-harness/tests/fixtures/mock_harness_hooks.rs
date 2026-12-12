//! `nexum-harness` 6 ライフサイクルフック検証用の決定論的モックバイナリ。
//!
//! 標準ライブラリのみで構成し、テスト実行時に `rustc` で 1 回だけコンパイルして
//! Linux / Windows 双方で同一動作させる。

use std::env;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::process;
use std::thread;
use std::time::Duration;

const FORBIDDEN_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "OPENROUTER_API_KEY",
];

fn assert_clean_env() {
    for (key, _) in env::vars() {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("NEXUM_") || FORBIDDEN_ENV_KEYS.iter().any(|k| *k == upper) {
            eprintln!("forbidden env leaked into hook process: {key}");
            process::exit(2);
        }
    }
}

fn read_all_stdin() -> String {
    let mut buf = String::new();
    let _ = io::stdin().read_to_string(&mut buf);
    buf
}

fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = json.find(&needle)?;
    let rest = &json[idx + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let inner = after_colon.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(inner[..end].to_owned())
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("verify_all");

    match mode {
        "verify_all" => {
            assert_clean_env();
            let input = read_all_stdin();
            let event = match extract_json_string_field(&input, "event") {
                Some(ev) => ev,
                None => {
                    eprintln!("missing event field in stdin JSON");
                    process::exit(3);
                }
            };
            if extract_json_string_field(&input, "session_id").is_none() {
                eprintln!("missing session_id field in stdin JSON");
                process::exit(3);
            }

            if let Some(pos) = args.iter().position(|a| a == "--log") {
                if let Some(log_path) = args.get(pos + 1) {
                    let mut file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(log_path)
                        .expect("open hook log file");
                    writeln!(file, "{event}").expect("write hook log line");
                }
            }

            println!(r#"{{"action":"continue"}}"#);
        }
        "stop_check" => {
            assert_clean_env();
            let input = read_all_stdin();
            if input.contains("[VERIFIED]") {
                println!(r#"{{"action":"continue"}}"#);
            } else {
                println!(
                    r#"{{"action":"reject","reject_reason":"missing [VERIFIED] marker in final output"}}"#
                );
            }
        }
        "fail_nonzero" => {
            let _ = read_all_stdin();
            eprintln!("forced hook failure for test");
            process::exit(1);
        }
        "hang" => {
            let _ = read_all_stdin();
            thread::sleep(Duration::from_secs(30));
        }
        "hang_short" => {
            let _ = read_all_stdin();
            thread::sleep(Duration::from_secs(2));
        }
        "grandchild_leak" => {
            let _ = read_all_stdin();
            if let Ok(exe) = env::current_exe() {
                let _ = process::Command::new(exe)
                    .arg("hang_short")
                    .stdin(process::Stdio::null())
                    .stdout(process::Stdio::inherit())
                    .stderr(process::Stdio::inherit())
                    .spawn();
            }
            // 親フックは即座に終了するが、孫プロセスが stdout/stderr パイプを継承し続ける
        }
        "large_output" => {
            let _ = read_all_stdin();
            let stdout_chunk = vec![b'A'; 256 * 1024];
            let stderr_chunk = vec![b'E'; 64 * 1024];
            let _ = io::stdout().write_all(&stdout_chunk);
            let _ = io::stdout().flush();
            let _ = io::stderr().write_all(&stderr_chunk);
            let _ = io::stderr().flush();
        }
        other => {
            eprintln!("unknown mock_harness_hooks mode: {other}");
            process::exit(4);
        }
    }
}

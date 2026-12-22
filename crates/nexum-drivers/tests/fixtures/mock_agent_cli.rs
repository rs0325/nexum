//! テスト専用の決定論的モックエージェント CLI（外部依存ゼロ・Rust 標準ライブラリのみ）。
//!
//! `--mode acp` または `--mode claude` で動作し、ローカルサブプロセス通信・ストリーミング・
//! キャンセル・複合終了判定・環境変数分離を決定論的に検証する。

use std::collections::BTreeMap;
use std::env;
use std::io::{self, BufRead, Write};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = find_flag_value(&args, "--mode").unwrap_or_else(|| "acp".to_owned());

    match mode.as_str() {
        "acp" => run_acp_mode(&args),
        "claude" => run_claude_mode(&args),
        "claude-early-exit" => {
            eprintln!("early exit real error reason");
            process::exit(42);
        }
        other => {
            eprintln!("unknown mock mode: {other}");
            process::exit(64);
        }
    }
}

fn find_flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().cloned();
        }
    }
    None
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

fn audit_sensitive_env_vars() -> Vec<String> {
    const BLOCKED: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "OPENROUTER_API_KEY",
    ];
    let mut leaked = Vec::new();
    for (key, _) in env::vars() {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("NEXUM_") || BLOCKED.contains(&upper.as_str()) {
            leaked.push(key);
        }
    }
    leaked.sort();
    leaked
}

fn write_json_line(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn run_acp_mode(args: &[String]) {
    let auth_required = has_flag(args, "--acp-auth-required");
    let prompt_auth_required = has_flag(args, "--acp-prompt-auth-required");
    let advertise_model = has_flag(args, "--acp-advertise-model");
    let reject_model = has_flag(args, "--acp-reject-model");
    let ignore_model = has_flag(args, "--acp-ignore-model");
    let return_model = find_flag_value(args, "--acp-return-model");
    let advertise_thought = has_flag(args, "--acp-advertise-thought-level");
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_for_reader = Arc::clone(&cancelled);
    let (tx, rx) = mpsc::channel::<JsonValue>();
    let (resp_tx, resp_rx) = mpsc::channel::<JsonValue>();

    thread::spawn(move || {
        let stdin = io::stdin();
        for line_res in stdin.lock().lines() {
            let Ok(line) = line_res else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = parse_json(trimmed) else {
                continue;
            };
            if val.get_str("method") == Some("session/cancel") {
                cancel_for_reader.store(true, Ordering::SeqCst);
                continue;
            }
            if val.get_str("method").is_none() && val.get("id").is_some() {
                if resp_tx.send(val).is_err() {
                    break;
                }
                continue;
            }
            if tx.send(val).is_err() {
                break;
            }
        }
    });

    let mut current_session_id = "acp-sess-001".to_owned();
    let mut current_model = "model-default".to_owned();
    let mut current_thought = "medium".to_owned();
    let mut next_perm_req_id: u64 = 9001;

    let build_config_options_json = |model: &str, thought: &str| -> Option<String> {
        let mut items = Vec::new();
        if advertise_model {
            items.push(format!(
                r#"{{"id":"model","name":"Model","category":"model","type":"select","currentValue":{},"options":[{{"value":"model-default","name":"Default"}},{{"value":"model-custom-pro","name":"Custom Pro"}}]}}"#,
                json_escape(model)
            ));
        }
        if advertise_thought {
            items.push(format!(
                r#"{{"id":"thought_level","name":"Thought Level","category":"thought_level","type":"select","currentValue":{},"options":[{{"value":"low","name":"Low"}},{{"value":"medium","name":"Medium"}},{{"value":"high","name":"High"}},{{"value":"xhigh","name":"Extra High"}}]}}"#,
                json_escape(thought)
            ));
        }
        if items.is_empty() {
            None
        } else {
            Some(format!("[{}]", items.join(",")))
        }
    };

    while let Ok(msg) = rx.recv() {
        let Some(method) = msg.get_str("method") else {
            continue;
        };
        let id_raw = msg
            .get("id")
            .map(JsonValue::to_json_string)
            .unwrap_or_else(|| "null".to_owned());

        match method {
            "initialize" => {
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true}},"agentInfo":{{"name":"mock-acp","version":"1.0.0"}}}}}}"#
                ));
            }
            "session/new" => {
                if auth_required {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32000,"message":"Authentication required"}}}}"#
                    ));
                    continue;
                }
                current_session_id = "acp-sess-001".to_owned();
                if let Some(opts_json) = build_config_options_json(&current_model, &current_thought)
                {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"sessionId":{},"configOptions":{opts_json}}}}}"#,
                        json_escape(&current_session_id)
                    ));
                } else {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"sessionId":{}}}}}"#,
                        json_escape(&current_session_id)
                    ));
                }
            }
            "session/load" => {
                if auth_required {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32000,"message":"Authentication required"}}}}"#
                    ));
                    continue;
                }
                if let Some(sid) = msg.get("params").and_then(|p| p.get_str("sessionId")) {
                    current_session_id = sid.to_owned();
                }
                if let Some(opts_json) = build_config_options_json(&current_model, &current_thought)
                {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"configOptions":{opts_json}}}}}"#
                    ));
                } else {
                    write_json_line(&format!(r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{}}}}"#));
                }
            }
            "session/set_config_option" => {
                let config_id = msg
                    .get("params")
                    .and_then(|p| p.get_str("configId"))
                    .unwrap_or("model");
                if config_id == "model" && reject_model {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32602,"message":"Unsupported model value"}}}}"#
                    ));
                    continue;
                }
                if let Some(val) = msg.get("params").and_then(|p| p.get_str("value")) {
                    if config_id == "thought_level" {
                        current_thought = val.to_owned();
                    } else if let Some(ref forced_model) = return_model {
                        current_model = forced_model.clone();
                    } else if !ignore_model {
                        current_model = val.to_owned();
                    }
                }
                let opts_json = build_config_options_json(&current_model, &current_thought)
                    .unwrap_or_else(|| "[]".to_owned());
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"configOptions":{opts_json}}}}}"#
                ));
            }
            "session/prompt" => {
                if prompt_auth_required {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32000,"message":"Authentication required"}}}}"#
                    ));
                    continue;
                }
                cancelled.store(false, Ordering::SeqCst);
                let prompt_text = msg
                    .get("params")
                    .and_then(|p| p.get("prompt"))
                    .and_then(JsonValue::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|block| block.get_str("text"))
                    .unwrap_or("");
                let sid_esc = json_escape(&current_session_id);

                if prompt_text.contains("MODEL_AUDIT") {
                    let report = format!("model:{current_model}");
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
                        json_escape(&report)
                    ));
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
                    ));
                    continue;
                }

                if prompt_text.contains("THOUGHT_AUDIT") {
                    let report = format!("thought:{current_thought}");
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
                        json_escape(&report)
                    ));
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
                    ));
                    continue;
                }

                if prompt_text.contains("ASK_QUESTION_EOF") {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call","toolCallId":"tc-ask-eof","title":"ask_question","name":"ask_question","status":"in_progress","rawInput":{{"questions":[{{"question":"続行しますか？","options":["はい","いいえ"]}}]}}}}}}}}"#
                    ));
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
                    ));
                    continue;
                }

                if prompt_text.contains("[PERMISSION]") {
                    // 前ターンの遅延レスポンスが残っていれば破棄する
                    while resp_rx.try_recv().is_ok() {}
                    let perm_req_id = next_perm_req_id;
                    next_perm_req_id += 1;
                    let perm_id_str = perm_req_id.to_string();

                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{perm_req_id},"method":"session/request_permission","params":{{"sessionId":{sid_esc},"toolCall":{{"toolCallId":"tc-perm-1","title":"run_shell_command","kind":"execute","status":"pending","rawInput":{{"cmd":"echo hi"}}}},"options":[{{"optionId":"allow_once","name":"Allow once","kind":"allow_once"}},{{"optionId":"allow_always","name":"Allow always","kind":"allow_always"}},{{"optionId":"reject_once","name":"Reject once","kind":"reject_once"}}]}}}}"#
                    ));

                    let mut resolved_outcome: Option<(String, Option<String>)> = None;
                    for _ in 0..400 {
                        if cancelled.load(Ordering::SeqCst) {
                            resolved_outcome = Some(("cancelled".to_owned(), None));
                            break;
                        }
                        match resp_rx.recv_timeout(Duration::from_millis(25)) {
                            Ok(resp) => {
                                let matches_id = resp
                                    .get("id")
                                    .map(JsonValue::to_json_string)
                                    .as_deref()
                                    == Some(perm_id_str.as_str());
                                if !matches_id {
                                    continue;
                                }
                                let outcome_obj =
                                    resp.get("result").and_then(|r| r.get("outcome"));
                                let kind = outcome_obj
                                    .and_then(|o| o.get_str("outcome"))
                                    .unwrap_or("cancelled")
                                    .to_owned();
                                let option_id = outcome_obj
                                    .and_then(|o| o.get_str("optionId"))
                                    .map(str::to_owned);
                                resolved_outcome = Some((kind, option_id));
                                break;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                resolved_outcome = Some(("cancelled".to_owned(), None));
                                break;
                            }
                        }
                    }

                    match resolved_outcome {
                        Some((kind, Some(option_id))) if kind == "selected" => {
                            let msg_text = format!("perm:selected:{option_id}");
                            write_json_line(&format!(
                                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
                                json_escape(&msg_text)
                            ));
                            write_json_line(&format!(
                                r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
                            ));
                        }
                        _ => {
                            write_json_line(&format!(
                                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"perm:cancelled"}}}}}}}}"#
                            ));
                            write_json_line(&format!(
                                r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"cancelled"}}}}"#
                            ));
                        }
                    }
                    continue;
                }

                if prompt_text.contains("ENV_AUDIT") {
                    let leaked = audit_sensitive_env_vars();
                    let report = if leaked.is_empty() {
                        "ENV_OK".to_owned()
                    } else {
                        format!("ENV_LEAK:{}", leaked.join(","))
                    };
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
                        json_escape(&report)
                    ));
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
                    ));
                    continue;
                }

                if prompt_text.contains("MISSING_IS_ERROR") {
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"usage":{{"input_tokens":3,"output_tokens":1}}}}"#
        ));
        return;
    }

    if prompt_text.contains("STREAM_TOOL_AND_MULTI_STEP") {
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"toolu_stream_1","name":"read_file","input":{{}}}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":"{{\"path\":"}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":"\"README.md\"}}"}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_stop","index":0}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"step-1-streamed "}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"assistant","session_id":{sid_esc},"message":{{"role":"assistant","content":[{{"type":"text","text":"step-1-duplicate"}}]}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"user","session_id":{sid_esc},"message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_stream_1","is_error":false,"content":"ok"}}]}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"assistant","session_id":{sid_esc},"message":{{"role":"assistant","content":[{{"type":"text","text":"step-2-non-streamed"}}]}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":10,"output_tokens":5}}}}"#
        ));
        return;
    }

    if prompt_text.contains("STEER_TOOL_WAIT") {
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call","toolCallId":"tc-steer-work","title":"run_shell_command","name":"run_shell_command","status":"in_progress","rawInput":{{"command":"sleep 1"}}}}}}}}"#
        ));
        let mut early_cancel = false;
        for _ in 0..8 {
            if cancelled.load(Ordering::SeqCst) {
                early_cancel = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if early_cancel {
            write_json_line(&format!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"cancel-too-early"}}}}}}}}"#
            ));
            write_json_line(&format!(
                r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"cancelled"}}}}"#
            ));
            continue;
        }
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call_update","toolCallId":"tc-steer-work","status":"completed","rawOutput":"work-done"}}}}}}"#
        ));
        let mut was_cancelled = false;
        for _ in 0..80 {
            if cancelled.load(Ordering::SeqCst) {
                was_cancelled = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let (msg_text, stop_reason) = if was_cancelled {
            ("after-tool-cancelled", "cancelled")
        } else {
            ("after-tool-no-cancel", "end_turn")
        };
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
            json_escape(msg_text)
        ));
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"{stop_reason}"}}}}"#
        ));
        continue;
    }

    if prompt_text.contains("STEER_SCHEDULE_WAIT") {
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call","toolCallId":"tc-steer-sched","title":"default_api:schedule","name":"default_api:schedule","status":"in_progress","rawInput":{{"DurationSeconds":60}}}}}}}}"#
        ));
        let mut was_cancelled = false;
        for _ in 0..80 {
            if cancelled.load(Ordering::SeqCst) {
                was_cancelled = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let (msg_text, stop_reason) = if was_cancelled {
            ("schedule-interrupted", "cancelled")
        } else {
            ("schedule-not-interrupted", "end_turn")
        };
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
            json_escape(msg_text)
        ));
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"{stop_reason}"}}}}"#
        ));
        continue;
    }

    if prompt_text.contains("STEER_REFUSAL") {
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"refusal-start"}}}}}}}}"#
        ));
        thread::sleep(Duration::from_millis(120));
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"refusal"}}}}"#
        ));
        continue;
    }

    if prompt_text.contains("STEER_ERROR") {
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"error-start"}}}}}}}}"#
        ));
        thread::sleep(Duration::from_millis(120));
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32603,"message":"simulated prompt error"}}}}"#
        ));
        continue;
    }

    if prompt_text.contains("STEER_LEAKED_TOOL") {
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call","toolCallId":"tc-leaked","title":"leaked_tool","name":"leaked_tool","status":"in_progress","rawInput":{{}}}}}}}}"#
        ));
        thread::sleep(Duration::from_millis(120));
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
        ));
        continue;
    }

    if prompt_text.starts_with("STEER_ECHO:") {
        let report = format!("echo:{prompt_text}|thought:{current_thought}");
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
            json_escape(&report)
        ));
        write_json_line(&format!(
            r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
        ));
        continue;
    }

    if prompt_text.contains("SLOW_CANCEL") {
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"slow-start"}}}}}}}}"#
                    ));
                    let mut was_cancelled = false;
                    for _ in 0..120 {
                        if cancelled.load(Ordering::SeqCst) {
                            was_cancelled = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    let stop_reason = if was_cancelled {
                        "cancelled"
                    } else {
                        "end_turn"
                    };
                    write_json_line(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"{stop_reason}"}}}}"#
                    ));
                    continue;
                }

                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_thought_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
                    json_escape(&format!("thought:{prompt_text}"))
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call","toolCallId":"tc-1","title":"read_file","name":"read_file","status":"in_progress","rawInput":{{"path":"README.md"}}}}}}}}"#
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","content":[{{"type":"content","content":{{"type":"text","text":"tool-output-1"}}}}]}}}}}}"#
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","status":"completed","rawOutput":"tool-done"}}}}}}"#
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"acp-chunk-1 "}}}}}}}}"#
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{}}}}}}}}}"#,
                    json_escape(&format!("acp-chunk-2:{prompt_text}"))
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":{sid_esc},"update":{{"sessionUpdate":"usage_update","used":42,"size":1000}}}}}}"#
                ));
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"stopReason":"end_turn"}}}}"#
                ));
            }
            _ => {
                write_json_line(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32601,"message":"method not found"}}}}"#
                ));
            }
        }
    }
}

fn run_claude_mode(args: &[String]) {
    let mut input_line = String::new();
    let _ = io::stdin().read_line(&mut input_line);
    let prompt_text = parse_json(input_line.trim())
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(|m| m.get_str("content"))
                .map(str::to_owned)
        })
        .unwrap_or_default();

    let resume_id = find_flag_value(args, "--resume");
    let fork_flag = has_flag(args, "--fork-session");
    let session_id = match (resume_id.as_deref(), fork_flag) {
        (Some(id), true) => format!("{id}-forked"),
        (Some(id), false) => id.to_owned(),
        (None, _) => "claude-sess-001".to_owned(),
    };
    let sid_esc = json_escape(&session_id);

    write_json_line(&format!(
        r#"{{"type":"system","subtype":"init","session_id":{sid_esc}}}"#
    ));

    if prompt_text.contains("ENV_AUDIT") {
        let leaked = audit_sensitive_env_vars();
        let report = if leaked.is_empty() {
            "ENV_OK".to_owned()
        } else {
            format!("ENV_LEAK:{}", leaked.join(","))
        };
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":{}}}}}}}"#,
            json_escape(&report)
        ));
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":5,"output_tokens":2}}}}"#
        ));
        return;
    }

    if prompt_text.contains("ARGS_ECHO") {
        let joined = args.join(" ");
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":{}}}}}}}"#,
            json_escape(&format!("ARGS:{joined}"))
        ));
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":8,"output_tokens":4}}}}"#
        ));
        return;
    }

    if prompt_text.contains("NONZERO_EXIT") {
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":3,"output_tokens":1}}}}"#
        ));
        eprintln!("simulated nonzero exit");
        process::exit(2);
    }

    if prompt_text.contains("MISSING_RESULT") {
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"partial-without-result"}}}}}}"#
        ));
        return;
    }

    if prompt_text.contains("RESULT_ERROR") {
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":true,"errors":["simulated claude failure"],"usage":{{"input_tokens":7,"output_tokens":0}}}}"#
        ));
        return;
    }

    if prompt_text.contains("MISSING_IS_ERROR") {
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"usage":{{"input_tokens":3,"output_tokens":1}}}}"#
        ));
        return;
    }

    if prompt_text.contains("STREAM_TOOL_AND_MULTI_STEP") {
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"toolu_stream_1","name":"read_file","input":{{}}}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":"{{\"path\":"}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":"\"README.md\"}}"}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_stop","index":0}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"step-1-streamed "}}}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"assistant","session_id":{sid_esc},"message":{{"role":"assistant","content":[{{"type":"text","text":"step-1-duplicate"}}]}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"user","session_id":{sid_esc},"message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_stream_1","is_error":false,"content":"ok"}}]}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"assistant","session_id":{sid_esc},"message":{{"role":"assistant","content":[{{"type":"text","text":"step-2-non-streamed"}}]}}}}"#
        ));
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":10,"output_tokens":5}}}}"#
        ));
        return;
    }

    if prompt_text.contains("SLOW_CANCEL") {
        write_json_line(&format!(
            r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"slow-claude-start"}}}}}}"#
        ));
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(50));
        }
        write_json_line(&format!(
            r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":1,"output_tokens":1}}}}"#
        ));
        return;
    }

    // 通常ストリーミング（stream_event + assistant 補完重複防止 + tool_result + result）
    write_json_line(&format!(
        r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"thinking_delta","thinking":"claude-thought"}}}}}}"#
    ));
    write_json_line(&format!(
        r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_start","content_block":{{"type":"tool_use","id":"toolu_1","name":"read_file","input":{{"path":"Cargo.toml"}}}}}}}}"#
    ));
    write_json_line(&format!(
        r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"claude-chunk-1 "}}}}}}"#
    ));
    write_json_line(&format!(
        r#"{{"type":"stream_event","session_id":{sid_esc},"event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":{}}}}}}}"#,
        json_escape(&format!("claude-chunk-2:{prompt_text}"))
    ));
    write_json_line(&format!(
        r#"{{"type":"assistant","session_id":{sid_esc},"message":{{"role":"assistant","content":[{{"type":"thinking","thinking":"claude-thought"}},{{"type":"tool_use","id":"toolu_1","name":"read_file","input":{{"path":"Cargo.toml"}}}},{{"type":"text","text":"duplicate-text-must-not-emit"}}]}}}}"#
    ));
    write_json_line(&format!(
        r#"{{"type":"user","session_id":{sid_esc},"message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","is_error":false,"content":"file-ok"}}]}}}}"#
    ));
    write_json_line(&format!(
        r#"{{"type":"result","session_id":{sid_esc},"is_error":false,"usage":{{"input_tokens":120,"output_tokens":45}}}}"#
    ));
}

// --- 最小 JSON パーサ（外部クレート依存ゼロ） ---

#[derive(Debug, Clone)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(map) => map.get(key),
            _ => None,
        }
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            Some(JsonValue::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(arr) => Some(arr.as_slice()),
            _ => None,
        }
    }

    fn to_json_string(&self) -> String {
        match self {
            JsonValue::Null => "null".to_owned(),
            JsonValue::Bool(b) => b.to_string(),
            JsonValue::Number(n) => n.clone(),
            JsonValue::Str(s) => json_escape(s),
            JsonValue::Array(arr) => {
                let items: Vec<String> = arr.iter().map(JsonValue::to_json_string).collect();
                format!("[{}]", items.join(","))
            }
            JsonValue::Object(map) => {
                let items: Vec<String> = map
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_escape(k), v.to_json_string()))
                    .collect();
                format!("{{{}}}", items.join(","))
            }
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn parse_json(input: &str) -> Result<JsonValue, ()> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.parse_value()
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, ()> {
        self.skip_ws();
        let &ch = self.bytes.get(self.pos).ok_or(())?;
        match ch {
            b'"' => self.parse_string().map(JsonValue::Str),
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b't' => self.expect_bytes(b"true").map(|()| JsonValue::Bool(true)),
            b'f' => self.expect_bytes(b"false").map(|()| JsonValue::Bool(false)),
            b'n' => self.expect_bytes(b"null").map(|()| JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            _ => Err(()),
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), ()> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn parse_string(&mut self) -> Result<String, ()> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or(())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(
                                self.bytes.get(self.pos..self.pos + 4).ok_or(())?,
                            )
                            .map_err(|_| ())?;
                            self.pos += 4;
                            let code = u32::from_str_radix(hex, 16).map_err(|_| ())?;
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                        _ => return Err(()),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    let s = std::str::from_utf8(&self.bytes[start..]).map_err(|_| ())?;
                    let ch = s.chars().next().ok_or(())?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err(())
    }

    fn parse_number(&mut self) -> Result<String, ()> {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.pos += 1;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .map(str::to_owned)
            .map_err(|_| ())
    }

    fn parse_array(&mut self) -> Result<JsonValue, ()> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, ()> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(()),
            }
        }
    }
}

//! 決定論的テスト専用 stdio MCP サーバーフィクスチャ（標準ライブラリのみ）。
//!
//! `rustc` で一時バイナリへコンパイルし、`rmcp` クライアントからの
//! `initialize` / `notifications/initialized` / `ping` / `tools/list` / `tools/call` を処理する。
//! 環境変数に API キーや `NEXUM_*` が漏洩していないかも `read_note(key="__env_check__")` で検証可能。

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut notes: HashMap<String, String> = HashMap::new();
    notes.insert("welcome".to_owned(), "hello-from-mock-mcp".to_owned());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let method = extract_json_string(trimmed, "method").unwrap_or_default();
        let Some(id_raw) = extract_json_raw_value(trimmed, "id") else {
            // 通知メッセージ（例: notifications/initialized）は応答不要。
            continue;
        };

        let response = match method.as_str() {
            "initialize" => {
                let proto = extract_json_string(trimmed, "protocolVersion")
                    .unwrap_or_else(|| "2025-03-26".to_owned());
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"protocolVersion":"{}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"mock-mcp-server","version":"0.1.0"}}}}}}"#,
                    escape_json(&proto)
                )
            }
            "ping" => format!(r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{}}}}"#),
            "tools/list" => {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"tools":[{{"name":"read_note","description":"Read a note by key","inputSchema":{{"type":"object","properties":{{"key":{{"type":"string"}}}},"required":["key"]}}}},{{"name":"write_note","description":"Write a note by key","inputSchema":{{"type":"object","properties":{{"key":{{"type":"string"}},"value":{{"type":"string"}}}},"required":["key","value"]}}}},{{"name":"delete_note","description":"Delete a note by key","inputSchema":{{"type":"object","properties":{{"key":{{"type":"string"}}}},"required":["key"]}}}}]}}}}"#
                )
            }
            "tools/call" => {
                let params_obj = extract_json_object(trimmed, "params").unwrap_or(trimmed);
                let tool_name = extract_top_level_string(params_obj, "name").unwrap_or_default();
                let args_obj = extract_json_object(params_obj, "arguments").unwrap_or(params_obj);
                let key = extract_top_level_string(args_obj, "key").unwrap_or_default();
                let value = extract_top_level_string(args_obj, "value").unwrap_or_default();

                let (text, is_error) = match tool_name.as_str() {
                    "read_note" => {
                        if key == "__env_check__" {
                            (check_sanitized_env(), false)
                        } else if let Some(val) = notes.get(&key) {
                            (val.clone(), false)
                        } else {
                            (format!("not_found:{key}"), true)
                        }
                    }
                    "write_note" => {
                        notes.insert(key.clone(), value);
                        (format!("written:{key}"), false)
                    }
                    "delete_note" => {
                        let existed = notes.remove(&key).is_some();
                        (format!("deleted:{key}:{existed}"), false)
                    }
                    other => (format!("unknown_tool:{other}"), true),
                };

                format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"result":{{"content":[{{"type":"text","text":"{}"}}],"isError":{is_error}}}}}"#,
                    escape_json(&text)
                )
            }
            _ => {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id_raw},"error":{{"code":-32601,"message":"method not found"}}}}"#
                )
            }
        };

        if writeln!(out, "{response}").is_err() || out.flush().is_err() {
            break;
        }
    }
}

fn check_sanitized_env() -> String {
    let blocked_keys = [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "OPENROUTER_API_KEY",
        "CODEX_API_KEY",
    ];
    for (k, _) in std::env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("NEXUM_") || blocked_keys.iter().any(|b| *b == upper) {
            return format!("LEAKED:{k}");
        }
    }
    let custom = std::env::var("MOCK_MCP_CUSTOM_VAR").unwrap_or_else(|_| "MISSING".to_owned());
    format!("CLEAN:{custom}")
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// JSON 文字列内から指定キーの文字列値を簡易抽出する（フィクスチャ専用）。
fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)?;
    let rest = &json[(start + needle.len())..];
    let colon = rest.find(':')?;
    let after_colon = rest[(colon + 1)..].trim_start();
    if !after_colon.starts_with('"') {
        return None;
    }
    let mut chars = after_colon[1..].chars();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(result),
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        '"' => result.push('"'),
                        '\\' => result.push('\\'),
                        'n' => result.push('\n'),
                        'r' => result.push('\r'),
                        't' => result.push('\t'),
                        other => result.push(other),
                    }
                }
            }
            c => result.push(c),
        }
    }
    None
}

/// 指定キーに対応するネスト済み JSON オブジェクト `{...}` スライスを抽出する。
fn extract_json_object<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)?;
    let rest = &json[(start + needle.len())..];
    let colon = rest.find(':')?;
    let after_colon = rest[(colon + 1)..].trim_start();
    if !after_colon.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in after_colon.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&after_colon[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

/// JSON オブジェクト文字列の直下（depth == 1）から指定キーの文字列値を抽出する。
fn extract_top_level_string(obj: &str, target_key: &str) -> Option<String> {
    let bytes = obj.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                let (s, next_i) = parse_quoted(&obj[i..])?;
                i += next_i;
                let rest = obj[i..].trim_start();
                if depth == 1 && s == target_key {
                    if let Some(after_colon) = rest.strip_prefix(':') {
                        let val_str = after_colon.trim_start();
                        if val_str.starts_with('"') {
                            let (val, _) = parse_quoted(val_str)?;
                            return Some(val);
                        }
                        return None;
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn parse_quoted(s: &str) -> Option<(String, usize)> {
    if !s.starts_with('"') {
        return None;
    }
    let mut result = String::new();
    let mut chars = s[1..].char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((result, idx + 2)),
            '\\' => {
                if let Some((_, esc)) = chars.next() {
                    match esc {
                        '"' => result.push('"'),
                        '\\' => result.push('\\'),
                        'n' => result.push('\n'),
                        'r' => result.push('\r'),
                        't' => result.push('\t'),
                        other => result.push(other),
                    }
                }
            }
            c => result.push(c),
        }
    }
    None
}

/// JSON 文字列内から指定キーの生値（数値または文字列リテラル）を抽出する。
fn extract_json_raw_value(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)?;
    let rest = &json[(start + needle.len())..];
    let colon = rest.find(':')?;
    let after_colon = rest[(colon + 1)..].trim_start();
    if after_colon.starts_with('"') {
        let s = extract_json_string(json, key)?;
        return Some(format!("\"{}\"", escape_json(&s)));
    }
    let end = after_colon
        .find(|c: char| matches!(c, ',' | '}' | ']' | ' ' | '\t' | '\r' | '\n'))
        .unwrap_or(after_colon.len());
    let token = &after_colon[..end];
    if token.is_empty() || token == "null" {
        return None;
    }
    Some(token.to_owned())
}

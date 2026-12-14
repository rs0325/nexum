//! VS Code / Cursor ワークスペースストレージ共通補助。
//!
//! `workspace.json` の RFC 8089 `file://` URI（Windows ドライブレター `/c:/...`・`%XX`
//! パーセントエンコード・`.code-workspace` フォールバック）を 3OS で安全にローカルパスへ解決する。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::common::{dedup_paths, default_home_dir, strip_utf8_bom};

const MAX_WORKSPACE_JSON_BYTES: u64 = 1024 * 1024;

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// パーセントエンコード（`%XX`）を UTF-8 文字列へデコードする。
pub fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// RFC 8089 `file://` URI（または素のローカルパス）をローカル `PathBuf` へ変換する。
///
/// - `file:///c%3A/repo/app` / `file:///c:/repo/app` → `C:\repo\app`
/// - `file:///Users/dev/project` → `/Users/dev/project`
/// - `vscode-remote://...` 等の非ローカル URI は `None` を返す。
pub fn decode_file_uri(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("file://") {
        // 他のスキーム（vscode-remote://, http://, https:// 等）は非ローカル扱い
        if let Some(colon_idx) = trimmed.find("://")
            && colon_idx > 1
        {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }

    let after_scheme = &trimmed[7..];
    let raw_path = if let Some(rest) = after_scheme.strip_prefix('/') {
        // file:///...
        format!("/{rest}")
    } else if after_scheme
        .as_bytes()
        .get(..10)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"localhost/"))
    {
        // file://localhost/...
        format!("/{}", &after_scheme[10..])
    } else {
        // file://server/share/... (UNC)
        let decoded = percent_decode_utf8(after_scheme);
        let unc = format!(r"\\{}", decoded.replace('/', r"\"));
        return Some(PathBuf::from(unc));
    };

    // クエリやフラグメントがあれば除去
    let path_only = raw_path.split(['?', '#']).next().unwrap_or(&raw_path);
    let decoded = percent_decode_utf8(path_only);

    // Windows ドライブレター形式: `/c:/...` または `/C:/...`
    let b = decoded.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        let drive = (b[1] as char).to_ascii_uppercase();
        let rest = &decoded[2..];
        let normalized = if rest == ":" {
            format!("{drive}:\\")
        } else {
            format!("{drive}{}", rest.replace('/', "\\"))
        };
        return Some(PathBuf::from(normalized));
    }

    Some(PathBuf::from(decoded))
}

fn read_small_json(path: &Path) -> Option<Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_WORKSPACE_JSON_BYTES {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(strip_utf8_bom(&content)).ok()
}

fn resolve_code_workspace_file(ws_file: &Path) -> Option<PathBuf> {
    let val = read_small_json(ws_file)?;
    let folders = val.get("folders").and_then(Value::as_array)?;
    let first = folders.first()?.as_object()?;
    if let Some(uri) = first.get("uri").and_then(Value::as_str)
        && let Some(decoded) = decode_file_uri(uri)
    {
        return Some(decoded);
    }
    if let Some(path_str) = first
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(path_str);
        if p.is_absolute() {
            return Some(p);
        }
        if let Some(parent) = ws_file.parent() {
            return Some(parent.join(p));
        }
        return Some(p);
    }
    None
}

/// `workspaceStorage/<hash>/workspace.json` からローカルのプロジェクトフォルダパスを解決する。
pub fn resolve_vscode_workspace_folder(workspace_dir: &Path) -> Option<PathBuf> {
    let ws_json_path = workspace_dir.join("workspace.json");
    let val = read_small_json(&ws_json_path)?;
    let obj = val.as_object()?;

    if let Some(folder_uri) = obj.get("folder").and_then(Value::as_str)
        && let Some(path) = decode_file_uri(folder_uri)
    {
        return Some(path);
    }

    if let Some(ws_uri) = obj.get("workspace").and_then(Value::as_str)
        && let Some(ws_file) = decode_file_uri(ws_uri)
        && let Some(resolved) = resolve_code_workspace_file(&ws_file)
    {
        return Some(resolved);
    }

    None
}

/// `workspace.json` から `cwd_hint` 用の文字列を解決する。
pub fn resolve_workspace_folder_hint(workspace_dir: &Path) -> Option<String> {
    resolve_vscode_workspace_folder(workspace_dir).map(|p| p.to_string_lossy().into_owned())
}

/// 対象 OS とアプリ名リスト（`"Code"`, `"Code - Insiders"`, `"Cursor"` 等）から
/// 3OS の `User` 設定ディレクトリ一覧を解決する（テスト用に環境変数参照を注入可能）。
pub fn resolve_editor_user_dirs_with_env<F>(
    os: &str,
    app_names: &[&str],
    get_env: F,
) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let home = if os == "windows" {
        get_env("USERPROFILE")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| get_env("HOME").filter(|s| !s.trim().is_empty()))
            .map(|s| PathBuf::from(s.trim()))
    } else {
        get_env("HOME")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| get_env("USERPROFILE").filter(|s| !s.trim().is_empty()))
            .map(|s| PathBuf::from(s.trim()))
    };

    let mut dirs = Vec::new();
    match os {
        "windows" => {
            if let Some(appdata) = get_env("APPDATA").filter(|s| !s.trim().is_empty()) {
                let base = PathBuf::from(appdata.trim());
                for app in app_names {
                    dirs.push(base.join(app).join("User"));
                }
            }
        }
        "macos" => {
            if let Some(h) = &home {
                let base = h.join("Library").join("Application Support");
                for app in app_names {
                    dirs.push(base.join(app).join("User"));
                }
            }
        }
        _ => {
            if let Some(xdg) = get_env("XDG_CONFIG_HOME").filter(|s| !s.trim().is_empty()) {
                let base = PathBuf::from(xdg.trim());
                for app in app_names {
                    dirs.push(base.join(app).join("User"));
                }
            }
            if let Some(h) = &home {
                let base = h.join(".config");
                for app in app_names {
                    dirs.push(base.join(app).join("User"));
                }
            }
        }
    }

    dedup_paths(dirs)
}

/// 現在の OS 環境で対象エディタの `User` ディレクトリ一覧を取得する。
pub fn default_editor_user_dirs(app_names: &[&str]) -> Vec<PathBuf> {
    let mut dirs = resolve_editor_user_dirs_with_env(std::env::consts::OS, app_names, |k| {
        std::env::var(k).ok()
    });
    if dirs.is_empty()
        && let Some(home) = default_home_dir()
    {
        for app in app_names {
            dirs.push(home.join(".config").join(app).join("User"));
        }
    }
    dirs
}

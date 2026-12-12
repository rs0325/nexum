//! Loopback 認証トークン生成・定数時間比較・安全なファイル保存。

use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;

/// 暗号学的乱数から 32 バイト（64 文字 hex）の認証トークンを生成する。
pub fn generate_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(format!("CSPRNG failed: {err}")))?;
    Ok(hex_encode(&bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// タイミング攻撃を防ぐための定数時間バイト列比較。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = black_box(a.len() ^ b.len());
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = black_box(if i < a.len() { a[i] } else { 0 });
        let y = black_box(if i < b.len() { b[i] } else { 0 });
        diff = black_box(diff | usize::from(x ^ y));
    }
    black_box(diff) == 0
}

/// `Authorization: Bearer <token>` ヘッダからトークンを抽出する。
pub fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    } else {
        None
    }
}

/// トークン検証（定数時間比較）。
pub fn verify_token(expected: &str, candidate: Option<&str>) -> bool {
    match candidate {
        Some(value) => constant_time_eq(expected.as_bytes(), value.as_bytes()),
        None => false,
    }
}

/// データディレクトリを作成し、新規作成時は Unix で権限 `0o700` を設定する。
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;

    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }

    #[cfg(not(unix))]
    let _ = existed;

    Ok(())
}

/// ランダム hex サフィックス付きの一時ファイルパスを生成する。
fn generate_temp_path(parent: &Path, dest_path: &Path) -> io::Result<PathBuf> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|err| io::Error::other(format!("CSPRNG failed: {err}")))?;
    let file_name = dest_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("runtime");
    Ok(parent.join(format!(".{file_name}.{}.tmp", hex_encode(&nonce))))
}

/// 任意バイト列を予測不能な一時ファイル経由でアトミックに保存する。
/// Unix ではファイル権限 `0o600`（親ディレクトリ新規作成時は `0o700`）を設定する。
pub fn write_atomic_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "target path has no parent dir")
    })?;
    ensure_private_dir(parent)?;

    let tmp_path = generate_temp_path(parent, path)?;
    let write_result = (|| -> io::Result<()> {
        let mut file = create_private_file(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    replace_file(&tmp_path, path)
}

/// トークンファイルを一時ファイル経由でアトミックに保存する。
/// Unix では権限 `0o600` を設定する。
pub fn write_token_file(path: &Path, token: &str) -> io::Result<()> {
    write_atomic_file(path, token.as_bytes())
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// ファイルをアトミックに置き換える。
/// `std::fs::rename` は Windows でも既存ファイルを直接置換するため、事前削除を行わない。
pub fn replace_file(tmp_path: &Path, dest_path: &Path) -> io::Result<()> {
    fs::rename(tmp_path, dest_path).inspect_err(|_| {
        let _ = fs::remove_file(tmp_path);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn constant_time_eqの動作検証() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abcde"));
        assert!(!constant_time_eq(b"abcde", b"abcdef"));
        assert!(!constant_time_eq(b"a", b""));
    }

    #[test]
    fn extract_bearer_tokenの動作検証() {
        let mut headers = HeaderMap::new();
        assert_eq!(extract_bearer_token(&headers), None);

        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc123"));
        assert_eq!(extract_bearer_token(&headers), Some("abc123"));

        headers.insert(AUTHORIZATION, HeaderValue::from_static("bearer   xyz789  "));
        assert_eq!(extract_bearer_token(&headers), Some("xyz789"));

        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        assert_eq!(extract_bearer_token(&headers), None);

        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer    "));
        assert_eq!(extract_bearer_token(&headers), None);
    }
}

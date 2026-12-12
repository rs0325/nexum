//! `russh-sftp 4.0.0` を用いた SFTP 7 操作実装とパス・サイズ防御。
//!
//! - ヌルバイト混入パスおよび空パスを厳格拒否する。
//! - 単一 RPC の読込・書込サイズ上限を **4 MiB (`4 * 1024 * 1024` bytes)** に強制する。

use std::io::SeekFrom;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nexum_contracts::{
    ErrorCode, SftpEntry, SftpEntryKind, SftpListDirResult, SftpMutationResult, SftpReadFileResult,
    SftpWriteFileResult,
};
use nexum_core::driver::{BoxFuture, DriverError};
use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::Metadata;
use russh_sftp::protocol::FileType;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

/// 単一 SFTP RPC の読込・書込サイズ上限（4 MiB）。
pub const MAX_SFTP_RPC_BYTES: usize = 4 * 1024 * 1024;

/// 4 MiB ペイロードに対する標準 Base64 文字列の最大長。
const MAX_SFTP_BASE64_LEN: usize = MAX_SFTP_RPC_BYTES.div_ceil(3) * 4;

/// SFTP パスの安全性を検証する（空パス・ヌルバイト混入を拒否）。
pub fn validate_sftp_path(path: &str) -> Result<(), DriverError> {
    if path.is_empty() {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "SFTP path must not be empty".to_owned(),
        });
    }
    if path.contains('\0') {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "SFTP path must not contain NUL bytes".to_owned(),
        });
    }
    Ok(())
}

/// `russh-sftp` の `Metadata` を契約型 `SftpEntry` へ変換する。
pub fn metadata_to_entry(name: String, path: String, meta: &Metadata) -> SftpEntry {
    let kind = match meta.file_type() {
        FileType::File => SftpEntryKind::File,
        FileType::Dir => SftpEntryKind::Directory,
        FileType::Symlink => SftpEntryKind::Symlink,
        FileType::Other => SftpEntryKind::Other,
    };
    let modified_at_ms = meta.mtime.map(|secs| u64::from(secs).saturating_mul(1000));
    SftpEntry {
        name,
        path,
        kind,
        size_bytes: meta.size.unwrap_or(0),
        permissions: meta.permissions,
        modified_at_ms,
    }
}

fn map_sftp_err(op: &str, err: russh_sftp::client::error::Error) -> DriverError {
    DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("SFTP {op} failed: {err}"),
    }
}

/// `sftp.list_dir` 実装。
pub async fn sftp_list_dir(
    sftp: &SftpSession,
    path: &str,
) -> Result<SftpListDirResult, DriverError> {
    validate_sftp_path(path)?;
    let read_dir = sftp
        .read_dir(path)
        .await
        .map_err(|err| map_sftp_err("list_dir", err))?;

    let mut entries = Vec::new();
    let trimmed_base = path.trim_end_matches('/');
    for entry in read_dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let child_path = if trimmed_base.is_empty() {
            format!("/{name}")
        } else {
            format!("{trimmed_base}/{name}")
        };
        let meta = entry.metadata();
        entries.push(metadata_to_entry(name, child_path, &meta));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(SftpListDirResult {
        path: path.to_owned(),
        entries,
    })
}

/// `sftp.stat` 実装。
pub async fn sftp_stat(sftp: &SftpSession, path: &str) -> Result<SftpEntry, DriverError> {
    validate_sftp_path(path)?;
    let meta = sftp
        .metadata(path)
        .await
        .map_err(|err| map_sftp_err("stat", err))?;
    let name = basename_of(path);
    Ok(metadata_to_entry(name, path.to_owned(), &meta))
}

/// `sftp.read_file` 実装（単一 RPC 上限 4 MiB 強制）。
pub async fn sftp_read_file(
    sftp: &SftpSession,
    path: &str,
    offset: Option<u64>,
    max_bytes: Option<u32>,
) -> Result<SftpReadFileResult, DriverError> {
    validate_sftp_path(path)?;
    if let Some(requested) = max_bytes
        && (requested as usize) > MAX_SFTP_RPC_BYTES
    {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!(
                "SFTP read max_bytes ({requested}) exceeds 4 MiB limit ({MAX_SFTP_RPC_BYTES})"
            ),
        });
    }

    let limit = max_bytes.map(|v| v as usize).unwrap_or(MAX_SFTP_RPC_BYTES);
    let start_offset = offset.unwrap_or(0);

    let meta = sftp
        .metadata(path)
        .await
        .map_err(|err| map_sftp_err("stat", err))?;
    let total_size_bytes = meta.size.unwrap_or(0);

    if start_offset >= total_size_bytes {
        return Ok(SftpReadFileResult {
            path: path.to_owned(),
            content_base64: String::new(),
            bytes_read: 0,
            total_size_bytes,
            eof: true,
        });
    }

    let mut file = sftp
        .open(path)
        .await
        .map_err(|err| map_sftp_err("open", err))?;

    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset))
            .await
            .map_err(|err| DriverError::Coded {
                code: ErrorCode::RemoteConnectionFailed,
                message: format!("SFTP seek failed: {err}"),
            })?;
    }

    let remaining = total_size_bytes.saturating_sub(start_offset);
    let cap = usize::try_from(remaining).map_or(limit, |rem| limit.min(rem));
    let mut buf = Vec::with_capacity(cap);
    let mut chunk = [0u8; 32 * 1024];
    let mut hit_eof = false;
    while buf.len() < limit {
        let to_read = (limit - buf.len()).min(chunk.len());
        let n = file
            .read(&mut chunk[..to_read])
            .await
            .map_err(|err| DriverError::Coded {
                code: ErrorCode::RemoteConnectionFailed,
                message: format!("SFTP read_file failed: {err}"),
            })?;
        if n == 0 {
            hit_eof = true;
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let _ = file.close().await;

    let bytes_read = buf.len() as u64;
    let eof = hit_eof || start_offset.saturating_add(bytes_read) >= total_size_bytes;

    Ok(SftpReadFileResult {
        path: path.to_owned(),
        content_base64: BASE64_STANDARD.encode(&buf),
        bytes_read,
        total_size_bytes,
        eof,
    })
}

/// `sftp.write_file` 実装（単一 RPC 上限 4 MiB 強制・親作成・アトミック置換対応）。
pub async fn sftp_write_file(
    sftp: &SftpSession,
    path: &str,
    content_base64: &str,
    create_parents: bool,
    atomic: bool,
) -> Result<SftpWriteFileResult, DriverError> {
    validate_sftp_path(path)?;

    if content_base64.len() > MAX_SFTP_BASE64_LEN {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!(
                "SFTP write base64 payload ({} bytes) exceeds 4 MiB limit ({MAX_SFTP_RPC_BYTES})",
                content_base64.len()
            ),
        });
    }

    let data = BASE64_STANDARD
        .decode(content_base64)
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!("invalid base64 payload for sftp.write_file: {err}"),
        })?;

    if data.len() > MAX_SFTP_RPC_BYTES {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!(
                "SFTP write payload ({} bytes) exceeds 4 MiB limit ({MAX_SFTP_RPC_BYTES})",
                data.len()
            ),
        });
    }

    if create_parents && let Some(parent) = parent_of(path) {
        ensure_dir_recursive(sftp, parent).await?;
    }

    if atomic {
        let tmp_path = build_atomic_temp_path(path);
        let write_res = write_raw_file(sftp, &tmp_path, &data).await;
        if let Err(err) = write_res {
            let _ = sftp.remove_file(&tmp_path).await;
            return Err(err);
        }

        match sftp.posix_rename(&tmp_path, path).await {
            Ok(true) => {}
            Ok(false) => {
                // posix-rename 未対応サーバー向けフォールバック
                if sftp.try_exists(path).await.unwrap_or(false) {
                    let _ = sftp.remove_file(path).await;
                }
                if let Err(err) = sftp.rename(&tmp_path, path).await {
                    let _ = sftp.remove_file(&tmp_path).await;
                    return Err(map_sftp_err("rename", err));
                }
            }
            Err(err) => {
                let _ = sftp.remove_file(&tmp_path).await;
                return Err(map_sftp_err("posix_rename", err));
            }
        }
    } else {
        write_raw_file(sftp, path, &data).await?;
    }

    Ok(SftpWriteFileResult {
        path: path.to_owned(),
        bytes_written: data.len() as u64,
    })
}

async fn write_raw_file(sftp: &SftpSession, path: &str, data: &[u8]) -> Result<(), DriverError> {
    let mut file = sftp
        .create(path)
        .await
        .map_err(|err| map_sftp_err("create", err))?;
    file.write_all(data)
        .await
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("SFTP write_file failed: {err}"),
        })?;
    file.flush().await.map_err(|err| DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("SFTP flush failed: {err}"),
    })?;
    file.close()
        .await
        .map_err(|err| map_sftp_err("close", err.into()))?;
    Ok(())
}

/// `sftp.mkdir` 実装。
pub async fn sftp_mkdir(
    sftp: &SftpSession,
    path: &str,
    recursive: bool,
) -> Result<SftpMutationResult, DriverError> {
    validate_sftp_path(path)?;
    if recursive {
        ensure_dir_recursive(sftp, path).await?;
    } else {
        sftp.create_dir(path)
            .await
            .map_err(|err| map_sftp_err("mkdir", err))?;
    }
    Ok(SftpMutationResult {
        ok: true,
        path: path.to_owned(),
    })
}

/// `sftp.remove` 実装。
pub async fn sftp_remove(
    sftp: &SftpSession,
    path: &str,
    recursive: bool,
) -> Result<SftpMutationResult, DriverError> {
    validate_sftp_path(path)?;
    let meta = sftp
        .symlink_metadata(path)
        .await
        .map_err(|err| map_sftp_err("lstat", err))?;

    if meta.file_type() == FileType::Dir {
        if recursive {
            remove_dir_recursive(sftp, path).await?;
        } else {
            sftp.remove_dir(path)
                .await
                .map_err(|err| map_sftp_err("rmdir", err))?;
        }
    } else {
        sftp.remove_file(path)
            .await
            .map_err(|err| map_sftp_err("remove", err))?;
    }

    Ok(SftpMutationResult {
        ok: true,
        path: path.to_owned(),
    })
}

/// `sftp.rename` 実装。
pub async fn sftp_rename(
    sftp: &SftpSession,
    from_path: &str,
    to_path: &str,
) -> Result<SftpMutationResult, DriverError> {
    validate_sftp_path(from_path)?;
    validate_sftp_path(to_path)?;

    match sftp.posix_rename(from_path, to_path).await {
        Ok(true) => {}
        Ok(false) => {
            sftp.rename(from_path, to_path)
                .await
                .map_err(|err| map_sftp_err("rename", err))?;
        }
        Err(err) => {
            return Err(map_sftp_err("posix_rename", err));
        }
    }
    Ok(SftpMutationResult {
        ok: true,
        path: to_path.to_owned(),
    })
}

fn ensure_dir_recursive<'a>(
    sftp: &'a SftpSession,
    path: &'a str,
) -> BoxFuture<'a, Result<(), DriverError>> {
    Box::pin(async move {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(());
        }
        if sftp.try_exists(trimmed).await.unwrap_or(false) {
            return Ok(());
        }
        if let Some(parent) = parent_of(trimmed)
            && !parent.is_empty()
            && parent != trimmed
        {
            ensure_dir_recursive(sftp, parent).await?;
        }
        match sftp.create_dir(trimmed).await {
            Ok(()) => Ok(()),
            Err(_) if sftp.try_exists(trimmed).await.unwrap_or(false) => Ok(()),
            Err(err) => Err(map_sftp_err("mkdir", err)),
        }
    })
}

fn remove_dir_recursive<'a>(
    sftp: &'a SftpSession,
    path: &'a str,
) -> BoxFuture<'a, Result<(), DriverError>> {
    Box::pin(async move {
        let read_dir = sftp
            .read_dir(path)
            .await
            .map_err(|err| map_sftp_err("read_dir", err))?;
        let trimmed = path.trim_end_matches('/');
        for entry in read_dir {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let child_path = if trimmed.is_empty() {
                format!("/{name}")
            } else {
                format!("{trimmed}/{name}")
            };
            if entry.metadata().file_type() == FileType::Dir {
                remove_dir_recursive(sftp, &child_path).await?;
            } else {
                sftp.remove_file(&child_path)
                    .await
                    .map_err(|err| map_sftp_err("remove_file", err))?;
            }
        }
        sftp.remove_dir(path)
            .await
            .map_err(|err| map_sftp_err("remove_dir", err))?;
        Ok(())
    })
}

fn basename_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

fn parent_of(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/")
    } else {
        Some(&trimmed[..idx])
    }
}

fn build_atomic_temp_path(path: &str) -> String {
    let tmp_name = format!(".sftp-atomic.tmp.{}", Uuid::new_v4());
    match parent_of(path) {
        Some("/") => format!("/{tmp_name}"),
        Some(parent) => format!("{parent}/{tmp_name}"),
        None => tmp_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ヌルバイト混入パスと空パスを拒否する() {
        assert_eq!(
            validate_sftp_path("").unwrap_err().error_code(),
            ErrorCode::InvalidParams
        );
        assert_eq!(
            validate_sftp_path("/tmp/foo\0bar")
                .unwrap_err()
                .error_code(),
            ErrorCode::InvalidParams
        );
        assert!(validate_sftp_path("/tmp/ok.txt").is_ok());
    }

    #[test]
    fn ルート直下ファイルのアトミック一時パスが二重スラッシュにならない() {
        let root_tmp = build_atomic_temp_path("/hello.txt");
        assert!(root_tmp.starts_with("/.sftp-atomic.tmp."));
        assert!(!root_tmp.starts_with("//"));

        let nested_tmp = build_atomic_temp_path("/work/dir/hello.txt");
        assert!(nested_tmp.starts_with("/work/dir/.sftp-atomic.tmp."));

        let rel_tmp = build_atomic_temp_path("hello.txt");
        assert!(rel_tmp.starts_with(".sftp-atomic.tmp."));
    }
}

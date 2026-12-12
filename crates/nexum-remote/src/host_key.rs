//! SSH サーバーホスト鍵検証（`StrictKnownHosts` / `AcceptNew` / `PinnedSha256`）。
//!
//! - `<data_dir>/known_hosts`（OpenSSH 互換形式）との厳格照合と原子的追記を提供する。
//! - `PinnedSha256` は定数時間比較で検証し、不一致時は MITM 保護のため即座に拒否する。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use nexum_contracts::{ErrorCode, HostKeyPolicy};
use nexum_core::driver::DriverError;
use russh::keys::{HashAlg, PublicKey};
use uuid::Uuid;

/// 同一プロセス内の `known_hosts` 読み書き競合を防ぐロック。
fn known_hosts_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// サーバー公開鍵の OpenSSH 互換 `SHA256:<base64>` 指紋を算出する。
pub fn public_key_sha256_fingerprint(public_key: &PublicKey) -> String {
    public_key.fingerprint(HashAlg::Sha256).to_string()
}

/// 定数時間バイト列比較（タイミングサイドチャネル防止）。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_match = a.len() == b.len();
    let max_len = a.len().max(b.len());
    let mut diff: u8 = 0;
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    len_match && diff == 0
}

/// OpenSSH `known_hosts` 形式のホスト表記を返す（ポート 22 は `host`、それ以外は `[host]:port`）。
pub fn format_known_hosts_host(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    }
}

/// サーバー公開鍵を `HostKeyPolicy` に従って検証する。
///
/// 検証成功時はサーバーの `SHA256:<base64>` 指紋を返す。
pub fn verify_server_host_key(
    host: &str,
    port: u16,
    policy: &HostKeyPolicy,
    known_hosts_path: &Path,
    server_key: &PublicKey,
) -> Result<String, DriverError> {
    let actual_fp = public_key_sha256_fingerprint(server_key);

    match policy {
        HostKeyPolicy::PinnedSha256 { fingerprint } => {
            let expected = normalize_sha256_fingerprint(fingerprint)?;
            if constant_time_eq(actual_fp.as_bytes(), expected.as_bytes()) {
                Ok(actual_fp)
            } else {
                Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!(
                        "host key fingerprint mismatch for {host}:{port}: expected {expected}, got {actual_fp}"
                    ),
                })
            }
        }
        HostKeyPolicy::StrictKnownHosts => {
            let _guard = known_hosts_lock().lock().unwrap_or_else(|e| e.into_inner());
            match check_known_hosts_entry(host, port, server_key, known_hosts_path)? {
                KnownHostLookup::Matched => Ok(actual_fp),
                KnownHostLookup::NotFound => Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!(
                        "host key for {host}:{port} ({actual_fp}) is not present in known_hosts (strict policy)"
                    ),
                }),
                KnownHostLookup::Mismatch => Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!(
                        "host key mismatch for {host}:{port} ({actual_fp}): possible MITM attack"
                    ),
                }),
            }
        }
        HostKeyPolicy::AcceptNew => {
            let _guard = known_hosts_lock().lock().unwrap_or_else(|e| e.into_inner());
            match check_known_hosts_entry(host, port, server_key, known_hosts_path)? {
                KnownHostLookup::Matched => Ok(actual_fp),
                KnownHostLookup::Mismatch => Err(DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!(
                        "host key mismatch for {host}:{port} ({actual_fp}): existing known_hosts entry differs (MITM protection)"
                    ),
                }),
                KnownHostLookup::NotFound => {
                    append_known_hosts_atomic(host, port, server_key, known_hosts_path)?;
                    Ok(actual_fp)
                }
            }
        }
    }
}

/// `<data_dir>/known_hosts` のパスを組み立てる。
pub fn known_hosts_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("known_hosts")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownHostLookup {
    Matched,
    NotFound,
    Mismatch,
}

fn normalize_sha256_fingerprint(raw: &str) -> Result<String, DriverError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "pinned host key fingerprint must not be empty".to_owned(),
        });
    }
    if trimmed.starts_with("SHA256:") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("SHA256:{trimmed}"))
    }
}

fn check_known_hosts_entry(
    host: &str,
    port: u16,
    server_key: &PublicKey,
    known_hosts_path: &Path,
) -> Result<KnownHostLookup, DriverError> {
    if !known_hosts_path.exists() {
        return Ok(KnownHostLookup::NotFound);
    }

    let recorded = russh::keys::known_hosts::known_host_keys_path(host, port, known_hosts_path)
        .map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to parse known_hosts: {err}"),
        })?;

    if recorded.is_empty() {
        return Ok(KnownHostLookup::NotFound);
    }

    if recorded.iter().any(|(_, key)| key == server_key) {
        Ok(KnownHostLookup::Matched)
    } else {
        Ok(KnownHostLookup::Mismatch)
    }
}

/// `known_hosts` へ書き込むホスト文字列に空白・改行・制御文字・NUL が含まれないことを検証する。
fn validate_known_hosts_host(host: &str) -> Result<(), DriverError> {
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "SSH host must not be empty or contain whitespace/control characters"
                .to_owned(),
        });
    }
    Ok(())
}

/// `known_hosts` へ 1 行を原子的に追記する（親ディレクトリ作成 + 同一ディレクトリ一時ファイル置換）。
fn append_known_hosts_atomic(
    host: &str,
    port: u16,
    server_key: &PublicKey,
    known_hosts_path: &Path,
) -> Result<(), DriverError> {
    validate_known_hosts_host(host)?;

    let parent = known_hosts_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("failed to create known_hosts directory: {err}"),
    })?;

    let mut content = if known_hosts_path.exists() {
        fs::read_to_string(known_hosts_path).map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to read known_hosts: {err}"),
        })?
    } else {
        String::new()
    };

    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }

    let host_entry = format_known_hosts_host(host, port);
    let openssh_key = server_key.to_openssh().map_err(|err| DriverError::Coded {
        code: ErrorCode::RemoteConnectionFailed,
        message: format!("failed to encode server public key: {err}"),
    })?;
    content.push_str(&host_entry);
    content.push(' ');
    content.push_str(openssh_key.trim());
    content.push('\n');

    let tmp_path = parent.join(format!(".known_hosts.tmp.{}", Uuid::new_v4()));
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to create temporary known_hosts file: {err}"),
        })?;
        file.write_all(content.as_bytes())
            .map_err(|err| DriverError::Coded {
                code: ErrorCode::RemoteConnectionFailed,
                message: format!("failed to write temporary known_hosts file: {err}"),
            })?;
        file.sync_all().map_err(|err| DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to sync temporary known_hosts file: {err}"),
        })?;
    }

    if let Err(err) = fs::rename(&tmp_path, known_hosts_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DriverError::Coded {
            code: ErrorCode::RemoteConnectionFailed,
            message: format!("failed to atomically replace known_hosts: {err}"),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use russh::keys::{Algorithm, PrivateKey};

    use super::*;

    fn generate_ed25519_public_key() -> PublicKey {
        let key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519)
            .expect("ed25519 key generation");
        key.public_key().clone()
    }

    #[test]
    fn pinned_sha256は一致時のみ許可し不一致時は拒否する() {
        let dir = tempfile::tempdir().unwrap();
        let kh = known_hosts_file_path(dir.path());
        let key1 = generate_ed25519_public_key();
        let key2 = generate_ed25519_public_key();
        let fp1 = public_key_sha256_fingerprint(&key1);

        let ok = verify_server_host_key(
            "127.0.0.1",
            2222,
            &HostKeyPolicy::PinnedSha256 {
                fingerprint: fp1.clone(),
            },
            &kh,
            &key1,
        )
        .unwrap();
        assert_eq!(ok, fp1);

        let err = verify_server_host_key(
            "127.0.0.1",
            2222,
            &HostKeyPolicy::PinnedSha256 { fingerprint: fp1 },
            &kh,
            &key2,
        )
        .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::RemoteConnectionFailed);
    }

    #[test]
    fn accept_newは初回登録し2回目以降の鍵変化をmitmとして拒否する() {
        let dir = tempfile::tempdir().unwrap();
        let kh = known_hosts_file_path(dir.path());
        let key1 = generate_ed25519_public_key();
        let key2 = generate_ed25519_public_key();

        // Strict は未登録を拒否
        let strict_err = verify_server_host_key(
            "example.internal",
            2200,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key1,
        )
        .unwrap_err();
        assert_eq!(strict_err.error_code(), ErrorCode::RemoteConnectionFailed);

        // AcceptNew で初回登録
        let fp1 = verify_server_host_key(
            "example.internal",
            2200,
            &HostKeyPolicy::AcceptNew,
            &kh,
            &key1,
        )
        .unwrap();
        assert_eq!(fp1, public_key_sha256_fingerprint(&key1));

        // 登録後は Strict でも一致許可
        verify_server_host_key(
            "example.internal",
            2200,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key1,
        )
        .unwrap();

        // 別鍵提示時は AcceptNew でも即拒否
        let mitm_err = verify_server_host_key(
            "example.internal",
            2200,
            &HostKeyPolicy::AcceptNew,
            &kh,
            &key2,
        )
        .unwrap_err();
        assert_eq!(mitm_err.error_code(), ErrorCode::RemoteConnectionFailed);
    }

    #[test]
    fn 非標準ポートとコメント空行と複数ホスト行を正しく照合する() {
        let dir = tempfile::tempdir().unwrap();
        let kh = known_hosts_file_path(dir.path());
        let key1 = generate_ed25519_public_key();
        let key2 = generate_ed25519_public_key();
        let key3 = generate_ed25519_public_key();

        let content = format!(
            "# comment line\n\n   \nhost-a.internal,host-b.internal {}\n[custom.internal]:2222 {}\n",
            key1.to_openssh().unwrap().trim(),
            key2.to_openssh().unwrap().trim(),
        );
        fs::write(&kh, content).unwrap();

        // 複数ホスト行の双方で一致
        verify_server_host_key(
            "host-a.internal",
            22,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key1,
        )
        .unwrap();
        verify_server_host_key(
            "host-b.internal",
            22,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key1,
        )
        .unwrap();

        // 非標準ポート [host]:port が一致し、別ポートは未登録扱い
        verify_server_host_key(
            "custom.internal",
            2222,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key2,
        )
        .unwrap();
        let wrong_port = verify_server_host_key(
            "custom.internal",
            22,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key2,
        )
        .unwrap_err();
        assert_eq!(wrong_port.error_code(), ErrorCode::RemoteConnectionFailed);

        // 不一致鍵は拒否
        let mismatch = verify_server_host_key(
            "host-a.internal",
            22,
            &HostKeyPolicy::StrictKnownHosts,
            &kh,
            &key3,
        )
        .unwrap_err();
        assert_eq!(mismatch.error_code(), ErrorCode::RemoteConnectionFailed);
    }

    #[test]
    fn accept_newは空白改行制御文字を含む不正ホストを拒否する() {
        let dir = tempfile::tempdir().unwrap();
        let kh = known_hosts_file_path(dir.path());
        let key = generate_ed25519_public_key();

        for bad_host in [
            "",
            "host name",
            "host\ninjected",
            "host\r\nline",
            "host\0nul",
        ] {
            let err = verify_server_host_key(bad_host, 22, &HostKeyPolicy::AcceptNew, &kh, &key)
                .unwrap_err();
            assert_eq!(
                err.error_code(),
                ErrorCode::InvalidParams,
                "invalid host '{bad_host:?}' must be rejected"
            );
        }
    }

    #[test]
    fn 並行accept_newでもknown_hostsが破損せず全ホストが登録される() {
        let dir = tempfile::tempdir().unwrap();
        let kh = known_hosts_file_path(dir.path());
        let entries: Vec<(String, u16, PublicKey)> = (0..8u16)
            .map(|i| {
                (
                    format!("node-{i}.internal"),
                    2200 + i,
                    generate_ed25519_public_key(),
                )
            })
            .collect();

        let mut handles = Vec::new();
        for (host, port, key) in entries.clone() {
            let kh_path = kh.clone();
            handles.push(std::thread::spawn(move || {
                verify_server_host_key(&host, port, &HostKeyPolicy::AcceptNew, &kh_path, &key)
            }));
        }

        for h in handles {
            h.join()
                .expect("thread join")
                .expect("AcceptNew must succeed");
        }

        for (host, port, key) in &entries {
            verify_server_host_key(host, *port, &HostKeyPolicy::StrictKnownHosts, &kh, key)
                .expect("all concurrently added entries must be readable");
        }
    }
}

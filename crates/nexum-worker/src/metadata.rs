//! ワーカーメタデータ (`worker.init.json` / `worker.json` / `worker.token`) と
//! 定数時間 `HMAC-SHA256` 相互認証ヘルパー。

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use hmac::{Hmac, KeyInit, Mac};
use nexum_core::id::new_id;
use serde::{Serialize, de::DeserializeOwned};
use sha2::Sha256;

use crate::WorkerError;
use crate::protocol::{WorkerInitConfig, WorkerMetadata, WorkerTransport};

type HmacSha256 = Hmac<Sha256>;

/// ワーカー初期構成ファイル名。
pub const WORKER_INIT_FILE: &str = "worker.init.json";

/// ワーカー確定メタデータファイル名。
pub const WORKER_METADATA_FILE: &str = "worker.json";

/// 256-bit 認証トークンファイル名。
pub const WORKER_TOKEN_FILE: &str = "worker.token";

/// 256-bit（32 バイト = 64 hex 文字）のワーカー認証トークン。
///
/// `Debug` 出力では常に `[REDACTED]` にマスクし、ログ漏洩を防ぐ。
#[derive(Clone, PartialEq, Eq)]
pub struct WorkerToken(String);

impl WorkerToken {
    /// 256-bit OS CSPRNG (`getrandom`) から新しい認証トークンを生成する。
    pub fn generate() -> Result<Self, WorkerError> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw)
            .map_err(|err| WorkerError::Protocol(format!("OS CSPRNG unavailable: {err}")))?;
        Ok(Self(hex::encode(raw)))
    }

    /// 文字列から認証トークンを構築する（64 文字の hex を検証）。
    pub fn parse(raw: &str) -> Result<Self, WorkerError> {
        let trimmed = raw.trim();
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(WorkerError::AuthFailed(
                "worker token must be 64 hex characters (256-bit)".to_owned(),
            ));
        }
        Ok(Self(trimmed.to_ascii_lowercase()))
    }

    /// 内部の hex トークン文字列を参照する（HMAC 鍵計算の最小境界のみで使用）。
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for WorkerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WorkerToken([REDACTED])")
    }
}

/// 256-bit CSPRNG による 64 文字 hex ノンスを生成する。
pub fn generate_nonce_hex() -> Result<String, WorkerError> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw)
        .map_err(|err| WorkerError::Protocol(format!("OS CSPRNG unavailable: {err}")))?;
    Ok(hex::encode(raw))
}

/// クライアント → サーバー認証証明 (`client_proof`) を計算する。
///
/// ドメイン分離プレフィックス `"c2s:"` を付与し、
/// `HMAC-SHA256(token, "c2s:" || worker_id || ":" || server_nonce || ":" || client_nonce)` を返す。
pub fn compute_client_proof(
    token: &WorkerToken,
    worker_id: &str,
    server_nonce: &str,
    client_nonce: &str,
) -> String {
    let mut mac = HmacSha256::new_from_slice(token.expose_secret().as_bytes())
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(b"c2s:");
    mac.update(worker_id.as_bytes());
    mac.update(b":");
    mac.update(server_nonce.as_bytes());
    mac.update(b":");
    mac.update(client_nonce.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// クライアント → サーバー認証証明 (`client_proof`) を定数時間で検証する。
pub fn verify_client_proof(
    token: &WorkerToken,
    worker_id: &str,
    server_nonce: &str,
    client_nonce: &str,
    proof_hex: &str,
) -> Result<(), WorkerError> {
    let proof_bytes = hex::decode(proof_hex.trim())
        .map_err(|_| WorkerError::AuthFailed("malformed client_proof hex".to_owned()))?;
    let mut mac = HmacSha256::new_from_slice(token.expose_secret().as_bytes())
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(b"c2s:");
    mac.update(worker_id.as_bytes());
    mac.update(b":");
    mac.update(server_nonce.as_bytes());
    mac.update(b":");
    mac.update(client_nonce.as_bytes());
    mac.verify_slice(&proof_bytes)
        .map_err(|_| WorkerError::AuthFailed("client HMAC verification failed".to_owned()))
}

/// サーバー → クライアント認証証明 (`server_proof`) を計算する。
///
/// ドメイン分離プレフィックス `"s2c:"` を付与し、
/// `HMAC-SHA256(token, "s2c:" || worker_id || ":" || client_nonce || ":" || server_nonce)` を返す。
pub fn compute_server_proof(
    token: &WorkerToken,
    worker_id: &str,
    client_nonce: &str,
    server_nonce: &str,
) -> String {
    let mut mac = HmacSha256::new_from_slice(token.expose_secret().as_bytes())
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(b"s2c:");
    mac.update(worker_id.as_bytes());
    mac.update(b":");
    mac.update(client_nonce.as_bytes());
    mac.update(b":");
    mac.update(server_nonce.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// サーバー → クライアント認証証明 (`server_proof`) を定数時間で検証する。
pub fn verify_server_proof(
    token: &WorkerToken,
    worker_id: &str,
    client_nonce: &str,
    server_nonce: &str,
    proof_hex: &str,
) -> Result<(), WorkerError> {
    let proof_bytes = hex::decode(proof_hex.trim())
        .map_err(|_| WorkerError::AuthFailed("malformed server_proof hex".to_owned()))?;
    let mut mac = HmacSha256::new_from_slice(token.expose_secret().as_bytes())
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(b"s2c:");
    mac.update(worker_id.as_bytes());
    mac.update(b":");
    mac.update(client_nonce.as_bytes());
    mac.update(b":");
    mac.update(server_nonce.as_bytes());
    mac.verify_slice(&proof_bytes)
        .map_err(|_| WorkerError::AuthFailed("server HMAC verification failed".to_owned()))
}

/// `<data_dir>/workers` ルートディレクトリを返す。
pub fn workers_root_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("workers")
}

/// ワーカーディレクトリを安全に作成する（Unix は `0o700`）。
pub fn ensure_private_dir(dir: &Path) -> Result<(), WorkerError> {
    fs::create_dir_all(dir)?;
    set_dir_owner_only(dir)?;
    Ok(())
}

/// `<worker_dir>/worker.token` をアトミック書込する（Unix `0o600`）。
pub fn write_worker_token(worker_dir: &Path, token: &WorkerToken) -> Result<PathBuf, WorkerError> {
    ensure_private_dir(worker_dir)?;
    let path = worker_dir.join(WORKER_TOKEN_FILE);
    atomic_write_private_bytes(&path, token.expose_secret().as_bytes())?;
    Ok(path)
}

/// `<worker_dir>/worker.token` を読み込む。
pub fn read_worker_token(worker_dir: &Path) -> Result<WorkerToken, WorkerError> {
    let path = worker_dir.join(WORKER_TOKEN_FILE);
    let raw = fs::read_to_string(&path)?;
    WorkerToken::parse(&raw)
}

/// `<worker_dir>/worker.init.json` をアトミック書込する。
pub fn write_worker_init(
    worker_dir: &Path,
    init: &WorkerInitConfig,
) -> Result<PathBuf, WorkerError> {
    ensure_private_dir(worker_dir)?;
    let path = worker_dir.join(WORKER_INIT_FILE);
    atomic_write_json(&path, init)?;
    Ok(path)
}

/// `<worker_dir>/worker.init.json` を読み込む。
pub fn read_worker_init(worker_dir: &Path) -> Result<WorkerInitConfig, WorkerError> {
    let path = worker_dir.join(WORKER_INIT_FILE);
    read_json_file(&path)
}

/// `<worker_dir>/worker.json` をアトミック書込する。
pub fn write_worker_metadata(
    worker_dir: &Path,
    meta: &WorkerMetadata,
) -> Result<PathBuf, WorkerError> {
    ensure_private_dir(worker_dir)?;
    let path = worker_dir.join(WORKER_METADATA_FILE);
    atomic_write_json(&path, meta)?;
    Ok(path)
}

/// `<worker_dir>/worker.json` を読み込む。
pub fn read_worker_metadata(worker_dir: &Path) -> Result<WorkerMetadata, WorkerError> {
    let path = worker_dir.join(WORKER_METADATA_FILE);
    read_json_file(&path)
}

/// 同一ディレクトリ内の一時ファイル経由で JSON をアトミック書込する（Unix `0o600`）。
pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), WorkerError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| WorkerError::Protocol(format!("JSON serialize failed: {err}")))?;
    atomic_write_private_bytes(path, &bytes)
}

/// JSON ファイルを読み込んでデシリアライズする。
pub fn read_json_file<T: DeserializeOwned>(path: &Path) -> Result<T, WorkerError> {
    let raw = fs::read_to_string(path)?;
    serde_json::from_str(&raw).map_err(|err| {
        WorkerError::Protocol(format!("JSON parse failed for {}: {err}", path.display()))
    })
}

/// 同一ディレクトリ内の一時ファイルへ書き込み `sync_all` 後に `rename` で置換する（Unix `0o600`）。
pub fn atomic_write_private_bytes(path: &Path, bytes: &[u8]) -> Result<(), WorkerError> {
    let parent = path.parent().ok_or_else(|| {
        WorkerError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path has no parent directory",
        ))
    })?;
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("worker");
    let tmp_name = format!(".{file_name}.tmp.{}.{}", std::process::id(), new_id("t"));
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> Result<(), WorkerError> {
        let mut file = create_private_file(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// `<data_dir>/workers/*` 走査で見つかったワーカーディレクトリの状態。
#[derive(Debug, Clone)]
pub struct DiscoveredWorkerDir {
    pub worker_dir: PathBuf,
    pub metadata: Option<WorkerMetadata>,
}

/// `<data_dir>/workers/*` を走査してワーカーディレクトリ一覧を返す。
pub fn scan_worker_dirs(data_dir: &Path) -> Result<Vec<DiscoveredWorkerDir>, WorkerError> {
    let root = workers_root_dir(data_dir);
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut discovered = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let metadata = read_worker_metadata(&path).ok();
        discovered.push(DiscoveredWorkerDir {
            worker_dir: path,
            metadata,
        });
    }
    Ok(discovered)
}

/// ワーカーディレクトリと付随する退避 Unix ソケットを安全に削除する（ベストエフォート）。
pub fn remove_worker_dir_safely(worker_dir: &Path) {
    if let Ok(meta) = read_worker_metadata(worker_dir)
        && let WorkerTransport::UnixSocket { socket_path } = meta.transport
        && socket_path.exists()
    {
        let _ = fs::remove_file(&socket_path);
    }
    if worker_dir.exists() {
        let _ = fs::remove_dir_all(worker_dir);
    }
}

/// `<data_dir>/workers/*` から死骸または破損したワーカーディレクトリを安全に掃除する。
///
/// 削除した件数を返す。
pub fn cleanup_stale_worker_dirs(data_dir: &Path) -> Result<usize, WorkerError> {
    let mut removed = 0usize;
    for entry in scan_worker_dirs(data_dir)? {
        let is_alive = entry
            .metadata
            .as_ref()
            .is_some_and(|meta| is_pid_alive(meta.pid));
        if !is_alive {
            remove_worker_dir_safely(&entry.worker_dir);
            removed += 1;
        }
    }
    Ok(removed)
}

/// 指定 PID のプロセスが生存しているかを `unsafe` なしで判定する。
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }

    #[cfg(target_os = "linux")]
    {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        if !proc_dir.exists() {
            return false;
        }
        // ゾンビプロセス ('Z') は死骸として扱う。
        if let Ok(stat) = fs::read_to_string(proc_dir.join("stat"))
            && let Some((_, rest)) = stat.rsplit_once(')')
            && rest.trim_start().starts_with('Z')
        {
            return false;
        }
        true
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::process::{Command, Stdio};
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let filter = format!("PID eq {pid}");
        let Ok(output) = Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let needle = format!(",\"{pid}\",");
        stdout.contains(&needle)
    }
}

fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }

    #[cfg(not(unix))]
    {
        OpenOptions::new().write(true).create_new(true).open(path)
    }
}

fn set_dir_owner_only(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
    }

    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if dst.exists() {
            let _ = fs::remove_file(dst);
        }
    }
    fs::rename(src, dst)
}

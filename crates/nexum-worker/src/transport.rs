//! OS 別ローカル IPC トランスポート（Unix UDS / Windows Loopback TCP）、
//! ワイヤフレーミング、および定数時間 `HMAC-SHA256` 相互認証ハンドシェイク。

use std::collections::BTreeSet;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

use crate::WorkerError;
use crate::metadata::{
    WorkerToken, compute_client_proof, compute_server_proof, generate_nonce_hex,
    verify_client_proof, verify_server_proof,
};
use crate::protocol::{
    FrameCodec, MAX_FRAME_LEN, ProtocolHandshakeAuth, ProtocolHandshakeChallenge,
    ProtocolHandshakeWelcome, WORKER_MIN_COMPATIBLE_VERSION, WORKER_PROTOCOL_VERSION,
    WorkerTransport,
};

/// 相互認証ハンドシェイクの制限時間（2,000 ms）。
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Unix Domain Socket の安全なパス長上限（`SUN_LEN` 超過防止の 96 バイト基準）。
#[cfg(unix)]
const UNIX_SOCKET_MAX_SAFE_LEN: usize = 96;

/// 生 IPC フレーム。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcFrame {
    pub codec: FrameCodec,
    pub payload: Vec<u8>,
}

/// OS 別 IPC リスナー抽象。
pub enum IpcListener {
    #[cfg(unix)]
    Unix {
        listener: UnixListener,
        socket_path: PathBuf,
    },
    Tcp {
        listener: TcpListener,
        addr: String,
    },
}

impl IpcListener {
    /// OS 既定トランスポート（Unix: UDS、Windows: Loopback TCP `127.0.0.1:0`）でバインドする。
    pub async fn bind_default(worker_dir: &Path, worker_id: &str) -> Result<Self, WorkerError> {
        #[cfg(unix)]
        {
            Self::bind_unix(worker_dir, worker_id)
        }

        #[cfg(not(unix))]
        {
            let _ = (worker_dir, worker_id);
            Self::bind_loopback_tcp().await
        }
    }

    /// Loopback TCP (`127.0.0.1:0`) にバインドする。
    pub async fn bind_loopback_tcp() -> Result<Self, WorkerError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?.to_string();
        Ok(Self::Tcp { listener, addr })
    }

    /// Unix Domain Socket にバインドする（`SUN_LEN` 超過時は短パスへ安全退避）。
    #[cfg(unix)]
    pub fn bind_unix(worker_dir: &Path, worker_id: &str) -> Result<Self, WorkerError> {
        use std::os::unix::fs::PermissionsExt;

        let socket_path = resolve_unix_socket_path(worker_dir, worker_id)?;
        if socket_path.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self::Unix {
            listener,
            socket_path,
        })
    }

    /// `worker.json` へ記録するトランスポート記述子を返す。
    pub fn transport(&self) -> WorkerTransport {
        match self {
            #[cfg(unix)]
            Self::Unix { socket_path, .. } => WorkerTransport::UnixSocket {
                socket_path: socket_path.clone(),
            },
            Self::Tcp { addr, .. } => WorkerTransport::TcpLoopback { addr: addr.clone() },
        }
    }

    /// 新規接続を 1 件受理する。
    pub async fn accept(&self) -> Result<IpcStream, WorkerError> {
        match self {
            #[cfg(unix)]
            Self::Unix { listener, .. } => {
                let (stream, _) = listener.accept().await?;
                Ok(IpcStream::Unix(stream))
            }
            Self::Tcp { listener, .. } => {
                let (stream, _) = listener.accept().await?;
                let _ = stream.set_nodelay(true);
                Ok(IpcStream::Tcp(stream))
            }
        }
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Self::Unix { socket_path, .. } = self
            && socket_path.symlink_metadata().is_ok()
        {
            let _ = std::fs::remove_file(socket_path);
        }
    }
}

/// OS 別 IPC ストリーム抽象。
pub enum IpcStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl IpcStream {
    /// `WorkerTransport` 記述子に従ってワーカーへ接続する。
    pub async fn connect(transport: &WorkerTransport) -> Result<Self, WorkerError> {
        match transport {
            #[cfg(unix)]
            WorkerTransport::UnixSocket { socket_path } => {
                let stream = UnixStream::connect(socket_path).await?;
                Ok(Self::Unix(stream))
            }
            #[cfg(not(unix))]
            WorkerTransport::UnixSocket { .. } => Err(WorkerError::Protocol(
                "unix_socket transport is not supported on this platform".to_owned(),
            )),
            WorkerTransport::TcpLoopback { addr } => {
                let stream = TcpStream::connect(addr).await?;
                let _ = stream.set_nodelay(true);
                Ok(Self::Tcp(stream))
            }
        }
    }

    /// 読み取り側と書き込み側へ分割する。
    pub fn into_split(self) -> (IpcReadHalf, IpcWriteHalf) {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => {
                let (r, w) = stream.into_split();
                (IpcReadHalf::Unix(r), IpcWriteHalf::Unix(w))
            }
            Self::Tcp(stream) => {
                let (r, w) = stream.into_split();
                (IpcReadHalf::Tcp(r), IpcWriteHalf::Tcp(w))
            }
        }
    }

    /// 1 フレーム読み取る。EOF 時は `Ok(None)` を返す。
    pub async fn read_frame(&mut self) -> Result<Option<IpcFrame>, WorkerError> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => read_frame_from(stream).await,
            Self::Tcp(stream) => read_frame_from(stream).await,
        }
    }

    /// 1 フレーム書き込む。
    pub async fn write_frame(
        &mut self,
        codec: FrameCodec,
        payload: &[u8],
    ) -> Result<(), WorkerError> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => write_frame_to(stream, codec, payload).await,
            Self::Tcp(stream) => write_frame_to(stream, codec, payload).await,
        }
    }

    /// `JsonControl` フレームとして値を送信する。
    pub async fn write_json<T: Serialize>(&mut self, value: &T) -> Result<(), WorkerError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|err| WorkerError::Protocol(format!("JSON encode failed: {err}")))?;
        self.write_frame(FrameCodec::JsonControl, &bytes).await
    }

    /// `JsonControl` フレームを受信してデシリアライズする。
    pub async fn read_json<T: DeserializeOwned>(&mut self) -> Result<T, WorkerError> {
        let Some(frame) = self.read_frame().await? else {
            return Err(WorkerError::Protocol(
                "unexpected EOF while reading JSON frame".to_owned(),
            ));
        };
        if frame.codec != FrameCodec::JsonControl {
            return Err(WorkerError::Protocol(format!(
                "expected JsonControl frame, got {:?}",
                frame.codec
            )));
        }
        serde_json::from_slice(&frame.payload)
            .map_err(|err| WorkerError::Protocol(format!("JSON decode failed: {err}")))
    }
}

/// 分割後の読み取り半側。
pub enum IpcReadHalf {
    #[cfg(unix)]
    Unix(tokio::net::unix::OwnedReadHalf),
    Tcp(tokio::net::tcp::OwnedReadHalf),
}

impl IpcReadHalf {
    /// 1 フレーム読み取る。正常な EOF 時は `Ok(None)` を返す。
    pub async fn read_frame(&mut self) -> Result<Option<IpcFrame>, WorkerError> {
        match self {
            #[cfg(unix)]
            Self::Unix(r) => read_frame_from(r).await,
            Self::Tcp(r) => read_frame_from(r).await,
        }
    }
}

/// 分割後の書き込み半側。
pub enum IpcWriteHalf {
    #[cfg(unix)]
    Unix(tokio::net::unix::OwnedWriteHalf),
    Tcp(tokio::net::tcp::OwnedWriteHalf),
}

impl IpcWriteHalf {
    /// 1 フレーム書き込む。
    pub async fn write_frame(
        &mut self,
        codec: FrameCodec,
        payload: &[u8],
    ) -> Result<(), WorkerError> {
        match self {
            #[cfg(unix)]
            Self::Unix(w) => write_frame_to(w, codec, payload).await,
            Self::Tcp(w) => write_frame_to(w, codec, payload).await,
        }
    }

    /// `JsonControl` フレームとして値を送信する。
    pub async fn write_json<T: Serialize>(&mut self, value: &T) -> Result<(), WorkerError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|err| WorkerError::Protocol(format!("JSON encode failed: {err}")))?;
        self.write_frame(FrameCodec::JsonControl, &bytes).await
    }
}

async fn read_frame_from<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<IpcFrame>, WorkerError> {
    let mut header = [0u8; 5];
    let mut read_so_far = 0usize;
    while read_so_far < header.len() {
        let n = reader.read(&mut header[read_so_far..]).await?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None);
            }
            return Err(WorkerError::Protocol(
                "truncated IPC frame header before EOF".to_owned(),
            ));
        }
        read_so_far += n;
    }

    let frame_len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if frame_len > MAX_FRAME_LEN {
        return Err(WorkerError::Protocol(format!(
            "IPC frame length {frame_len} exceeds MAX_FRAME_LEN ({MAX_FRAME_LEN})"
        )));
    }

    let Some(codec) = FrameCodec::from_byte(header[4]) else {
        return Err(WorkerError::Protocol(format!(
            "unknown IPC frame codec tag: 0x{:02x}",
            header[4]
        )));
    };

    let mut payload = vec![0u8; frame_len];
    if frame_len > 0 {
        reader.read_exact(&mut payload).await?;
    }

    Ok(Some(IpcFrame { codec, payload }))
}

async fn write_frame_to<W: AsyncWrite + Unpin>(
    writer: &mut W,
    codec: FrameCodec,
    payload: &[u8],
) -> Result<(), WorkerError> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(WorkerError::Protocol(format!(
            "outgoing IPC frame length {} exceeds MAX_FRAME_LEN ({MAX_FRAME_LEN})",
            payload.len()
        )));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| WorkerError::Protocol("frame length overflow".to_owned()))?;
    let mut header = [0u8; 5];
    header[..4].copy_from_slice(&len_u32.to_be_bytes());
    header[4] = codec.as_byte();

    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// `BinaryPtyChunk` ペイロード（`[pty_seq: u64 BE][raw bytes]`）をエンコードする。
pub fn encode_pty_chunk(pty_seq: u64, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + data.len());
    buf.extend_from_slice(&pty_seq.to_be_bytes());
    buf.extend_from_slice(data);
    buf
}

/// `BinaryPtyChunk` ペイロードを `(pty_seq, raw_bytes)` へデコードする。
pub fn decode_pty_chunk(payload: &[u8]) -> Result<(u64, &[u8]), WorkerError> {
    if payload.len() < 8 {
        return Err(WorkerError::Protocol(
            "BinaryPtyChunk payload shorter than 8-byte pty_seq header".to_owned(),
        ));
    }
    let mut seq_bytes = [0u8; 8];
    seq_bytes.copy_from_slice(&payload[..8]);
    let pty_seq = u64::from_be_bytes(seq_bytes);
    Ok((pty_seq, &payload[8..]))
}

/// プロトコルバージョン互換性を交渉し、選択された共通バージョンを返す。
pub fn negotiate_protocol_version(
    daemon_version: u32,
    daemon_min_compatible: u32,
    worker_version: u32,
    worker_min_compatible: u32,
) -> Result<u32, WorkerError> {
    let selected = daemon_version.min(worker_version);
    let min_required = daemon_min_compatible.max(worker_min_compatible);
    if selected < min_required || selected == 0 {
        return Err(WorkerError::Protocol(format!(
            "incompatible worker protocol version: daemon=({daemon_version}, min {daemon_min_compatible}), worker=({worker_version}, min {worker_min_compatible})"
        )));
    }
    Ok(selected)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct HandshakeErrorFrame {
    handshake_error: bool,
    error_code: String,
    message: String,
}

impl Default for HandshakeErrorFrame {
    fn default() -> Self {
        Self {
            handshake_error: true,
            error_code: String::new(),
            message: String::new(),
        }
    }
}

/// サーバー側ハンドシェイク完了情報。
#[derive(Debug, Clone)]
pub struct ServerHandshakeOutcome {
    pub selected_version: u32,
    pub last_acked_worker_seq: u64,
}

/// クライアント側ハンドシェイク完了情報。
#[derive(Debug, Clone)]
pub struct ClientHandshakeOutcome {
    pub selected_version: u32,
    pub worker_id: String,
    pub worker_pid: u32,
    pub capabilities: BTreeSet<String>,
    pub welcome: ProtocolHandshakeWelcome,
}

/// ワーカー（サーバー）側の相互認証 & バージョン交渉ハンドシェイクを実行する。
pub async fn perform_server_handshake<F>(
    stream: &mut IpcStream,
    token: &WorkerToken,
    worker_id: &str,
    pid: u32,
    capabilities: BTreeSet<String>,
    build_welcome: F,
) -> Result<ServerHandshakeOutcome, WorkerError>
where
    F: FnOnce(u32, u64) -> (Option<serde_json::Value>, u64, u64),
{
    perform_server_handshake_with_versions(
        stream,
        token,
        worker_id,
        pid,
        WORKER_PROTOCOL_VERSION,
        WORKER_MIN_COMPATIBLE_VERSION,
        capabilities,
        build_welcome,
    )
    .await
}

/// バージョン指定可能なサーバー側ハンドシェイク（互換性テスト向け）。
#[allow(clippy::too_many_arguments)]
pub async fn perform_server_handshake_with_versions<F>(
    stream: &mut IpcStream,
    token: &WorkerToken,
    worker_id: &str,
    pid: u32,
    protocol_version: u32,
    min_compatible_version: u32,
    capabilities: BTreeSet<String>,
    build_welcome: F,
) -> Result<ServerHandshakeOutcome, WorkerError>
where
    F: FnOnce(u32, u64) -> (Option<serde_json::Value>, u64, u64),
{
    let fut = async {
        let server_nonce = generate_nonce_hex()?;
        let challenge = ProtocolHandshakeChallenge {
            protocol_version,
            min_compatible_version,
            worker_id: worker_id.to_owned(),
            pid,
            server_nonce: server_nonce.clone(),
            capabilities,
        };
        stream.write_json(&challenge).await?;

        let auth: ProtocolHandshakeAuth = stream.read_json().await?;

        if auth.selected_version < min_compatible_version
            || auth.selected_version > protocol_version
            || auth.selected_version == 0
        {
            let _ = stream
                .write_json(&HandshakeErrorFrame {
                    handshake_error: true,
                    error_code: "incompatible_version".to_owned(),
                    message: format!(
                        "selected_version {} is outside worker supported range [{}..={}]",
                        auth.selected_version, min_compatible_version, protocol_version
                    ),
                })
                .await;
            return Err(WorkerError::Protocol(format!(
                "client selected unsupported protocol version: {}",
                auth.selected_version
            )));
        }

        if auth.client_nonce.is_empty() {
            let _ = stream
                .write_json(&HandshakeErrorFrame {
                    handshake_error: true,
                    error_code: "auth_failed".to_owned(),
                    message: "client_nonce must not be empty".to_owned(),
                })
                .await;
            return Err(WorkerError::AuthFailed(
                "client_nonce must not be empty".to_owned(),
            ));
        }

        if let Err(err) = verify_client_proof(
            token,
            worker_id,
            &server_nonce,
            &auth.client_nonce,
            &auth.client_proof,
        ) {
            let _ = stream
                .write_json(&HandshakeErrorFrame {
                    handshake_error: true,
                    error_code: "auth_failed".to_owned(),
                    message: "client authentication failed".to_owned(),
                })
                .await;
            return Err(err);
        }

        let server_proof =
            compute_server_proof(token, worker_id, &auth.client_nonce, &server_nonce);
        let (owner_snapshot, latest_worker_seq, replay_from_seq) =
            build_welcome(auth.selected_version, auth.last_acked_worker_seq);

        let welcome = ProtocolHandshakeWelcome {
            selected_version: auth.selected_version,
            server_proof,
            owner_snapshot,
            latest_worker_seq,
            replay_from_seq,
        };
        stream.write_json(&welcome).await?;

        Ok(ServerHandshakeOutcome {
            selected_version: auth.selected_version,
            last_acked_worker_seq: auth.last_acked_worker_seq,
        })
    };

    timeout(HANDSHAKE_TIMEOUT, fut)
        .await
        .map_err(|_| WorkerError::AuthFailed("worker handshake timed out".to_owned()))?
}

/// デーモン（クライアント）側の相互認証 & バージョン交渉ハンドシェイクを実行する。
pub async fn perform_client_handshake(
    stream: &mut IpcStream,
    token: &WorkerToken,
    expected_worker_id: &str,
    last_acked_worker_seq: u64,
) -> Result<ClientHandshakeOutcome, WorkerError> {
    perform_client_handshake_with_versions(
        stream,
        token,
        expected_worker_id,
        last_acked_worker_seq,
        WORKER_PROTOCOL_VERSION,
        WORKER_MIN_COMPATIBLE_VERSION,
    )
    .await
}

/// バージョン指定可能なクライアント側ハンドシェイク（互換性テスト向け）。
pub async fn perform_client_handshake_with_versions(
    stream: &mut IpcStream,
    token: &WorkerToken,
    expected_worker_id: &str,
    last_acked_worker_seq: u64,
    daemon_protocol_version: u32,
    daemon_min_compatible: u32,
) -> Result<ClientHandshakeOutcome, WorkerError> {
    let fut = async {
        let challenge: ProtocolHandshakeChallenge = stream.read_json().await?;
        if challenge.worker_id != expected_worker_id {
            return Err(WorkerError::AuthFailed(format!(
                "worker_id mismatch during handshake: expected '{expected_worker_id}', got '{}'",
                challenge.worker_id
            )));
        }
        if challenge.server_nonce.is_empty() {
            return Err(WorkerError::AuthFailed(
                "server_nonce must not be empty".to_owned(),
            ));
        }

        let selected_version = negotiate_protocol_version(
            daemon_protocol_version,
            daemon_min_compatible,
            challenge.protocol_version,
            challenge.min_compatible_version,
        )?;

        let client_nonce = generate_nonce_hex()?;
        if client_nonce.is_empty() {
            return Err(WorkerError::AuthFailed(
                "generated client_nonce must not be empty".to_owned(),
            ));
        }
        let client_proof = compute_client_proof(
            token,
            expected_worker_id,
            &challenge.server_nonce,
            &client_nonce,
        );

        let auth = ProtocolHandshakeAuth {
            protocol_version: daemon_protocol_version,
            selected_version,
            client_nonce: client_nonce.clone(),
            client_proof,
            last_acked_worker_seq,
        };
        stream.write_json(&auth).await?;

        let raw_response: serde_json::Value = stream.read_json().await?;
        if raw_response
            .get("handshake_error")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            let err_frame: HandshakeErrorFrame =
                serde_json::from_value(raw_response).unwrap_or_default();
            if err_frame.error_code == "auth_failed" {
                return Err(WorkerError::AuthFailed(err_frame.message));
            }
            return Err(WorkerError::Protocol(format!(
                "{}: {}",
                err_frame.error_code, err_frame.message
            )));
        }

        let welcome: ProtocolHandshakeWelcome = serde_json::from_value(raw_response)
            .map_err(|err| WorkerError::Protocol(format!("invalid ServerWelcome: {err}")))?;

        if welcome.selected_version != selected_version {
            return Err(WorkerError::Protocol(format!(
                "selected_version mismatch in ServerWelcome: expected {selected_version}, got {}",
                welcome.selected_version
            )));
        }

        verify_server_proof(
            token,
            expected_worker_id,
            &client_nonce,
            &challenge.server_nonce,
            &welcome.server_proof,
        )?;

        Ok(ClientHandshakeOutcome {
            selected_version: welcome.selected_version,
            worker_id: challenge.worker_id,
            worker_pid: challenge.pid,
            capabilities: challenge.capabilities,
            welcome,
        })
    };

    timeout(HANDSHAKE_TIMEOUT, fut)
        .await
        .map_err(|_| WorkerError::AuthFailed("daemon handshake timed out".to_owned()))?
}

#[cfg(unix)]
fn ensure_safe_short_socket_dir(short_dir: &Path, worker_dir: &Path) -> Result<(), WorkerError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    match std::fs::symlink_metadata(short_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(WorkerError::Protocol(format!(
                    "refusing to use non-directory or symlink short socket dir: {}",
                    short_dir.display()
                )));
            }
            // 所有者検証: 親ディレクトリが現在の実効ユーザーと一致しない場合は拒否する。
            let worker_dir_uid = std::fs::metadata(worker_dir)?.uid();
            if meta.uid() != worker_dir_uid {
                return Err(WorkerError::Protocol(format!(
                    "short socket dir owner mismatch: {}",
                    short_dir.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(short_dir)?;
        }
        Err(err) => return Err(err.into()),
    }
    std::fs::set_permissions(short_dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(unix)]
fn resolve_unix_socket_path(worker_dir: &Path, worker_id: &str) -> Result<PathBuf, WorkerError> {
    use nexum_core::brand::BrandConfig;
    use sha2::{Digest, Sha256};

    let primary = worker_dir.join("ipc.sock");
    if primary.as_os_str().len() <= UNIX_SOCKET_MAX_SAFE_LEN {
        return Ok(primary);
    }

    let mut short_name = worker_id.to_owned();
    if short_name.len() > 24 {
        let mut hasher = Sha256::new();
        hasher.update(worker_id.as_bytes());
        short_name = format!("w_{}", &hex::encode(hasher.finalize())[..16]);
    }
    let file_name = format!("{short_name}.sock");

    let mut dir_hasher = Sha256::new();
    dir_hasher.update(worker_dir.to_string_lossy().as_bytes());
    let hash8 = hex::encode(dir_hasher.finalize())[..8].to_owned();

    let brand = BrandConfig::load();
    let candidate_dir =
        if let Some(xdg_runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg_runtime).join(format!("{}-w", brand.data_dir_name))
        } else {
            std::env::temp_dir().join(format!("{}-w-{hash8}", brand.data_dir_name))
        };

    let mut chosen_dir = candidate_dir;
    if chosen_dir.join(&file_name).as_os_str().len() > UNIX_SOCKET_MAX_SAFE_LEN {
        chosen_dir = PathBuf::from("/tmp").join(format!("{}-w-{hash8}", brand.data_dir_name));
    }
    if chosen_dir.join(&file_name).as_os_str().len() > UNIX_SOCKET_MAX_SAFE_LEN {
        chosen_dir = PathBuf::from("/tmp").join(format!("nx-{hash8}"));
    }

    ensure_safe_short_socket_dir(&chosen_dir, worker_dir)?;
    Ok(chosen_dir.join(file_name))
}

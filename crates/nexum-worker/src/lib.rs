#![forbid(unsafe_code)]
//! Nexum デタッチワーカー基盤 (`crates/nexum-worker`)。
//!
//! シャドウランタイム複製・3OS デタッチ起動・HMAC-SHA256 相互認証 IPC・
//! `worker_seq` 無欠損リングバッファ・Session / PTY ワーカーホストおよび
//! `nexumd` 側クライアント (`WorkerClient`) を提供する。

pub mod client;
pub mod entry;
pub mod metadata;
pub mod protocol;
pub mod pty_host;
pub mod ring_buffer;
pub mod runtime_bin;
pub mod session_host;
pub mod spawner;
pub mod transport;

use std::path::PathBuf;

use thiserror::Error;

pub use client::{
    NoopCallbackHandler, StartPtyParams, StartSessionParams, WorkerAttachInfo,
    WorkerCallbackHandler, WorkerClient, WorkerClientEvent,
};
pub use entry::run_worker_process;
pub use metadata::{
    DiscoveredWorkerDir, WORKER_INIT_FILE, WORKER_METADATA_FILE, WORKER_TOKEN_FILE, WorkerToken,
    cleanup_stale_worker_dirs, compute_client_proof, compute_server_proof, generate_nonce_hex,
    is_pid_alive, read_worker_init, read_worker_metadata, read_worker_token,
    remove_worker_dir_safely, scan_worker_dirs, verify_client_proof, verify_server_proof,
    workers_root_dir, write_worker_init, write_worker_metadata, write_worker_token,
};
pub use protocol::{
    CommandResponse, FrameCodec, MAX_FRAME_LEN, ProtocolHandshakeAuth, ProtocolHandshakeChallenge,
    ProtocolHandshakeWelcome, PtyAttachSnapshot, RawControlFrame, RuntimeManifest, SecretSyncEntry,
    SessionAttachSnapshot, WORKER_METADATA_SCHEMA_VERSION, WORKER_MIN_COMPATIBLE_VERSION,
    WORKER_PROTOCOL_VERSION, WorkerCallbackRequest, WorkerCallbackResponse, WorkerCommand,
    WorkerInitConfig, WorkerKind, WorkerMetadata, WorkerOwner, WorkerSequencedEvent,
    WorkerSessionEvent, WorkerTransport,
};
pub use pty_host::{PtyHostConfig, pty_worker_capabilities, run_pty_host};
pub use ring_buffer::{MAX_UNACKED_BYTES, MAX_UNACKED_EVENTS, SequencedRingBuffer};
pub use runtime_bin::{
    DEFAULT_GC_MIN_AGE, RUNTIME_MANIFEST_FILE, RuntimeGcReport, ShadowRuntimeManager,
    StagedRuntimeBinary, compute_file_size_and_sha256,
};
pub use session_host::{
    DEFAULT_LINGERING_TTL, REATTACH_CALLBACK_WAIT_TIMEOUT, SessionHostConfig, run_session_host,
    session_worker_capabilities,
};
pub use spawner::{DetachedWorkerChild, install_worker_signal_guards, spawn_detached_worker};
pub use transport::{
    ClientHandshakeOutcome, HANDSHAKE_TIMEOUT, IpcFrame, IpcListener, IpcReadHalf, IpcStream,
    IpcWriteHalf, ServerHandshakeOutcome, decode_pty_chunk, encode_pty_chunk,
    negotiate_protocol_version, perform_client_handshake, perform_client_handshake_with_versions,
    perform_server_handshake, perform_server_handshake_with_versions,
};

/// デーモンにおけるセッション / PTY の実行モード。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WorkerMode {
    /// 従来のインプロセス実行（既存のライブラリ組込テストの既定値）。
    #[default]
    InProcess,
    /// シャドウランタイム経由のデタッチワーカー実行（`nexumd` 実バイナリ起動時の既定値）。
    Detached {
        /// シャドウコピー元の `nexumd` 実行ファイルパス。
        source_binary: PathBuf,
    },
}

/// `<daemon_bin> worker --worker-dir <path>` サブコマンドの引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCliArgs {
    pub worker_dir: PathBuf,
}

/// `nexum-worker` エラー型。
#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("invalid worker CLI arguments: {0}")]
    InvalidArgs(String),
    #[error("worker I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("worker protocol error: {0}")]
    Protocol(String),
    #[error("worker command failed ({code}): {message}")]
    CommandFailed { code: String, message: String },
    #[error("worker authentication failed: {0}")]
    AuthFailed(String),
    #[error("worker feature not yet implemented: {0}")]
    NotImplemented(String),
}

/// `<daemon_bin> worker` に渡された CLI 引数を検証・解析する。
///
/// セキュリティ方針により、`--worker-dir <path>` のみを受理し、秘密トークンや
/// API キー等を CLI 引数で受け取ることは一切許可しない。
pub fn parse_worker_cli_args(args: &[String]) -> Result<WorkerCliArgs, WorkerError> {
    let mut worker_dir: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--worker-dir" {
            if worker_dir.is_some() {
                return Err(WorkerError::InvalidArgs(
                    "--worker-dir must not be specified more than once".to_owned(),
                ));
            }
            let Some(value) = args.get(idx + 1) else {
                return Err(WorkerError::InvalidArgs(
                    "--worker-dir requires a directory path".to_owned(),
                ));
            };
            if value.trim().is_empty() {
                return Err(WorkerError::InvalidArgs(
                    "--worker-dir must not be empty".to_owned(),
                ));
            }
            worker_dir = Some(PathBuf::from(value));
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--worker-dir=") {
            if worker_dir.is_some() {
                return Err(WorkerError::InvalidArgs(
                    "--worker-dir must not be specified more than once".to_owned(),
                ));
            }
            if value.trim().is_empty() {
                return Err(WorkerError::InvalidArgs(
                    "--worker-dir must not be empty".to_owned(),
                ));
            }
            worker_dir = Some(PathBuf::from(value));
            idx += 1;
        } else {
            return Err(WorkerError::InvalidArgs(format!(
                "unsupported worker argument: {arg}"
            )));
        }
    }

    let worker_dir = worker_dir.ok_or_else(|| {
        WorkerError::InvalidArgs("missing required --worker-dir <path> argument".to_owned())
    })?;
    Ok(WorkerCliArgs { worker_dir })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_cli引数の正常解析と不正引数拒否が機能する() {
        let parsed = parse_worker_cli_args(&[
            "--worker-dir".to_owned(),
            "/tmp/nexum/workers/wrk_1".to_owned(),
        ])
        .expect("parse --worker-dir");
        assert_eq!(parsed.worker_dir, PathBuf::from("/tmp/nexum/workers/wrk_1"));

        let parsed_eq =
            parse_worker_cli_args(&["--worker-dir=/tmp/nexum/workers/wrk_2".to_owned()])
                .expect("parse --worker-dir=");
        assert_eq!(
            parsed_eq.worker_dir,
            PathBuf::from("/tmp/nexum/workers/wrk_2")
        );

        assert!(parse_worker_cli_args(&[]).is_err());
        assert!(parse_worker_cli_args(&["--worker-dir".to_owned()]).is_err());
        assert!(
            parse_worker_cli_args(&[
                "--worker-dir".to_owned(),
                "/tmp/w".to_owned(),
                "--token".to_owned(),
                "secret".to_owned(),
            ])
            .is_err()
        );
    }

    #[test]
    fn worker_dirの重複指定はinvalid_argsで拒否される() {
        let dup_separate = parse_worker_cli_args(&[
            "--worker-dir".to_owned(),
            "/tmp/nexum/workers/wrk_1".to_owned(),
            "--worker-dir".to_owned(),
            "/tmp/nexum/workers/wrk_2".to_owned(),
        ]);
        assert!(matches!(dup_separate, Err(WorkerError::InvalidArgs(_))));

        let dup_mixed = parse_worker_cli_args(&[
            "--worker-dir=/tmp/nexum/workers/wrk_1".to_owned(),
            "--worker-dir".to_owned(),
            "/tmp/nexum/workers/wrk_2".to_owned(),
        ]);
        assert!(matches!(dup_mixed, Err(WorkerError::InvalidArgs(_))));

        let dup_eq = parse_worker_cli_args(&[
            "--worker-dir=/tmp/nexum/workers/wrk_1".to_owned(),
            "--worker-dir=/tmp/nexum/workers/wrk_2".to_owned(),
        ]);
        assert!(matches!(dup_eq, Err(WorkerError::InvalidArgs(_))));
    }

    #[test]
    fn secret_sync_entryのdebug出力が秘密値をマスクする() {
        let entry = SecretSyncEntry {
            provider_id: "openai".to_owned(),
            secret_value: "sk-live-super-secret-canary".to_owned(),
        };
        let debug_text = format!("{entry:?}");
        assert!(debug_text.contains("openai"));
        assert!(debug_text.contains("[REDACTED]"));
        assert!(!debug_text.contains("sk-live-super-secret-canary"));
    }

    #[test]
    fn 未知フィールドを含む将来バージョンのプロトコルjsonを安全にデシリアライズできる() {
        let meta: WorkerMetadata = serde_json::from_str(
            r#"{
                "schema_version": 1,
                "worker_id": "wrk_1",
                "protocol_version": 2,
                "min_compatible_version": 1,
                "worker_semver": "1.3.0",
                "runtime_key": "1.3.0-abcdef012345",
                "runtime_binary_path": "/tmp/runtime/nexumd",
                "pid": 1234,
                "started_at_ms": 1765620000000,
                "owner": { "kind": "session", "id": "ses_1", "future_owner_flag": true },
                "transport": { "kind": "tcp_loopback", "addr": "127.0.0.1:45000" },
                "future_extra_field": "ignored"
            }"#,
        )
        .expect("forward-compatible WorkerMetadata");
        assert_eq!(meta.worker_id, "wrk_1");
        assert_eq!(meta.owner.kind, WorkerKind::Session);

        let challenge: ProtocolHandshakeChallenge = serde_json::from_str(
            r#"{
                "protocol_version": 2,
                "min_compatible_version": 1,
                "worker_id": "wrk_1",
                "pid": 1234,
                "server_nonce": "0011",
                "capabilities": ["session.v1", "future.v2"],
                "unknown_future_key": 42
            }"#,
        )
        .expect("forward-compatible ProtocolHandshakeChallenge");
        assert!(challenge.capabilities.contains("future.v2"));

        let frame: RawControlFrame = serde_json::from_str(
            r#"{
                "req_id": 7,
                "kind": "future_command",
                "payload": {"x": 1},
                "extra_meta": "ok"
            }"#,
        )
        .expect("forward-compatible RawControlFrame");
        assert_eq!(frame.req_id, Some(7));
        assert_eq!(frame.kind, "future_command");

        for codec in [
            FrameCodec::JsonControl,
            FrameCodec::BinaryPtyChunk,
            FrameCodec::BinaryPtyInput,
        ] {
            assert_eq!(FrameCodec::from_byte(codec.as_byte()), Some(codec));
        }
        assert_eq!(FrameCodec::from_byte(0xff), None);
    }
}

//! `nexum-worker` ローカル IPC プロトコル・メタデータ・互換型定義。
//!
//! 将来の `v1.2` ワーカー ⇄ `v1.3+` デーモン間の前方・後方互換を保証するため、
//! 全構造体に `#[serde(default)]` を付与し `#[serde(deny_unknown_fields)]` は禁止する。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use nexum_contracts::{
    AttentionDecision, DriverTurnInput, ExecutionTarget, NormalizedAgentEvent, PtyInfo,
    SessionCompactionRecord,
};
use nexum_drivers::DriverRuntimeOverride;
use nexum_harness::ports::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 現行ワーカー IPC プロトコルバージョン。
pub const WORKER_PROTOCOL_VERSION: u32 = 1;

/// 現行ワーカーが受理する最小互換プロトコルバージョン。
pub const WORKER_MIN_COMPATIBLE_VERSION: u32 = 1;

/// `worker.json` スキーマバージョン。
pub const WORKER_METADATA_SCHEMA_VERSION: u32 = 1;

/// 単一 IPC フレームの最大ペイロード長（16 MiB）。
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// ワイヤフレーミングの 1 バイト種別タグ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameCodec {
    /// UTF-8 JSON エンベロープ。
    JsonControl = 0x01,
    /// `[pty_seq: u64 BE (8B)] + [raw PTY bytes]`。
    BinaryPtyChunk = 0x02,
    /// `[raw stdin bytes]`。
    BinaryPtyInput = 0x03,
}

impl FrameCodec {
    /// バイト値から `FrameCodec` を復元する。
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::JsonControl),
            0x02 => Some(Self::BinaryPtyChunk),
            0x03 => Some(Self::BinaryPtyInput),
            _ => None,
        }
    }

    /// ワイヤ送出用バイト値を返す。
    pub fn as_byte(self) -> u8 {
        self as u8
    }
}

/// ワーカーの実行種別（1 セッションまたは 1 PTY ＝ 1 専用ワーカー）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    #[default]
    Session,
    Pty,
}

/// ワーカーが所有するエンティティ識別情報。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerOwner {
    pub kind: WorkerKind,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_id: Option<String>,
}

/// OS 別ローカル IPC トランスポート接続先。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerTransport {
    UnixSocket { socket_path: PathBuf },
    TcpLoopback { addr: String },
}

impl Default for WorkerTransport {
    fn default() -> Self {
        Self::TcpLoopback {
            addr: String::new(),
        }
    }
}

/// `<data_dir>/runtime/<semver>-<sha256_12>/runtime.json` のメタデータ。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeManifest {
    pub version: String,
    pub sha256: String,
    pub staged_at_ms: u64,
}

/// `<worker_dir>/worker.init.json`（スポーン直前に `nexumd` が書き出す初期構成）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerInitConfig {
    pub worker_id: String,
    pub owner: WorkerOwner,
    pub runtime_key: String,
    pub runtime_binary_path: PathBuf,
    pub daemon_version: String,
}

/// `<worker_dir>/worker.json`（リスナーバインド完了後にワーカーがアトミック書込するメタデータ）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerMetadata {
    pub schema_version: u32,
    pub worker_id: String,
    pub protocol_version: u32,
    pub min_compatible_version: u32,
    pub worker_semver: String,
    pub runtime_key: String,
    pub runtime_binary_path: PathBuf,
    pub pid: u32,
    pub started_at_ms: u64,
    pub owner: WorkerOwner,
    pub transport: WorkerTransport,
}

/// ハンドシェイク Step 1: ワーカー → デーモンのチャレンジフレーム。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolHandshakeChallenge {
    pub protocol_version: u32,
    pub min_compatible_version: u32,
    pub worker_id: String,
    pub pid: u32,
    pub server_nonce: String,
    pub capabilities: BTreeSet<String>,
}

/// ハンドシェイク Step 2: デーモン → ワーカーの相互認証応答フレーム。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolHandshakeAuth {
    pub protocol_version: u32,
    pub selected_version: u32,
    pub client_nonce: String,
    pub client_proof: String,
    pub last_acked_worker_seq: u64,
}

/// ハンドシェイク Step 3: ワーカー → デーモンの認証完了・スナップショット応答フレーム。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolHandshakeWelcome {
    pub selected_version: u32,
    pub server_proof: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_snapshot: Option<Value>,
    pub latest_worker_seq: u64,
    pub replay_from_seq: u64,
}

/// 未知コマンドにも安全に応答するための生 JSON 制御フレーム封筒。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawControlFrame {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
    pub kind: String,
    pub payload: Value,
}

/// 内蔵ハーネス向けのインメモリ API キー同期エントリ（`Debug` 出力は常にマスク）。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretSyncEntry {
    pub provider_id: String,
    pub secret_value: String,
}

impl fmt::Debug for SecretSyncEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretSyncEntry")
            .field("provider_id", &self.provider_id)
            .field("secret_value", &"[REDACTED]")
            .finish()
    }
}

/// Session ワーカー再アタッチ時の現在状態スナップショット。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionAttachSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_session_id: Option<String>,
    pub worker_pid: u32,
    pub tracked_pids: Vec<u32>,
    pub session_terminated: bool,
}

/// PTY ワーカー再アタッチ時の現在状態スナップショット。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PtyAttachSnapshot {
    pub info: PtyInfo,
    pub worker_pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_pid: Option<u32>,
    pub scrollback: Vec<u8>,
    pub latest_pty_seq: u64,
    pub exited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl Default for PtyAttachSnapshot {
    fn default() -> Self {
        Self {
            info: PtyInfo {
                pty_id: String::new(),
                workspace_id: String::new(),
                session_id: None,
                shell: String::new(),
                cwd: String::new(),
                cols: 80,
                rows: 24,
                alive: false,
                created_at_ms: 0,
            },
            worker_pid: 0,
            root_pid: None,
            scrollback: Vec::new(),
            latest_pty_seq: 0,
            exited: false,
            exit_code: None,
        }
    }
}

/// デーモン → ワーカーの制御コマンド。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum WorkerCommand {
    SyncSecrets {
        #[serde(default)]
        entries: Vec<SecretSyncEntry>,
    },
    StartSession {
        session_id: String,
        driver_id: String,
        target: ExecutionTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_external_id: Option<String>,
        #[serde(default)]
        fork_session: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_override: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness_role: Option<String>,
        #[serde(default)]
        provider_endpoint_overrides: BTreeMap<String, String>,
        #[serde(default)]
        disabled_providers: BTreeSet<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver_override: Option<DriverRuntimeOverride>,
        #[serde(default)]
        workspace_roots: BTreeMap<String, String>,
        #[serde(default)]
        builtin_mcp_tools: Vec<ToolDefinition>,
    },
    SendTurn {
        input: DriverTurnInput,
    },
    SteerTurn {
        input: DriverTurnInput,
    },
    CancelTurn,
    ResolveAttention {
        attention_id: String,
        decision: AttentionDecision,
    },
    ManualCompact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom_instructions: Option<String>,
    },
    SyncWorkspaceRoots {
        #[serde(default)]
        workspace_roots: BTreeMap<String, String>,
    },
    StartPty {
        pty_id: String,
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<String>,
        cwd: String,
        cols: u16,
        rows: u16,
    },
    ResizePty {
        cols: u16,
        rows: u16,
    },
    Ack {
        up_to_worker_seq: u64,
    },
    PrepareDetach,
    RetireIdle,
    Shutdown,
}

/// ワーカー → デーモンのコマンド実行応答。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

/// 単調増加 `worker_seq` 付きワーカーイベント封筒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerSequencedEvent {
    pub worker_seq: u64,
    pub created_at_ms: u64,
    pub event: WorkerSessionEvent,
}

impl Default for WorkerSequencedEvent {
    fn default() -> Self {
        Self {
            worker_seq: 0,
            created_at_ms: 0,
            event: WorkerSessionEvent::SessionTerminated {
                reason: String::new(),
            },
        }
    }
}

/// Session ワーカーが発行する網羅イベント型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerSessionEvent {
    /// 標準の正規化エージェントイベント。
    Normalized { event: NormalizedAgentEvent },
    /// 内蔵ハーネスのコンテキスト圧縮記録。
    CompactionRecorded { record: SessionCompactionRecord },
    /// ResourceMonitor 用の直下子プロセス PID リスト更新通知。
    TrackedPidsUpdated {
        #[serde(default)]
        pids: Vec<u32>,
    },
    /// ドライバーまたはワーカーの致命的終了通知。
    SessionTerminated {
        #[serde(default)]
        reason: String,
    },
}

/// ワーカー → デーモンの双方向コールバック要求（内蔵ハーネス連携用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "callback", rename_all = "snake_case")]
pub enum WorkerCallbackRequest {
    CallBuiltinMcp {
        callback_id: String,
        tool_name: String,
        #[serde(default)]
        arguments: Value,
    },
    SpawnSubagent {
        callback_id: String,
        #[serde(default)]
        params: Value,
    },
    ExecRemoteTarget {
        callback_id: String,
        #[serde(default)]
        params: Value,
    },
}

/// デーモン → ワーカーの双方向コールバック応答。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerCallbackResponse {
    pub callback_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

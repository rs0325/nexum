//! `v1.1` 共有契約: エージェント別リソースモニター & 管理下プロセス安全停止。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::SessionStatus;

/// リソースモニター関連の JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const SYSTEM_RESOURCES_SNAPSHOT: &str = "system.resources.snapshot";
    pub const SYSTEM_PROCESS_TERMINATE: &str = "system.process.terminate";
}

/// `system.resources.snapshot` RPC パラメータ型（省略または空オブジェクト `{}` で全ワークスペース対象）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemResourcesSnapshotParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
}

/// ホスト OS 全体のリソースサマリ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SystemResourceSummary {
    /// システム全体の平均 CPU 使用率（`0.0..=100.0`）。
    pub total_cpu_percent: f32,
    /// 論理 CPU コア数（1 以上）。
    pub logical_cpu_count: u32,
    /// 総物理メモリ（RAM）バイト数。
    #[ts(type = "number")]
    pub total_memory_bytes: u64,
    /// 使用中物理メモリ（RAM）バイト数。
    #[ts(type = "number")]
    pub used_memory_bytes: u64,
}

/// 常駐デーモン（`nexumd` 本体単一プロセス）のリソースサマリ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DaemonResourceSummary {
    pub pid: u32,
    pub daemon_name: String,
    /// システム全体比の CPU 使用率（`0.0..=100.0`）。
    pub cpu_percent: f32,
    /// 常駐セットサイズ（RSS）バイト数。
    #[ts(type = "number")]
    pub memory_bytes: u64,
    /// デーモン起動からの経過ミリ秒。
    #[ts(type = "number")]
    pub uptime_ms: u64,
}

/// 単一 OS プロセスのリソース・階層エントリ（コマンドラインは秘密マスク・長さ制限済み）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProcessResourceEntry {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ppid: Option<u32>,
    pub name: String,
    /// システム全体比に正規化された CPU 使用率（`0.0..=100.0`）。
    pub cpu_percent: f32,
    /// 常駐セットサイズ（RSS）バイト数。
    #[ts(type = "number")]
    pub memory_bytes: u64,
    /// プロセス稼働秒数。
    #[ts(type = "number")]
    pub uptime_secs: u64,
    /// プロセス起動時刻（UNIX エポックミリ秒、OS から取得可能な場合のみ）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub started_at_ms: Option<u64>,
    /// グループ内ツリー深さ（ルート子プロセス = `0`、孫 = `1`、…）。
    pub depth: u32,
    /// 秘密情報マスクおよび最大 256 文字トリミング済みのコマンドライン。
    pub command_line: String,
}

/// エージェントセッション別のプロセスツリー＆合算リソースグループ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SessionResourceGroup {
    pub session_id: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub session_title: String,
    pub driver_id: String,
    pub status: SessionStatus,
    /// 帰属する全子孫プロセスの合計 CPU 使用率（`0.0..=100.0`）。
    pub total_cpu_percent: f32,
    /// 帰属する全子孫プロセスの合計 RSS バイト数。
    #[ts(type = "number")]
    pub total_memory_bytes: u64,
    /// 帰属する OS プロセス数（`processes.len()`）。
    pub process_count: u32,
    /// 内蔵ハーネス（本体がデーモンプロセス内でインプロセス実行されるドライバー）かどうか。
    pub in_process_harness: bool,
    /// ツリー行きがけ順（親→子）に並んだ帰属 OS プロセス一覧。
    pub processes: Vec<ProcessResourceEntry>,
}

/// 独立ローカル PTY 別のプロセスツリー＆合算リソースグループ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct PtyResourceGroup {
    pub pty_id: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub shell: String,
    pub cwd: String,
    pub alive: bool,
    /// ルートシェルおよび全子孫プロセスの合計 CPU 使用率（`0.0..=100.0`）。
    pub total_cpu_percent: f32,
    /// ルートシェルおよび全子孫プロセスの合計 RSS バイト数。
    #[ts(type = "number")]
    pub total_memory_bytes: u64,
    /// 帰属する OS プロセス数（`processes.len()`）。
    pub process_count: u32,
    /// ツリー行きがけ順（ルートシェル→子孫）に並んだ帰属 OS プロセス一覧。
    pub processes: Vec<ProcessResourceEntry>,
}

/// `system.resources.snapshot` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SystemResourcesSnapshotResult {
    #[ts(type = "number")]
    pub captured_at_ms: u64,
    pub system: SystemResourceSummary,
    pub daemon: DaemonResourceSummary,
    pub sessions: Vec<SessionResourceGroup>,
    pub ptys: Vec<PtyResourceGroup>,
}

/// `system.process.terminate` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemProcessTerminateParams {
    pub pid: u32,
    /// `true` 指定時は Unix でもグレースフル待機を省略して即時 `SIGKILL` を送出する（既定 `false`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub force: Option<bool>,
}

/// `system.process.terminate` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemProcessTerminateResult {
    pub pid: u32,
    pub terminated: bool,
    pub already_exited: bool,
    /// 実際に適用された終了シグナル／API 名（`"SIGTERM"`, `"SIGTERM->SIGKILL"`, `"SIGKILL"`, `"TerminateProcess"`, `"none"`）。
    pub signal_sent: String,
}

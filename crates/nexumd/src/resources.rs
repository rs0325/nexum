#![forbid(unsafe_code)]
//! オンデマンド OS リソースモニター・エージェント子孫プロセスツリー帰属・安全停止エンジン。
//!
//! - 起動時は `Option<ResourceMonitorState> = None` でヒープ増分 0 B・常駐タスク 0 本を維持
//! - 初回呼び出し時のみ `tokio::task::spawn_blocking` 内で 2 点差分 CPU% を計測
//! - 最終アクセスから `idle_ttl`（既定 60 秒）経過後に世代番号付きワンショットタイマーで自動解放
//! - 4 つの厳格重複排除ルールによりグループ間・デーモン間の二重計上を構造的に排除
//! - 2 段階コマンドライン秘密マスク＋256 文字 UTF-8 境界安全トリミング
//! - 5 段階安全停止ゲート（予約 PID・自デーモン・祖先・管理下アクティブツリー・Post-order TOCTOU 検証）

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nexum_contracts::{
    DaemonResourceSummary, ErrorCode, ProcessResourceEntry, PtyResourceGroup, SessionResourceGroup,
    SessionStatus, SystemProcessTerminateParams, SystemProcessTerminateResult,
    SystemResourceSummary, SystemResourcesSnapshotParams, SystemResourcesSnapshotResult,
};
use nexum_core::id::unix_time_ms;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use sysinfo::{MemoryRefreshKind, Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
#[cfg(unix)]
use sysinfo::{ProcessStatus, Signal};
use tokio::sync::Mutex;

use crate::AppState;
use crate::rpc::RpcError;

/// アイドル時の `sysinfo::System` 自動解放までの既定タイムアウト（60 秒）。
pub const DEFAULT_MONITOR_IDLE_TTL: Duration = Duration::from_secs(60);

/// コマンドライン表示の最大文字数（UTF-8 スカラー値数）。
pub const MAX_COMMAND_LINE_CHARS: usize = 256;

/// 連続バースト呼び出し時に CPU カウンタが 0 リセットされるのを防ぐ最小更新間隔。
const MIN_REFRESH_DELTA: Duration = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;

#[cfg(unix)]
const GRACEFUL_TERM_POLL_INTERVAL: Duration = Duration::from_millis(100);
#[cfg(unix)]
const GRACEFUL_TERM_TIMEOUT: Duration = Duration::from_millis(1_500);

/// PID 再利用判定時の OS 秒精度丸め許容幅（秒）。
const START_TIME_SKEW_TOLERANCE_SECS: u64 = 2;

#[derive(Debug, Clone)]
struct RawProcessInfo {
    pid: u32,
    ppid: Option<u32>,
    name: String,
    command_line: String,
    cpu_percent: f32,
    memory_bytes: u64,
    uptime_secs: u64,
    start_time_secs: u64,
}

#[derive(Debug, Clone)]
struct RawSystemSnapshot {
    total_cpu_percent: f32,
    logical_cpu_count: u32,
    total_memory_bytes: u64,
    used_memory_bytes: u64,
    processes: HashMap<u32, RawProcessInfo>,
}

struct ResourceMonitorState {
    system: System,
    last_cpu_refreshed_at: Instant,
    last_raw_snapshot: Option<Arc<RawSystemSnapshot>>,
}

/// 遅延初期化・自動メモリ解放対応のリソースモニター。
pub struct ResourceMonitor {
    inner: Arc<Mutex<Option<ResourceMonitorState>>>,
    access_generation: Arc<AtomicU64>,
    idle_ttl: Duration,
}

impl Default for ResourceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceMonitor {
    /// 起動時メモリ 0 B・常駐タスク 0 本の未初期化モニターを生成する。
    pub fn new() -> Self {
        Self::with_idle_ttl(DEFAULT_MONITOR_IDLE_TTL)
    }

    /// 自動メモリ解放までのアイドル TTL を明示指定してモニターを生成する（主にテスト用）。
    pub fn with_idle_ttl(idle_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            access_generation: Arc::new(AtomicU64::new(0)),
            idle_ttl,
        }
    }

    /// 内部 `sysinfo::System` が現在確保されているかどうかを返す（遅延初期化・自動解放検証用）。
    pub async fn is_initialized(&self) -> bool {
        self.inner.lock().await.is_some()
    }

    fn schedule_idle_eviction(&self) {
        let generation = self.access_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let inner_ref = Arc::clone(&self.inner);
        let generation_ref = Arc::clone(&self.access_generation);
        let idle_ttl = self.idle_ttl;

        tokio::spawn(async move {
            tokio::time::sleep(idle_ttl).await;
            if generation_ref.load(Ordering::Acquire) != generation {
                return;
            }
            let mut guard = inner_ref.lock().await;
            if generation_ref.load(Ordering::Acquire) == generation {
                *guard = None;
            }
        });
    }

    async fn capture_raw_snapshot(&self) -> Result<Arc<RawSystemSnapshot>, RpcError> {
        let mut guard = self.inner.lock().await;

        if let Some(state) = guard.as_ref()
            && Instant::now().duration_since(state.last_cpu_refreshed_at) < MIN_REFRESH_DELTA
            && let Some(cached) = state.last_raw_snapshot.clone()
        {
            self.schedule_idle_eviction();
            return Ok(cached);
        }

        let existing = guard.take();
        let (updated_state, snapshot) = tokio::task::spawn_blocking(move || match existing {
            None => {
                let mut sys = System::new().map_err(|err| {
                    RpcError::new(
                        ErrorCode::InternalError,
                        format!("failed to initialize system monitor: {err}"),
                    )
                })?;
                let initial_proc_kind = full_process_refresh_kind();
                let delta_proc_kind = cpu_memory_process_refresh_kind();
                let mem_kind = MemoryRefreshKind::nothing().with_ram();

                sys.refresh_cpu_usage();
                sys.refresh_memory_specifics(mem_kind);
                sys.refresh_processes_specifics(ProcessesToUpdate::All, true, initial_proc_kind);

                std::thread::sleep(MIN_REFRESH_DELTA);

                sys.refresh_cpu_usage();
                sys.refresh_memory_specifics(mem_kind);
                sys.refresh_processes_specifics(ProcessesToUpdate::All, true, delta_proc_kind);

                let snap = Arc::new(extract_raw_snapshot(&sys));
                let state = ResourceMonitorState {
                    system: sys,
                    last_cpu_refreshed_at: Instant::now(),
                    last_raw_snapshot: Some(Arc::clone(&snap)),
                };
                Ok::<_, RpcError>((state, snap))
            }
            Some(mut state) => {
                let proc_kind = full_process_refresh_kind();
                let mem_kind = MemoryRefreshKind::nothing().with_ram();

                state.system.refresh_cpu_usage();
                state.system.refresh_memory_specifics(mem_kind);
                state
                    .system
                    .refresh_processes_specifics(ProcessesToUpdate::All, true, proc_kind);

                let snap = Arc::new(extract_raw_snapshot(&state.system));
                state.last_cpu_refreshed_at = Instant::now();
                state.last_raw_snapshot = Some(Arc::clone(&snap));
                Ok((state, snap))
            }
        })
        .await
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("resource monitor snapshot task failed: {err}"),
            )
        })??;

        *guard = Some(updated_state);
        self.schedule_idle_eviction();
        Ok(snapshot)
    }

    /// `system.resources.snapshot` RPC の実体処理。
    pub(crate) async fn snapshot(
        &self,
        state: &AppState,
        params: SystemResourcesSnapshotParams,
    ) -> Result<SystemResourcesSnapshotResult, RpcError> {
        let workspace_filter = params
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let workspaces = state.storage.list_workspaces().await?;
        let workspace_names: HashMap<String, String> = workspaces
            .into_iter()
            .map(|ws| (ws.workspace_id, ws.name))
            .collect();

        let db_sessions = state.storage.list_sessions(workspace_filter).await?;
        let live_session_info = state
            .orchestrator
            .collect_live_session_resource_info()
            .await;
        let live_session_pids: HashMap<String, Vec<u32>> = live_session_info
            .iter()
            .map(|(sid, (pids, _))| (sid.clone(), pids.clone()))
            .collect();
        let all_tracked_ptys = state.pty_manager.list_tracked_ptys(None);

        let raw = self.capture_raw_snapshot().await?;
        let daemon_pid = std::process::id();

        let daemon_proc = raw.processes.get(&daemon_pid);
        let daemon = DaemonResourceSummary {
            pid: daemon_pid,
            daemon_name: state.brand.daemon_name.clone(),
            cpu_percent: daemon_proc.map(|p| p.cpu_percent).unwrap_or(0.0),
            memory_bytes: daemon_proc.map(|p| p.memory_bytes).unwrap_or(0),
            uptime_ms: state.uptime_ms(),
        };

        let system = SystemResourceSummary {
            total_cpu_percent: raw.total_cpu_percent,
            logical_cpu_count: raw.logical_cpu_count,
            total_memory_bytes: raw.total_memory_bytes,
            used_memory_bytes: raw.used_memory_bytes,
        };

        let children_map = build_children_map(&raw.processes);
        let root_owner_map = build_root_owner_map(
            &live_session_pids,
            &all_tracked_ptys,
            &raw.processes,
            daemon_pid,
        );

        let mut claimed_pids = HashSet::new();
        claimed_pids.insert(daemon_pid);

        let mut sessions = Vec::new();
        for session in db_sessions {
            if session.driver_id == "system" {
                continue;
            }
            let is_live = live_session_pids.contains_key(&session.session_id);
            let owner = OwnerId::Session(session.session_id.clone());
            let root_pids = owner_roots_for(&root_owner_map, &owner);
            let processes = collect_owner_process_tree(
                &owner,
                &root_pids,
                &raw.processes,
                &children_map,
                &root_owner_map,
                &mut claimed_pids,
            );

            if !is_live && session.status != SessionStatus::Running && processes.is_empty() {
                continue;
            }

            let total_cpu_percent =
                sanitize_percent(processes.iter().map(|p| p.cpu_percent).sum::<f32>());
            let total_memory_bytes: u64 = processes
                .iter()
                .fold(0u64, |acc, p| acc.saturating_add(p.memory_bytes));
            let process_count = u32::try_from(processes.len()).unwrap_or(u32::MAX);
            let workspace_name = workspace_names
                .get(&session.workspace_id)
                .cloned()
                .unwrap_or_else(|| session.workspace_id.clone());

            let is_detached_worker = live_session_info
                .get(&session.session_id)
                .is_some_and(|(_, detached)| *detached);

            sessions.push(SessionResourceGroup {
                session_id: session.session_id,
                workspace_id: session.workspace_id,
                workspace_name,
                session_title: session.title,
                in_process_harness: !is_detached_worker
                    && session.driver_id == BUILTIN_HARNESS_DRIVER_ID,
                driver_id: session.driver_id,
                status: session.status,
                total_cpu_percent,
                total_memory_bytes,
                process_count,
                processes,
            });
        }

        let mut ptys = Vec::new();
        for tracked in all_tracked_ptys {
            let owner = OwnerId::Pty(tracked.info.pty_id.clone());
            let root_pids = owner_roots_for(&root_owner_map, &owner);
            let processes = collect_owner_process_tree(
                &owner,
                &root_pids,
                &raw.processes,
                &children_map,
                &root_owner_map,
                &mut claimed_pids,
            );

            if let Some(ws) = workspace_filter
                && tracked.info.workspace_id != ws
            {
                continue;
            }
            if !tracked.info.alive && processes.is_empty() {
                continue;
            }

            let total_cpu_percent =
                sanitize_percent(processes.iter().map(|p| p.cpu_percent).sum::<f32>());
            let total_memory_bytes: u64 = processes
                .iter()
                .fold(0u64, |acc, p| acc.saturating_add(p.memory_bytes));
            let process_count = u32::try_from(processes.len()).unwrap_or(u32::MAX);
            let workspace_name = workspace_names
                .get(&tracked.info.workspace_id)
                .cloned()
                .unwrap_or_else(|| tracked.info.workspace_id.clone());

            ptys.push(PtyResourceGroup {
                pty_id: tracked.info.pty_id,
                workspace_id: tracked.info.workspace_id,
                workspace_name,
                shell: tracked.info.shell,
                cwd: tracked.info.cwd,
                alive: tracked.info.alive,
                total_cpu_percent,
                total_memory_bytes,
                process_count,
                processes,
            });
        }

        Ok(SystemResourcesSnapshotResult {
            captured_at_ms: unix_time_ms(),
            system,
            daemon,
            sessions,
            ptys,
        })
    }

    /// `system.process.terminate` RPC の実体処理（5 段階安全停止ゲート）。
    pub(crate) async fn terminate_managed_process(
        &self,
        state: &AppState,
        params: SystemProcessTerminateParams,
    ) -> Result<SystemProcessTerminateResult, RpcError> {
        let target_pid = params.pid;
        let force = params.force.unwrap_or(false);

        // ゲート 1: 予約 PID 拒否
        if target_pid == 0 || target_pid == 1 {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                format!("refusing to terminate reserved pid: {target_pid}"),
            ));
        }

        // ゲート 2: 自デーモン保護
        let daemon_pid = std::process::id();
        if target_pid == daemon_pid {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "cannot terminate daemon itself",
            ));
        }

        // ゲート 3〜5 のため、終了要求時点の最新ルート PID を収集する
        let live_session_pids = state.orchestrator.collect_live_session_pids().await;
        let all_tracked_ptys = state.pty_manager.list_tracked_ptys(None);

        let (result, terminated_pids) = tokio::task::spawn_blocking(move || {
            let mut sys = System::new().map_err(|err| {
                RpcError::new(
                    ErrorCode::InternalError,
                    format!("failed to initialize system monitor: {err}"),
                )
            })?;
            let refresh_kind = ProcessRefreshKind::nothing().without_tasks();
            sys.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind);

            let proc_meta = extract_lightweight_process_meta(&sys);

            // ゲート 3: デーモン祖先プロセス保護
            let daemon_ancestors = collect_daemon_ancestors(daemon_pid, &proc_meta);
            if daemon_ancestors.contains(&target_pid) {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "cannot terminate an ancestor process of the daemon",
                ));
            }

            // ゲート 4: 最新プロセステーブル上の管理下アクティブツリー所属検証
            let children_map = build_children_map_from_meta(&proc_meta);
            let root_owner_map = build_root_owner_map_from_meta(
                &live_session_pids,
                &all_tracked_ptys,
                &proc_meta,
                daemon_pid,
            );

            let managed_owner_by_pid =
                build_managed_owner_index(&proc_meta, &children_map, &root_owner_map, daemon_pid);

            let Some(target_owner) = managed_owner_by_pid.get(&target_pid) else {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "pid is not an active managed process",
                ));
            };

            // ゲート 5: 対象サブツリーを葉→根（Post-order）で収集し start_time を記録
            let targets = collect_post_order_subtree(
                target_pid,
                target_owner,
                &proc_meta,
                &children_map,
                &root_owner_map,
                daemon_pid,
                &daemon_ancestors,
            );
            let terminated_pids: Vec<u32> = targets.iter().map(|&(pid, _)| pid).collect();

            Ok((
                execute_verified_termination(&mut sys, target_pid, &targets, force),
                terminated_pids,
            ))
        })
        .await
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("process termination task failed: {err}"),
            )
        })??;

        if result.terminated
            && let Some(state) = self.inner.lock().await.as_mut()
            && let Some(cached) = state.last_raw_snapshot.as_ref()
        {
            let mut updated = (**cached).clone();
            for pid in &terminated_pids {
                updated.processes.remove(pid);
            }
            state.last_raw_snapshot = Some(Arc::new(updated));
        }

        Ok(result)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum OwnerId {
    Session(String),
    Pty(String),
}

#[derive(Debug, Clone, Copy)]
struct ProcessMeta {
    ppid: Option<u32>,
    start_time_secs: u64,
}

fn full_process_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .without_tasks()
}

fn cpu_memory_process_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .without_tasks()
}

fn extract_raw_snapshot(sys: &System) -> RawSystemSnapshot {
    let logical_cpu_count = u32::try_from(sys.cpus().len()).unwrap_or(1).max(1);
    let total_cpu_percent = sanitize_percent(sys.global_cpu_usage());
    let total_memory_bytes = sys.total_memory();
    let used_memory_bytes = sys.used_memory();

    let mut processes = HashMap::with_capacity(sys.processes().len());
    for (pid, proc_entry) in sys.processes() {
        let pid_u32 = pid.as_u32();
        let ppid = proc_entry.parent().map(Pid::as_u32).filter(|&p| p != 0);
        let name = proc_entry.name().to_string_lossy().into_owned();
        let command_line = sanitize_process_cmd_parts(proc_entry.cmd(), proc_entry.name());
        let cpu_percent = normalize_process_cpu_percent(proc_entry.cpu_usage(), logical_cpu_count);
        let memory_bytes = proc_entry.memory();
        let uptime_secs = proc_entry.run_time();
        let start_time_secs = proc_entry.start_time();

        processes.insert(
            pid_u32,
            RawProcessInfo {
                pid: pid_u32,
                ppid,
                name,
                command_line,
                cpu_percent,
                memory_bytes,
                uptime_secs,
                start_time_secs,
            },
        );
    }

    RawSystemSnapshot {
        total_cpu_percent,
        logical_cpu_count,
        total_memory_bytes,
        used_memory_bytes,
        processes,
    }
}

fn extract_lightweight_process_meta(sys: &System) -> HashMap<u32, ProcessMeta> {
    let mut meta = HashMap::with_capacity(sys.processes().len());
    for (pid, proc_entry) in sys.processes() {
        meta.insert(
            pid.as_u32(),
            ProcessMeta {
                ppid: proc_entry.parent().map(Pid::as_u32).filter(|&p| p != 0),
                start_time_secs: proc_entry.start_time(),
            },
        );
    }
    meta
}

/// 単一コア基準の CPU% を論理コア数で除算し、システム全体比 `0.0..=100.0` へ正規化する。
pub fn normalize_process_cpu_percent(raw_core_percent: f32, logical_cpu_count: u32) -> f32 {
    let cores = logical_cpu_count.max(1) as f32;
    sanitize_percent(raw_core_percent / cores)
}

/// `NaN` / `Infinity` を 0.0 へ無害化し、`0.0..=100.0` の小数第 1 位丸めへ正規化する。
pub fn sanitize_percent(val: f32) -> f32 {
    if val.is_finite() {
        (val.clamp(0.0, 100.0) * 10.0).round() / 10.0
    } else {
        0.0
    }
}

/// プロセスのコマンドライン引数配列を結合し、2 段階秘密マスクおよび 256 文字トリミングを適用する。
pub fn sanitize_process_cmd_parts(cmd_parts: &[OsString], fallback_name: &OsStr) -> String {
    let joined = if cmd_parts.is_empty() {
        fallback_name.to_string_lossy().into_owned()
    } else {
        cmd_parts
            .iter()
            .map(|part| part.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let sanitized = sanitize_process_command_line(&joined);
    if sanitized.is_empty() {
        sanitize_process_command_line(&fallback_name.to_string_lossy())
    } else {
        sanitized
    }
}

/// コマンドライン文字列を 2 段階秘密マスク（`nexum_lease` + `web_push`）と 256 文字上限で無害化する。
pub fn sanitize_process_command_line(raw: &str) -> String {
    let control_cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();

    let stage1 = nexum_lease::mask_audit_summary(&control_cleaned);
    let stage2 = crate::web_push::redact_sensitive_text(&stage1);
    truncate_command_chars(&stage2, MAX_COMMAND_LINE_CHARS)
}

fn truncate_command_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = input.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }
    if chars.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

fn start_time_is_monotonic(parent_start: u64, child_start: u64) -> bool {
    if parent_start == 0 || child_start == 0 {
        return true;
    }
    child_start.saturating_add(START_TIME_SKEW_TOLERANCE_SECS) >= parent_start
}

fn build_children_map(processes: &HashMap<u32, RawProcessInfo>) -> HashMap<u32, Vec<u32>> {
    let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, info) in processes {
        if let Some(ppid) = info.ppid
            && ppid != pid
        {
            map.entry(ppid).or_default().push(pid);
        }
    }
    for children in map.values_mut() {
        children.sort_unstable();
    }
    map
}

fn build_children_map_from_meta(meta: &HashMap<u32, ProcessMeta>) -> HashMap<u32, Vec<u32>> {
    let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, info) in meta {
        if let Some(ppid) = info.ppid
            && ppid != pid
        {
            map.entry(ppid).or_default().push(pid);
        }
    }
    for children in map.values_mut() {
        children.sort_unstable();
    }
    map
}

fn build_root_owner_map(
    live_session_pids: &HashMap<String, Vec<u32>>,
    tracked_ptys: &[nexum_drivers::pty::TrackedPtyEntry],
    processes: &HashMap<u32, RawProcessInfo>,
    daemon_pid: u32,
) -> BTreeMap<u32, OwnerId> {
    let mut map = BTreeMap::new();

    let mut session_ids: Vec<&String> = live_session_pids.keys().collect();
    session_ids.sort();
    for sid in session_ids {
        if let Some(pids) = live_session_pids.get(sid) {
            for &pid in pids {
                if pid == 0 || pid == daemon_pid || !processes.contains_key(&pid) {
                    continue;
                }
                map.entry(pid)
                    .or_insert_with(|| OwnerId::Session(sid.clone()));
            }
        }
    }

    let mut sorted_ptys: Vec<&nexum_drivers::pty::TrackedPtyEntry> = tracked_ptys.iter().collect();
    sorted_ptys.sort_by(|a, b| a.info.pty_id.cmp(&b.info.pty_id));
    for tracked in sorted_ptys {
        for pid in tracked.effective_root_pids() {
            if pid == 0 || pid == daemon_pid || !processes.contains_key(&pid) {
                continue;
            }
            map.entry(pid)
                .or_insert_with(|| OwnerId::Pty(tracked.info.pty_id.clone()));
        }
    }

    map
}

fn build_root_owner_map_from_meta(
    live_session_pids: &HashMap<String, Vec<u32>>,
    tracked_ptys: &[nexum_drivers::pty::TrackedPtyEntry],
    meta: &HashMap<u32, ProcessMeta>,
    daemon_pid: u32,
) -> BTreeMap<u32, OwnerId> {
    let mut map = BTreeMap::new();

    let mut session_ids: Vec<&String> = live_session_pids.keys().collect();
    session_ids.sort();
    for sid in session_ids {
        if let Some(pids) = live_session_pids.get(sid) {
            for &pid in pids {
                if pid == 0 || pid == daemon_pid || !meta.contains_key(&pid) {
                    continue;
                }
                map.entry(pid)
                    .or_insert_with(|| OwnerId::Session(sid.clone()));
            }
        }
    }

    let mut sorted_ptys: Vec<&nexum_drivers::pty::TrackedPtyEntry> = tracked_ptys.iter().collect();
    sorted_ptys.sort_by(|a, b| a.info.pty_id.cmp(&b.info.pty_id));
    for tracked in sorted_ptys {
        for pid in tracked.effective_root_pids() {
            if pid == 0 || pid == daemon_pid || !meta.contains_key(&pid) {
                continue;
            }
            map.entry(pid)
                .or_insert_with(|| OwnerId::Pty(tracked.info.pty_id.clone()));
        }
    }

    map
}

fn owner_roots_for(root_owner_map: &BTreeMap<u32, OwnerId>, owner: &OwnerId) -> Vec<u32> {
    root_owner_map
        .iter()
        .filter_map(|(&pid, registered)| (registered == owner).then_some(pid))
        .collect()
}

fn collect_owner_process_tree(
    owner: &OwnerId,
    root_pids: &[u32],
    processes: &HashMap<u32, RawProcessInfo>,
    children_map: &HashMap<u32, Vec<u32>>,
    root_owner_map: &BTreeMap<u32, OwnerId>,
    claimed_pids: &mut HashSet<u32>,
) -> Vec<ProcessResourceEntry> {
    if root_pids.is_empty() {
        return Vec::new();
    }

    let mut queue: VecDeque<(u32, u32)> = VecDeque::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut owned_roots: Vec<u32> = Vec::new();
    let mut owned_children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut depths: HashMap<u32, u32> = HashMap::new();

    let root_set: HashSet<u32> = root_pids.iter().copied().collect();
    let effective_top_roots: Vec<u32> = root_pids
        .iter()
        .copied()
        .filter(|&pid| {
            // 同一 Owner 内の別ルート（例: worker_pid）の子孫である報告済み子 PID は
            // depth=0 の重複ルートにせず、BFS で正しい depth >= 1 として帰属させる。
            let mut current = pid;
            let mut guard_seen = HashSet::new();
            guard_seen.insert(current);
            while let Some(info) = processes.get(&current) {
                let Some(ppid) = info.ppid else {
                    break;
                };
                if !guard_seen.insert(ppid) {
                    break;
                }
                if let Some(parent_info) = processes.get(&ppid)
                    && start_time_is_monotonic(parent_info.start_time_secs, info.start_time_secs)
                {
                    if root_set.contains(&ppid) {
                        return false;
                    }
                    current = ppid;
                } else {
                    break;
                }
            }
            true
        })
        .collect();

    for &root_pid in &effective_top_roots {
        if !processes.contains_key(&root_pid) {
            continue;
        }
        if !claimed_pids.insert(root_pid) {
            continue;
        }
        visited.insert(root_pid);
        depths.insert(root_pid, 0);
        owned_roots.push(root_pid);
        queue.push_back((root_pid, 0));
    }

    while let Some((pid, depth)) = queue.pop_front() {
        let Some(parent_info) = processes.get(&pid) else {
            continue;
        };
        let Some(children) = children_map.get(&pid) else {
            continue;
        };
        for &child_pid in children {
            if visited.contains(&child_pid) {
                continue;
            }
            if root_owner_map
                .get(&child_pid)
                .is_some_and(|child_owner| child_owner != owner)
            {
                continue;
            }
            let Some(child_info) = processes.get(&child_pid) else {
                continue;
            };
            if !start_time_is_monotonic(parent_info.start_time_secs, child_info.start_time_secs) {
                continue;
            }
            if !claimed_pids.insert(child_pid) {
                continue;
            }
            visited.insert(child_pid);
            let child_depth = depth.saturating_add(1);
            depths.insert(child_pid, child_depth);
            owned_children.entry(pid).or_default().push(child_pid);
            queue.push_back((child_pid, child_depth));
        }
    }

    // UI 表示向けにルートから行きがけ順（親→子、子 PID 昇順）へ整列する。
    let mut entries = Vec::with_capacity(visited.len());
    let mut stack: Vec<u32> = Vec::new();
    for &root_pid in owned_roots.iter().rev() {
        stack.push(root_pid);
    }

    while let Some(pid) = stack.pop() {
        if let Some(info) = processes.get(&pid) {
            let depth = depths.get(&pid).copied().unwrap_or(0);
            let started_at_ms =
                (info.start_time_secs > 0).then(|| info.start_time_secs.saturating_mul(1_000));
            entries.push(ProcessResourceEntry {
                pid: info.pid,
                ppid: info.ppid,
                name: info.name.clone(),
                cpu_percent: info.cpu_percent,
                memory_bytes: info.memory_bytes,
                uptime_secs: info.uptime_secs,
                started_at_ms,
                depth,
                command_line: info.command_line.clone(),
            });
        }
        if let Some(children) = owned_children.get(&pid) {
            for &child_pid in children.iter().rev() {
                stack.push(child_pid);
            }
        }
    }

    entries
}

fn collect_daemon_ancestors(daemon_pid: u32, meta: &HashMap<u32, ProcessMeta>) -> HashSet<u32> {
    let mut ancestors = HashSet::new();
    let mut current = daemon_pid;
    let mut visited = HashSet::new();
    visited.insert(daemon_pid);

    while let Some(info) = meta.get(&current) {
        let Some(ppid) = info.ppid else {
            break;
        };
        if ppid == 0 || !visited.insert(ppid) {
            break;
        }
        ancestors.insert(ppid);
        current = ppid;
    }

    ancestors
}

fn build_managed_owner_index(
    meta: &HashMap<u32, ProcessMeta>,
    children_map: &HashMap<u32, Vec<u32>>,
    root_owner_map: &BTreeMap<u32, OwnerId>,
    daemon_pid: u32,
) -> HashMap<u32, OwnerId> {
    let mut owners_order: Vec<OwnerId> = root_owner_map.values().cloned().collect();
    owners_order.sort();
    owners_order.dedup();

    let mut claimed = HashSet::new();
    claimed.insert(daemon_pid);

    let mut managed = HashMap::new();
    for owner in owners_order {
        let roots = owner_roots_for(root_owner_map, &owner);
        let mut queue = VecDeque::new();
        for root_pid in roots {
            if claimed.insert(root_pid) {
                managed.insert(root_pid, owner.clone());
                queue.push_back(root_pid);
            }
        }
        while let Some(pid) = queue.pop_front() {
            let Some(parent_info) = meta.get(&pid) else {
                continue;
            };
            let Some(children) = children_map.get(&pid) else {
                continue;
            };
            for &child_pid in children {
                if root_owner_map
                    .get(&child_pid)
                    .is_some_and(|child_owner| child_owner != &owner)
                {
                    continue;
                }
                let Some(child_info) = meta.get(&child_pid) else {
                    continue;
                };
                if !start_time_is_monotonic(parent_info.start_time_secs, child_info.start_time_secs)
                {
                    continue;
                }
                if claimed.insert(child_pid) {
                    managed.insert(child_pid, owner.clone());
                    queue.push_back(child_pid);
                }
            }
        }
    }

    managed
}

fn collect_post_order_subtree(
    root_pid: u32,
    owner: &OwnerId,
    meta: &HashMap<u32, ProcessMeta>,
    children_map: &HashMap<u32, Vec<u32>>,
    root_owner_map: &BTreeMap<u32, OwnerId>,
    daemon_pid: u32,
    daemon_ancestors: &HashSet<u32>,
) -> Vec<(u32, u64)> {
    let mut visited = HashSet::with_capacity(daemon_ancestors.len() + 3);
    visited.insert(0);
    visited.insert(1);
    visited.insert(daemon_pid);
    visited.extend(daemon_ancestors.iter().copied());
    let mut out = Vec::new();

    fn dfs(
        pid: u32,
        owner: &OwnerId,
        meta: &HashMap<u32, ProcessMeta>,
        children_map: &HashMap<u32, Vec<u32>>,
        root_owner_map: &BTreeMap<u32, OwnerId>,
        visited: &mut HashSet<u32>,
        out: &mut Vec<(u32, u64)>,
    ) {
        if !visited.insert(pid) {
            return;
        }
        let Some(parent_info) = meta.get(&pid) else {
            return;
        };
        if let Some(children) = children_map.get(&pid) {
            for &child_pid in children {
                if root_owner_map
                    .get(&child_pid)
                    .is_some_and(|child_owner| child_owner != owner)
                {
                    continue;
                }
                let Some(child_info) = meta.get(&child_pid) else {
                    continue;
                };
                if !start_time_is_monotonic(parent_info.start_time_secs, child_info.start_time_secs)
                {
                    continue;
                }
                dfs(
                    child_pid,
                    owner,
                    meta,
                    children_map,
                    root_owner_map,
                    visited,
                    out,
                );
            }
        }
        out.push((pid, parent_info.start_time_secs));
    }

    dfs(
        root_pid,
        owner,
        meta,
        children_map,
        root_owner_map,
        &mut visited,
        &mut out,
    );
    out
}

fn is_process_alive(proc_entry: &sysinfo::Process) -> bool {
    #[cfg(target_os = "linux")]
    {
        !matches!(
            proc_entry.status(),
            ProcessStatus::Zombie | ProcessStatus::Dead
        )
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // macOS では sysinfo が Uninterruptible を Dead にマップするため Zombie のみ除外する。
        proc_entry.status() != ProcessStatus::Zombie
    }
    #[cfg(not(unix))]
    {
        let _ = proc_entry;
        true
    }
}

fn process_matches_expected_start(
    sys: &System,
    pid: u32,
    expected_start_time: u64,
) -> Option<&sysinfo::Process> {
    let proc_entry = sys.process(Pid::from_u32(pid))?;
    if !is_process_alive(proc_entry) {
        return None;
    }
    if proc_entry.start_time() == expected_start_time {
        Some(proc_entry)
    } else {
        None
    }
}

fn execute_verified_termination(
    sys: &mut System,
    target_pid: u32,
    targets: &[(u32, u64)],
    force: bool,
) -> SystemProcessTerminateResult {
    let refresh_kind = ProcessRefreshKind::nothing().without_tasks();
    let pids: Vec<Pid> = targets.iter().map(|&(p, _)| Pid::from_u32(p)).collect();
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, refresh_kind);

    let target_expected_start = targets
        .iter()
        .find(|&&(p, _)| p == target_pid)
        .map(|&(_, st)| st);

    let Some(target_start) = target_expected_start else {
        return SystemProcessTerminateResult {
            pid: target_pid,
            terminated: false,
            already_exited: true,
            signal_sent: "none".to_owned(),
        };
    };

    if process_matches_expected_start(sys, target_pid, target_start).is_none() {
        return SystemProcessTerminateResult {
            pid: target_pid,
            terminated: false,
            already_exited: true,
            signal_sent: "none".to_owned(),
        };
    }

    #[cfg(unix)]
    {
        if !force {
            let mut any_sent = false;
            for &(sub_pid, expected_start) in targets {
                if let Some(proc_entry) =
                    process_matches_expected_start(sys, sub_pid, expected_start)
                    && proc_entry.kill_with(Signal::Term).unwrap_or(false)
                {
                    any_sent = true;
                }
            }

            if !any_sent {
                return SystemProcessTerminateResult {
                    pid: target_pid,
                    terminated: false,
                    already_exited: true,
                    signal_sent: "none".to_owned(),
                };
            }

            let deadline = Instant::now() + GRACEFUL_TERM_TIMEOUT;
            loop {
                std::thread::sleep(GRACEFUL_TERM_POLL_INTERVAL);
                sys.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, refresh_kind);
                let any_alive = targets.iter().any(|&(sub_pid, expected_start)| {
                    process_matches_expected_start(sys, sub_pid, expected_start).is_some()
                });
                if !any_alive {
                    return SystemProcessTerminateResult {
                        pid: target_pid,
                        terminated: true,
                        already_exited: false,
                        signal_sent: "SIGTERM".to_owned(),
                    };
                }
                if Instant::now() >= deadline {
                    break;
                }
            }

            let mut escalated = false;
            for &(sub_pid, expected_start) in targets {
                if let Some(proc_entry) =
                    process_matches_expected_start(sys, sub_pid, expected_start)
                    && proc_entry.kill_with(Signal::Kill).unwrap_or(false)
                {
                    escalated = true;
                }
            }

            return SystemProcessTerminateResult {
                pid: target_pid,
                terminated: true,
                already_exited: false,
                signal_sent: if escalated {
                    "SIGTERM->SIGKILL".to_owned()
                } else {
                    "SIGTERM".to_owned()
                },
            };
        }
    }

    // Windows または Unix で force == true
    let _ = force;
    let mut any_sent = false;
    for &(sub_pid, expected_start) in targets {
        if let Some(proc_entry) = process_matches_expected_start(sys, sub_pid, expected_start)
            && proc_entry.kill()
        {
            any_sent = true;
        }
    }

    if !any_sent {
        return SystemProcessTerminateResult {
            pid: target_pid,
            terminated: false,
            already_exited: true,
            signal_sent: "none".to_owned(),
        };
    }

    let signal_sent = if cfg!(windows) {
        "TerminateProcess".to_owned()
    } else {
        "SIGKILL".to_owned()
    };

    SystemProcessTerminateResult {
        pid: target_pid,
        terminated: true,
        already_exited: false,
        signal_sent,
    }
}

fn normalize_path_for_match(raw: &str) -> String {
    let trimmed = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"//?/"))
        .unwrap_or(raw);
    let unified = trimmed.replace('\\', "/");
    let stripped = unified.trim_end_matches('/');
    #[cfg(windows)]
    {
        stripped.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped.to_owned()
    }
}

fn cmd_matches_worker_dir(cmd_parts: &[OsString], expected_worker_dir: &Path) -> bool {
    if cmd_parts.is_empty() {
        return false;
    }
    let mut candidates = vec![normalize_path_for_match(
        &expected_worker_dir.to_string_lossy(),
    )];
    if let Ok(canon) = std::fs::canonicalize(expected_worker_dir) {
        let norm = normalize_path_for_match(&canon.to_string_lossy());
        if !candidates.contains(&norm) {
            candidates.push(norm);
        }
    }
    candidates.retain(|c| !c.is_empty());
    if candidates.is_empty() {
        return false;
    }

    cmd_parts.iter().any(|part| {
        let arg = part.to_string_lossy();
        let value = arg.strip_prefix("--worker-dir=").unwrap_or(arg.as_ref());
        let norm_arg = normalize_path_for_match(value);
        candidates
            .iter()
            .any(|cand| norm_arg == *cand || norm_arg.contains(cand.as_str()))
    })
}

/// 対象プロセスが指定ワーカーと同一身元であるかを検証する（PID 再利用による誤殺防止）。
fn worker_identity_matches(
    proc_start_time_secs: u64,
    cmd_parts: &[OsString],
    expected_started_at_ms: Option<u64>,
    expected_worker_dir: Option<&Path>,
) -> bool {
    let mut verified_signal = false;

    if let Some(started_at_ms) = expected_started_at_ms {
        let expected_secs = started_at_ms / 1_000;
        if proc_start_time_secs > 0 {
            if proc_start_time_secs.abs_diff(expected_secs) > START_TIME_SKEW_TOLERANCE_SECS {
                return false;
            }
            verified_signal = true;
        }
    }

    if let Some(worker_dir) = expected_worker_dir
        && !cmd_parts.is_empty()
    {
        if !cmd_matches_worker_dir(cmd_parts, worker_dir) {
            return false;
        }
        verified_signal = true;
    }

    verified_signal
}

fn is_descendant_of(
    candidate_pid: u32,
    ancestor_pid: u32,
    meta: &HashMap<u32, ProcessMeta>,
) -> bool {
    let mut current = candidate_pid;
    let mut visited = HashSet::new();
    while let Some(info) = meta.get(&current) {
        if !visited.insert(current) {
            return false;
        }
        let Some(ppid) = info.ppid else {
            return false;
        };
        if ppid == ancestor_pid {
            return true;
        }
        if ppid == 0 {
            return false;
        }
        current = ppid;
    }
    false
}

/// 孤児化・異常切断されたワーカープロセスおよびその管理下サブツリーを強制終了する。
///
/// `sysinfo` で取得したプロセステーブルから `worker_pid` の身元（起動時刻および
/// `worker_dir` 起動引数）と `daemon_pid`・祖先プロセス除外を検証した上で、
/// 葉→根（Post-order）で終了する。PID 再利用等で身元不一致の場合は kill を中止する。
pub fn terminate_worker_process_tree(
    worker_pid: u32,
    extra_root_pids: &[u32],
    expected_started_at_ms: Option<u64>,
    expected_worker_dir: Option<&Path>,
) {
    let daemon_pid = std::process::id();
    let Ok(mut sys) = System::new() else {
        return;
    };
    let refresh_kind = ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .without_tasks();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind);

    let proc_meta = extract_lightweight_process_meta(&sys);
    let daemon_ancestors = collect_daemon_ancestors(daemon_pid, &proc_meta);
    let children_map = build_children_map_from_meta(&proc_meta);

    let mut root_pids = Vec::with_capacity(extra_root_pids.len() + 1);
    let mut verified_worker_pid: Option<u32> = None;

    if worker_pid != 0
        && worker_pid != 1
        && worker_pid != daemon_pid
        && !daemon_ancestors.contains(&worker_pid)
        && let Some(proc_entry) = sys.process(Pid::from_u32(worker_pid))
        && is_process_alive(proc_entry)
    {
        if !worker_identity_matches(
            proc_entry.start_time(),
            proc_entry.cmd(),
            expected_started_at_ms,
            expected_worker_dir,
        ) {
            // PID 再利用済みの無関係プロセスを誤殺しないよう即座に中止する。
            return;
        }
        verified_worker_pid = Some(worker_pid);
        root_pids.push(worker_pid);
    }

    let expected_start_secs = expected_started_at_ms.map(|ms| ms / 1_000);
    for &pid in extra_root_pids {
        if pid == 0
            || pid == 1
            || pid == daemon_pid
            || daemon_ancestors.contains(&pid)
            || root_pids.contains(&pid)
        {
            continue;
        }
        let Some(child_meta) = proc_meta.get(&pid) else {
            continue;
        };
        let is_worker_descendant =
            verified_worker_pid.is_some_and(|wpid| is_descendant_of(pid, wpid, &proc_meta));
        let started_after_worker = expected_start_secs.is_some_and(|exp_secs| {
            child_meta.start_time_secs > 0
                && child_meta
                    .start_time_secs
                    .saturating_add(START_TIME_SKEW_TOLERANCE_SECS)
                    >= exp_secs
        });
        if is_worker_descendant || started_after_worker {
            root_pids.push(pid);
        }
    }

    if root_pids.is_empty() {
        return;
    }

    let owner = OwnerId::Session("abandoned-worker".to_owned());
    let root_owner_map: BTreeMap<u32, OwnerId> =
        root_pids.iter().map(|&p| (p, owner.clone())).collect();

    let mut visited = HashSet::with_capacity(daemon_ancestors.len() + 3);
    visited.insert(0);
    visited.insert(1);
    visited.insert(daemon_pid);
    visited.extend(daemon_ancestors.iter().copied());

    let mut targets: Vec<(u32, u64)> = Vec::new();
    for &root_pid in &root_pids {
        let sub = collect_post_order_subtree(
            root_pid,
            &owner,
            &proc_meta,
            &children_map,
            &root_owner_map,
            daemon_pid,
            &daemon_ancestors,
        );
        for (pid, start_time) in sub {
            if visited.insert(pid) {
                targets.push((pid, start_time));
            }
        }
    }

    if targets.is_empty() {
        return;
    }

    let pids: Vec<Pid> = targets.iter().map(|&(p, _)| Pid::from_u32(p)).collect();
    let verify_refresh = ProcessRefreshKind::nothing().without_tasks();
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, verify_refresh);

    for &(sub_pid, expected_start) in &targets {
        if let Some(proc_entry) = process_matches_expected_start(&sys, sub_pid, expected_start) {
            let _ = proc_entry.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu正規化と非有限値サニタイズが安全に動作する() {
        assert_eq!(normalize_process_cpu_percent(400.0, 8), 50.0);
        assert_eq!(normalize_process_cpu_percent(1200.0, 8), 100.0);
        assert_eq!(normalize_process_cpu_percent(-5.0, 8), 0.0);
        assert_eq!(normalize_process_cpu_percent(f32::NAN, 8), 0.0);
        assert_eq!(normalize_process_cpu_percent(f32::INFINITY, 8), 0.0);
        assert_eq!(normalize_process_cpu_percent(50.0, 0), 50.0);
    }

    #[test]
    fn コマンドライン秘密マスクと256文字トリミングが機能する() {
        let raw = "node app.js --api-key \"topsecret value\" --token=sk-test-secret-1234567890 \
                   DATABASE_URL=postgres://admin:supersecret@db.local/app \
                   Authorization: Bearer secret-jwt-token \
                   https://example.com/api?token=querysecret123";
        let sanitized = sanitize_process_command_line(raw);
        assert!(!sanitized.contains("topsecret"));
        assert!(!sanitized.contains("sk-test-secret-1234567890"));
        assert!(!sanitized.contains("supersecret"));
        assert!(!sanitized.contains("secret-jwt-token"));
        assert!(!sanitized.contains("querysecret123"));
        assert!(sanitized.contains("[REDACTED]"));

        // 制御文字がスペースへ無害化されること
        let ctrl = sanitize_process_command_line("cmd\x1b[31m\narg\tval");
        assert!(!ctrl.chars().any(|c| c.is_control()));

        // マルチバイト文字を含む 400 文字超が UTF-8 境界安全に 256 文字へ切り詰められること
        let long_input = "あ".repeat(400);
        let truncated = sanitize_process_command_line(&long_input);
        assert_eq!(truncated.chars().count(), MAX_COMMAND_LINE_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn コマンド空時はフォールバック名を使用する() {
        let out = sanitize_process_cmd_parts(&[], OsStr::new("my-worker\n"));
        assert_eq!(out, "my-worker");
    }

    #[test]
    fn 重複排除ルールが異オーナー境界とpid再利用を正しく処理する() {
        let mut processes = HashMap::new();
        let make_proc = |pid: u32, ppid: Option<u32>, start_time_secs: u64| RawProcessInfo {
            pid,
            ppid,
            name: format!("proc-{pid}"),
            command_line: format!("proc-{pid}"),
            cpu_percent: 10.0,
            memory_bytes: 1000,
            uptime_secs: 10,
            start_time_secs,
        };
        // Session A: 100 -> 101 -> 102
        // Session B (別オーナールートが 101 の子として 200 に登録): 200 -> 201
        // PID 再利用 (親 100 の開始時刻 500 より古い開始時刻 100 の誤結合子 103)
        processes.insert(100, make_proc(100, Some(1), 500));
        processes.insert(101, make_proc(101, Some(100), 501));
        processes.insert(102, make_proc(102, Some(101), 502));
        processes.insert(103, make_proc(103, Some(100), 100));
        processes.insert(200, make_proc(200, Some(101), 505));
        processes.insert(201, make_proc(201, Some(200), 506));

        let children_map = build_children_map(&processes);
        let mut live_sessions = HashMap::new();
        live_sessions.insert("sess_a".to_owned(), vec![100]);
        live_sessions.insert("sess_b".to_owned(), vec![200]);

        let root_owner_map = build_root_owner_map(&live_sessions, &[], &processes, 1);
        let mut claimed = HashSet::new();
        claimed.insert(1);

        let owner_a = OwnerId::Session("sess_a".to_owned());
        let tree_a = collect_owner_process_tree(
            &owner_a,
            &owner_roots_for(&root_owner_map, &owner_a),
            &processes,
            &children_map,
            &root_owner_map,
            &mut claimed,
        );
        let pids_a: Vec<u32> = tree_a.iter().map(|e| e.pid).collect();
        assert_eq!(pids_a, vec![100, 101, 102]);

        let owner_b = OwnerId::Session("sess_b".to_owned());
        let tree_b = collect_owner_process_tree(
            &owner_b,
            &owner_roots_for(&root_owner_map, &owner_b),
            &processes,
            &children_map,
            &root_owner_map,
            &mut claimed,
        );
        let pids_b: Vec<u32> = tree_b.iter().map(|e| e.pid).collect();
        assert_eq!(pids_b, vec![200, 201]);
    }

    #[test]
    fn post_orderサブツリー収集が葉から根の順で返却する() {
        let mut meta = HashMap::new();
        meta.insert(
            5000,
            ProcessMeta {
                ppid: Some(1000),
                start_time_secs: 100,
            },
        );
        meta.insert(
            5001,
            ProcessMeta {
                ppid: Some(5000),
                start_time_secs: 101,
            },
        );
        meta.insert(
            5002,
            ProcessMeta {
                ppid: Some(5001),
                start_time_secs: 102,
            },
        );
        let children_map = build_children_map_from_meta(&meta);
        let owner = OwnerId::Session("sess_1".to_owned());
        let mut root_owner_map = BTreeMap::new();
        root_owner_map.insert(5000, owner.clone());

        let daemon_ancestors = HashSet::from([500]);
        let targets = collect_post_order_subtree(
            5001,
            &owner,
            &meta,
            &children_map,
            &root_owner_map,
            1000,
            &daemon_ancestors,
        );
        assert_eq!(targets, vec![(5002, 102), (5001, 101)]);
    }

    #[test]
    fn デーモン祖先収集が親チェーンを辿り循環と0を安全に打ち切る() {
        let mut meta = HashMap::new();
        meta.insert(
            1,
            ProcessMeta {
                ppid: None,
                start_time_secs: 1,
            },
        );
        meta.insert(
            10,
            ProcessMeta {
                ppid: Some(1),
                start_time_secs: 10,
            },
        );
        meta.insert(
            100,
            ProcessMeta {
                ppid: Some(10),
                start_time_secs: 20,
            },
        );
        meta.insert(
            1000,
            ProcessMeta {
                ppid: Some(100),
                start_time_secs: 30,
            },
        );

        let ancestors = collect_daemon_ancestors(1000, &meta);
        assert_eq!(ancestors, HashSet::from([1, 10, 100]));
        assert!(!ancestors.contains(&1000));
        assert!(!ancestors.contains(&0));

        // 循環参照のあるメタデータでも無限ループせずに終了すること
        let mut cyclic = HashMap::new();
        cyclic.insert(
            200,
            ProcessMeta {
                ppid: Some(201),
                start_time_secs: 10,
            },
        );
        cyclic.insert(
            201,
            ProcessMeta {
                ppid: Some(200),
                start_time_secs: 10,
            },
        );
        let cyclic_ancestors = collect_daemon_ancestors(200, &cyclic);
        assert_eq!(cyclic_ancestors, HashSet::from([201]));
    }

    #[tokio::test]
    async fn 遅延初期化と短ttl自動解放が機能する() {
        let monitor = ResourceMonitor::with_idle_ttl(Duration::from_millis(120));
        assert!(!monitor.is_initialized().await);

        let snap = monitor
            .capture_raw_snapshot()
            .await
            .expect("capture raw snapshot");
        assert!(snap.logical_cpu_count >= 1);
        assert!(monitor.is_initialized().await);

        let deadline = Instant::now() + Duration::from_millis(2_000);
        while monitor.is_initialized().await {
            assert!(
                Instant::now() < deadline,
                "resource monitor was not evicted within 2000ms after idle TTL"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!monitor.is_initialized().await);
    }

    #[test]
    fn worker身元照合はpid再利用による起動時刻や引数の不一致を拒否する() {
        let worker_dir = Path::new("/var/tmp/nexum/workers/wrk_target");
        let matching_cmd = vec![
            OsString::from("nexumd"),
            OsString::from("worker"),
            OsString::from("--worker-dir"),
            OsString::from("/var/tmp/nexum/workers/wrk_target"),
        ];
        let other_cmd = vec![
            OsString::from("unrelated-service"),
            OsString::from("--config"),
            OsString::from("/etc/other.conf"),
        ];

        // 起動時刻（許容誤差内）かつ引数一致 → 一致
        assert!(worker_identity_matches(
            1_700_000_001,
            &matching_cmd,
            Some(1_700_000_000_000),
            Some(worker_dir),
        ));

        // PID 再利用で別時刻に起動されたプロセス → 不一致
        assert!(!worker_identity_matches(
            1_700_000_100,
            &matching_cmd,
            Some(1_700_000_000_000),
            Some(worker_dir),
        ));

        // 時刻が近くても別コマンド（worker_dir 不一致）→ 不一致
        assert!(!worker_identity_matches(
            1_700_000_000,
            &other_cmd,
            Some(1_700_000_000_000),
            Some(worker_dir),
        ));

        // worker.json 欠損時（started_at_ms なし）でも worker_dir 引数が一致すれば一致、別コマンドは不一致
        assert!(worker_identity_matches(
            1_700_000_000,
            &matching_cmd,
            None,
            Some(worker_dir),
        ));
        assert!(!worker_identity_matches(
            1_700_000_000,
            &other_cmd,
            None,
            Some(worker_dir),
        ));

        // 身元情報が一切ない場合は誤殺防止のため不一致
        assert!(!worker_identity_matches(
            1_700_000_000,
            &matching_cmd,
            None,
            None,
        ));
    }
}

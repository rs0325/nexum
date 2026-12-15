//! 軸 7: 異種ドライバー混在ステージ DAG オーケストレータ（`WorkflowCoordinator`）および
//! `subagent_spawn` 用 `SubagentSpawner` 実装。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use nexum_contracts::{
    AttentionItem, AttentionKind, AttentionOption, AttentionOptionTone, AttentionStatus,
    DaemonEvent, ErrorCode, ExecutionTarget, NormalizedAgentEvent, SessionStatus, SessionSummary,
    StageWorktreePolicy, TurnStopReason, WorkflowAxisConfig, WorkflowEdge, WorkflowEdgeKind,
    WorkflowRunDetail, WorkflowRunStatus, WorkflowStageKind, WorkflowStageRunStatus,
    WorkflowStageRunSummary, WorkflowStageSpec,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::security::validate_git_branch_name;
use nexum_drivers::worktree::GitWorktreeManager;
use nexum_harness::config::HarnessRepository;
use nexum_harness::dag::{
    BUILTIN_HARNESS_DRIVER_ID, DagPlan, DagScheduler, render_stage_prompt_template,
};
use nexum_harness::ports::{
    HarnessError, SubagentSpawnRequest, SubagentSpawnResult, SubagentSpawner,
};
use nexum_storage::{SqliteStorage, WorkflowStageStatusUpdate};
use tokio::sync::{Mutex, broadcast, oneshot, watch};
use tokio::task::JoinSet;

use crate::drivers::DriverRegistry;
use crate::events::EventBus;
use crate::orchestrator::{OrchestratorError, SessionOrchestrator};

const MAX_SUBAGENT_DEPTH: usize = 4;
const AGENT_STAGE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkflowStopSignal {
    Running,
    Cancel,
    PreserveDetach,
}

/// ワークフロー実行・キャンセル・`human_gate` 解決を統括するコーディネータ。
#[derive(Clone)]
pub struct WorkflowCoordinator {
    storage: SqliteStorage,
    events: EventBus,
    drivers: DriverRegistry,
    orchestrator: SessionOrchestrator,
    worktrees: GitWorktreeManager,
    worktrees_root: PathBuf,
    active_runs: Arc<Mutex<HashMap<String, watch::Sender<WorkflowStopSignal>>>>,
    run_handles: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    gate_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
}

impl WorkflowCoordinator {
    /// 新しい `WorkflowCoordinator` を生成する。
    pub fn new(
        storage: SqliteStorage,
        events: EventBus,
        drivers: DriverRegistry,
        orchestrator: SessionOrchestrator,
        worktrees: GitWorktreeManager,
        worktrees_root: PathBuf,
    ) -> Self {
        Self {
            storage,
            events,
            drivers,
            orchestrator,
            worktrees,
            worktrees_root,
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            run_handles: Arc::new(Mutex::new(HashMap::new())),
            gate_waiters: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 指定ハーネスの `[workflow]` 定義から新規ワークフロー実行を開始する。
    ///
    /// 開始直後に全ステージに対応する `sessions` レコードおよび `workflow_edges`
    /// (`StageDependency`) を一括先行生成して永続化・配信するため、`canvas.get_graph` と
    /// M2 の `blocked_downstream_count` が開始時点から完全連動する。
    pub async fn start_workflow(
        &self,
        workspace_id: &str,
        harness_name: &str,
        goal_prompt: &str,
    ) -> Result<WorkflowRunDetail, OrchestratorError> {
        if goal_prompt.trim().is_empty() {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "goal_prompt must not be empty",
            ));
        }

        let workspace = self
            .storage
            .get_workspace(workspace_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("workspace not found: {workspace_id}"),
                )
            })?;

        let ws_root = PathBuf::from(&workspace.root_path);
        let loaded = HarnessRepository::new(Some(ws_root.clone()))
            .get(harness_name)
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        let workflow_cfg = loaded.config.workflow.clone().ok_or_else(|| {
            OrchestratorError::new(
                ErrorCode::InvalidWorkflowDag,
                format!("harness '{harness_name}' does not define a [workflow] section"),
            )
        })?;

        let plan = DagPlan::validate(&workflow_cfg)
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        // 全 Agent ステージのドライバー登録を事前検証する
        for stage in &plan.stages {
            if stage.kind == WorkflowStageKind::Agent {
                let driver_id = stage.driver_id.as_deref().unwrap_or("");
                if !self.drivers.contains(driver_id) {
                    return Err(OrchestratorError::new(
                        ErrorCode::DriverUnavailable,
                        format!(
                            "stage '{}' references unavailable driver '{}'",
                            stage.id, driver_id
                        ),
                    ));
                }
            }
        }

        let dag_snapshot_json = serde_json::to_string(&workflow_cfg).map_err(|err| {
            OrchestratorError::new(
                ErrorCode::InternalError,
                format!("failed to serialize workflow DAG snapshot: {err}"),
            )
        })?;

        let now = unix_time_ms();
        let workflow_run_id = new_id("wfr");
        let run_short: String = workflow_run_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        // 0. 分離 worktree が 1 つでもあれば Git リポジトリと生成ブランチ名を事前検証し、
        //    全分離 worktree を DB 書込より先に一括作成する（失敗時は全作成済み worktree をロールバック）。
        let mut isolated_branches: Vec<(String, String)> = Vec::new();
        for stage in &plan.stages {
            if let (WorkflowStageKind::Agent, StageWorktreePolicy::Isolated { branch_prefix }) =
                (&stage.kind, &stage.worktree)
            {
                let prefix = branch_prefix.as_deref().unwrap_or("wf");
                let branch = format!("{prefix}-{run_short}-{}", stage.id);
                validate_git_branch_name(&branch).map_err(|err| {
                    OrchestratorError::new(ErrorCode::InvalidWorkflowDag, err.to_string())
                })?;
                isolated_branches.push((stage.id.clone(), branch));
            }
        }

        let mut stage_worktree_paths: HashMap<String, String> =
            HashMap::with_capacity(isolated_branches.len());
        let mut created_worktrees: Vec<String> = Vec::with_capacity(isolated_branches.len());

        if !isolated_branches.is_empty() {
            let is_git = self
                .worktrees
                .is_git_repository(&ws_root)
                .await
                .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
            if !is_git {
                return Err(OrchestratorError::new(
                    ErrorCode::GitOperationFailed,
                    format!(
                        "workspace '{}' is not a git repository; isolated worktree stages require git",
                        workspace.workspace_id
                    ),
                ));
            }

            for (stage_id, branch) in &isolated_branches {
                match self
                    .worktrees
                    .create_worktree(
                        &ws_root,
                        &self.worktrees_root,
                        workspace_id,
                        branch,
                        None,
                        true,
                    )
                    .await
                {
                    Ok(wt) => {
                        created_worktrees.push(wt.path.clone());
                        stage_worktree_paths.insert(stage_id.clone(), wt.path);
                    }
                    Err(err) => {
                        self.rollback_worktrees(&ws_root, workspace_id, &created_worktrees)
                            .await;
                        return Err(OrchestratorError::new(err.error_code(), err.to_string()));
                    }
                }
            }
        }

        // 1. 全ステージのセッション・エッジ・workflow_runs を永続化（失敗時は先行作成 worktree をロールバック）
        struct PersistedWorkflowInit {
            run: WorkflowRunDetail,
            sessions: Vec<SessionSummary>,
            stage_session_ids: HashMap<String, String>,
        }

        let persist_result: Result<PersistedWorkflowInit, OrchestratorError> = async {
            let mut stage_session_ids: HashMap<String, String> =
                HashMap::with_capacity(plan.stages.len());
            let mut stage_summaries: Vec<WorkflowStageRunSummary> =
                Vec::with_capacity(plan.stages.len());
            let mut created_sessions: Vec<SessionSummary> = Vec::with_capacity(plan.stages.len());

            for stage in &plan.stages {
                let session_id = new_id("ses");
                let driver_id = match stage.kind {
                    WorkflowStageKind::Agent => stage
                        .driver_id
                        .clone()
                        .unwrap_or_else(|| BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                    WorkflowStageKind::HumanGate => "human_gate".to_owned(),
                };

                let stage_harness_name = if stage.kind == WorkflowStageKind::Agent
                    && driver_id == BUILTIN_HARNESS_DRIVER_ID
                {
                    Some(
                        stage
                            .harness_name
                            .clone()
                            .unwrap_or_else(|| harness_name.to_owned()),
                    )
                } else {
                    None
                };

                let stage_role = if stage.kind == WorkflowStageKind::Agent
                    && driver_id == BUILTIN_HARNESS_DRIVER_ID
                {
                    stage.role.clone()
                } else {
                    None
                };

                let worktree_path = stage_worktree_paths.get(&stage.id).cloned();
                let working_dir = worktree_path
                    .clone()
                    .unwrap_or_else(|| workspace.root_path.clone());

                let display_name = if stage.display_name.trim().is_empty() {
                    stage.id.clone()
                } else {
                    stage.display_name.clone()
                };

                let target = ExecutionTarget::Local {
                    working_dir: working_dir.clone(),
                };

                let session_summary = SessionSummary {
                    session_id: session_id.clone(),
                    workspace_id: workspace.workspace_id.clone(),
                    driver_id: driver_id.clone(),
                    external_session_id: None,
                    parent_session_id: None,
                    title: display_name.clone(),
                    status: SessionStatus::Idle,
                    target: target.clone(),
                    worktree_path: worktree_path.clone(),
                    model_override: None,
                    reasoning_effort: None,
                    permission_mode: None,
                    project_id: None,
                    sort_order: 0,
                    project_sort_order: 0,
                    completed_at_ms: None,
                    last_turn_started_at_ms: None,
                    last_output_at_ms: None,
                    harness_name: stage_harness_name.clone(),
                    harness_role: stage_role.clone(),
                    workflow_run_id: Some(workflow_run_id.clone()),
                    workflow_stage_id: Some(stage.id.clone()),
                    last_error: None,
                    created_at_ms: now,
                    updated_at_ms: now,
                };

                let persisted_session = self
                    .storage
                    .create_session(&session_summary, &target, None, None)
                    .await
                    .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

                created_sessions.push(persisted_session);
                stage_session_ids.insert(stage.id.clone(), session_id.clone());

                stage_summaries.push(WorkflowStageRunSummary {
                    stage_id: stage.id.clone(),
                    display_name,
                    stage_kind: stage.kind,
                    driver_id,
                    harness_name: stage_harness_name,
                    role: stage_role,
                    status: WorkflowStageRunStatus::Pending,
                    depends_on: stage.depends_on.clone(),
                    session_id: Some(session_id),
                    worktree_path,
                    active_attention_id: None,
                    output_summary: None,
                    last_error: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                    updated_at_ms: now,
                });
            }

            // 2. 全ステージ間の StageDependency エッジを一括先行登録する
            for stage in &plan.stages {
                let Some(target_sid) = stage_session_ids.get(&stage.id) else {
                    continue;
                };
                for dep_id in &stage.depends_on {
                    let Some(source_sid) = stage_session_ids.get(dep_id) else {
                        continue;
                    };
                    let edge = WorkflowEdge {
                        edge_id: new_id("edge"),
                        workspace_id: workspace.workspace_id.clone(),
                        source_node_id: source_sid.clone(),
                        target_node_id: target_sid.clone(),
                        kind: WorkflowEdgeKind::StageDependency,
                        label: Some(format!("{dep_id} -> {}", stage.id)),
                        created_at_ms: now,
                    };
                    self.storage
                        .upsert_workflow_edge(&edge, Some(source_sid), Some(target_sid))
                        .await
                        .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
                }
            }

            // 3. workflow_runs + 全 workflow_stage_runs を単一トランザクションで原子永続化
            let initial_run = WorkflowRunDetail {
                workflow_run_id: workflow_run_id.clone(),
                workspace_id: workspace.workspace_id.clone(),
                harness_name: harness_name.to_owned(),
                workflow_id: plan.workflow_id.clone(),
                display_name: plan.display_name.clone(),
                goal_prompt: goal_prompt.to_owned(),
                status: WorkflowRunStatus::Running,
                last_error: None,
                stages: stage_summaries,
                created_at_ms: now,
                updated_at_ms: now,
                finished_at_ms: None,
            };

            let persisted_run = self
                .storage
                .create_workflow_run_with_stages(&initial_run, &dag_snapshot_json)
                .await
                .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

            Ok(PersistedWorkflowInit {
                run: persisted_run,
                sessions: created_sessions,
                stage_session_ids,
            })
        }
        .await;

        let PersistedWorkflowInit {
            run: persisted_run,
            sessions: created_sessions,
            stage_session_ids,
        } = match persist_result {
            Ok(ok) => ok,
            Err(err) => {
                self.rollback_worktrees(&ws_root, workspace_id, &created_worktrees)
                    .await;
                return Err(err);
            }
        };

        // 4. セッション生成とワークフロー開始イベントを配信
        for session in created_sessions {
            let sid = session.session_id.clone();
            let _ = self
                .events
                .publish_daemon_event(
                    Some(&sid),
                    DaemonEvent::SessionUpdated {
                        session: Box::new(session),
                    },
                )
                .await;
        }
        let _ = self
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::WorkflowRunUpdated {
                    run: Box::new(persisted_run.clone()),
                },
            )
            .await;

        // 5. バックグラウンド DAG 実行タスクを起動
        let (cancel_tx, cancel_rx) = watch::channel(WorkflowStopSignal::Running);
        {
            let mut active = self.active_runs.lock().await;
            active.insert(workflow_run_id.clone(), cancel_tx);
        }

        let coordinator = self.clone();
        let goal_owned = goal_prompt.to_owned();
        let ws_id = workspace.workspace_id.clone();
        let run_id_for_map = workflow_run_id.clone();
        let handle = tokio::spawn(async move {
            coordinator
                .run_workflow_loop_with_state(
                    workflow_run_id,
                    ws_id,
                    goal_owned,
                    DagScheduler::new(plan),
                    stage_session_ids,
                    Vec::new(),
                    Vec::new(),
                    cancel_rx,
                )
                .await;
        });
        self.run_handles.lock().await.insert(run_id_for_map, handle);

        Ok(persisted_run)
    }

    /// 実行中またはゲート待ちのワークフローをキャンセルする。
    pub async fn cancel_workflow(
        &self,
        workflow_run_id: &str,
    ) -> Result<(bool, WorkflowRunDetail), OrchestratorError> {
        let existing = self
            .storage
            .get_workflow_run_detail(workflow_run_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("workflow run not found: {workflow_run_id}"),
                )
            })?;

        if matches!(
            existing.status,
            WorkflowRunStatus::Completed | WorkflowRunStatus::Failed | WorkflowRunStatus::Cancelled
        ) {
            return Ok((false, existing));
        }

        if let Some(cancel_tx) = self.active_runs.lock().await.get(workflow_run_id).cloned() {
            let _ = cancel_tx.send(WorkflowStopSignal::Cancel);
        }

        let now = unix_time_ms();
        for stage in &existing.stages {
            if let Some(att_id) = stage.active_attention_id.as_deref() {
                self.notify_gate_decision(att_id, false).await;
            }
            if matches!(
                stage.status,
                WorkflowStageRunStatus::Pending
                    | WorkflowStageRunStatus::Running
                    | WorkflowStageRunStatus::WaitingGate
            ) {
                if stage.status == WorkflowStageRunStatus::Running
                    && let Some(sid) = stage.session_id.as_deref()
                {
                    let _ = self.orchestrator.stop_session(sid).await;
                }
                if let Some(sid) = stage.session_id.as_deref() {
                    self.orchestrator
                        .expire_session_attentions(sid, "workflow cancelled")
                        .await;
                }
                let _ = self
                    .storage
                    .update_workflow_stage_status(
                        workflow_run_id,
                        &stage.stage_id,
                        WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Cancelled, now)
                            .with_active_attention_id(None)
                            .with_finished_at_ms(Some(now)),
                    )
                    .await;
            }
        }

        let _ = self
            .storage
            .update_workflow_run_status(
                workflow_run_id,
                WorkflowRunStatus::Cancelled,
                Some("workflow cancelled"),
                now,
                Some(now),
            )
            .await;

        let updated = self
            .storage
            .get_workflow_run_detail(workflow_run_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .unwrap_or(existing);

        let _ = self
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::WorkflowRunUpdated {
                    run: Box::new(updated.clone()),
                },
            )
            .await;

        Ok((true, updated))
    }

    /// `attention.resolve` / `attention.dismiss` 完了時に `human_gate` 待機タスクへ通知する。
    pub async fn notify_gate_decision(&self, attention_id: &str, approved: bool) {
        let waiter = {
            let mut guard = self.gate_waiters.lock().await;
            guard.remove(attention_id)
        };
        if let Some(tx) = waiter {
            let _ = tx.send(approved);
        }
    }

    /// 指定ワークスペースにアクティブなワークフロー実行（`running` / `waiting_gate` 等）が存在するか判定する。
    pub async fn has_active_workflow_in_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<bool, OrchestratorError> {
        let runs = self
            .storage
            .list_workflow_runs(workspace_id, 0)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        Ok(runs
            .iter()
            .any(|run| !is_terminal_workflow_status(run.status)))
    }

    async fn rollback_worktrees(
        &self,
        ws_root: &Path,
        workspace_id: &str,
        created_worktrees: &[String],
    ) {
        for wt_path in created_worktrees.iter().rev() {
            let _ = self
                .worktrees
                .remove_worktree(
                    ws_root,
                    &self.worktrees_root,
                    workspace_id,
                    Path::new(wt_path),
                    true,
                )
                .await;
        }
    }

    async fn abort_active_stages(
        &self,
        join_set: &mut JoinSet<StageOutcome>,
        running_stages: &mut HashMap<String, String>,
        active_gate_attentions: &mut HashMap<String, String>,
        stage_session_ids: &HashMap<String, String>,
        reason: &str,
    ) {
        join_set.abort_all();

        let running_sids: Vec<String> = running_stages.drain().map(|(_, sid)| sid).collect();
        for sid in running_sids {
            let _ = self.orchestrator.stop_session(&sid).await;
        }

        for sid in stage_session_ids.values() {
            self.orchestrator
                .expire_session_attentions(sid, reason)
                .await;
        }

        let gate_att_ids: Vec<String> = active_gate_attentions
            .drain()
            .map(|(_, att_id)| att_id)
            .collect();
        if !gate_att_ids.is_empty() {
            let mut waiters = self.gate_waiters.lock().await;
            for att_id in gate_att_ids {
                waiters.remove(&att_id);
            }
        }
    }

    /// デーモンシャットダウン（`TerminateWorkers`）時に全アクティブワークフローへキャンセル信号を送る。
    pub async fn shutdown_all(&self) {
        let senders: Vec<watch::Sender<WorkflowStopSignal>> = {
            let mut guard = self.active_runs.lock().await;
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(WorkflowStopSignal::Cancel);
        }
        self.gate_waiters.lock().await.clear();

        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = self.run_handles.lock().await;
            guard.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
    }

    /// `preserve_workers: true` 終了時: 実行中ワークフローの `StopSessionOnDrop` を武装解除した上で
    /// 監視タスクのみをクリーン停止し、DB 状態・ステージセッション・保留ゲート注意項目をそのまま維持する。
    pub async fn detach_all_for_preserve_shutdown(&self) {
        let senders: Vec<watch::Sender<WorkflowStopSignal>> = {
            let mut guard = self.active_runs.lock().await;
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(WorkflowStopSignal::PreserveDetach);
        }
        self.gate_waiters.lock().await.clear();

        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = self.run_handles.lock().await;
            guard.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
    }

    /// 起動フェーズ②: `running` / `waiting_gate` のワークフローを走査し、
    /// 再アタッチ済みワーカーおよび不在中完走ステージを踏まえて DAG 実行を無停止再開する。
    ///
    /// 起動時 `Expired` 化から保護すべき `human_gate` の `attention_id` 集合を返す。
    pub async fn resume_or_recover_on_startup(
        &self,
        reattached_session_ids: &HashSet<String>,
    ) -> Result<HashSet<String>, OrchestratorError> {
        let mut protected_gate_attention_ids = HashSet::new();
        let workspaces = self
            .storage
            .list_workspaces()
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        let now = unix_time_ms();
        for ws in workspaces {
            let runs = self
                .storage
                .list_workflow_runs(&ws.workspace_id, 500)
                .await
                .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

            for run in runs {
                if !matches!(
                    run.status,
                    WorkflowRunStatus::Running | WorkflowRunStatus::WaitingGate
                ) {
                    continue;
                }

                let plan = match reconstruct_dag_plan(&ws.root_path, &run) {
                    Ok(plan) => plan,
                    Err(err_msg) => {
                        self.fail_unresumable_workflow(&run, now, &err_msg).await;
                        continue;
                    }
                };

                let mut scheduler = DagScheduler::new(plan);
                let mut stage_session_ids: HashMap<String, String> = HashMap::new();
                let mut resumed_agent_stages: Vec<(String, String)> = Vec::new();
                let mut resumed_gate_stages: Vec<(String, String)> = Vec::new();

                for stage in &run.stages {
                    if let Some(sid) = stage.session_id.as_ref() {
                        stage_session_ids.insert(stage.stage_id.clone(), sid.clone());
                    }
                    match stage.status {
                        WorkflowStageRunStatus::Completed => {
                            let summary = stage.output_summary.clone().unwrap_or_default();
                            let _ = scheduler.mark_completed(&stage.stage_id, summary);
                        }
                        WorkflowStageRunStatus::Failed => {
                            let err = stage
                                .last_error
                                .clone()
                                .unwrap_or_else(|| "stage failed".to_owned());
                            let _ = scheduler.mark_failed(&stage.stage_id, err);
                        }
                        WorkflowStageRunStatus::Cancelled | WorkflowStageRunStatus::Skipped => {
                            let _ = scheduler.mark_gate_resolved(&stage.stage_id, false);
                        }
                        WorkflowStageRunStatus::Pending => {}
                        WorkflowStageRunStatus::Running => {
                            let Some(sid) = stage.session_id.as_deref() else {
                                let err_msg =
                                    "daemon restarted during stage execution (missing session_id)"
                                        .to_owned();
                                let _ = scheduler.mark_failed(&stage.stage_id, err_msg.clone());
                                let _ = self
                                    .storage
                                    .update_workflow_stage_status(
                                        &run.workflow_run_id,
                                        &stage.stage_id,
                                        WorkflowStageStatusUpdate::new(
                                            WorkflowStageRunStatus::Failed,
                                            now,
                                        )
                                        .with_last_error(Some(&err_msg))
                                        .with_finished_at_ms(Some(now)),
                                    )
                                    .await;
                                continue;
                            };

                            // ケース B: 単調遷移（Running -> TurnFinished 永続化 -> Idle/Error）に基づき、
                            // 先に再アタッチ済みかつ DB 上で Running なら継続観測へ回す（observe_reattached_agent_stage が
                            // EventBus 先行購読 + DB 再確認で直後完走も漏らさず拾う）。
                            let is_running_in_db = self
                                .storage
                                .get_session(sid)
                                .await
                                .ok()
                                .flatten()
                                .is_some_and(|s| s.status == SessionStatus::Running);
                            if reattached_session_ids.contains(sid) && is_running_in_db {
                                let _ = scheduler.mark_running(&stage.stage_id);
                                resumed_agent_stages.push((stage.stage_id.clone(), sid.to_owned()));
                                continue;
                            }

                            // ケース A: 不在中のイベントリプレイまたは直前完走で既に TurnFinished 済みか確認する。
                            if let Some(finished_res) =
                                check_stage_finished_in_storage(&self.storage, sid).await
                            {
                                match finished_res {
                                    Ok(output) => {
                                        let _ = scheduler
                                            .mark_completed(&stage.stage_id, output.clone());
                                        let _ = self
                                            .storage
                                            .update_workflow_stage_status(
                                                &run.workflow_run_id,
                                                &stage.stage_id,
                                                WorkflowStageStatusUpdate::new(
                                                    WorkflowStageRunStatus::Completed,
                                                    now,
                                                )
                                                .with_output_summary(Some(&output))
                                                .with_finished_at_ms(Some(now)),
                                            )
                                            .await;
                                    }
                                    Err(err_msg) => {
                                        let _ =
                                            scheduler.mark_failed(&stage.stage_id, err_msg.clone());
                                        let _ = self
                                            .storage
                                            .update_workflow_stage_status(
                                                &run.workflow_run_id,
                                                &stage.stage_id,
                                                WorkflowStageStatusUpdate::new(
                                                    WorkflowStageRunStatus::Failed,
                                                    now,
                                                )
                                                .with_last_error(Some(&err_msg))
                                                .with_finished_at_ms(Some(now)),
                                            )
                                            .await;
                                    }
                                }
                                continue;
                            }

                            // ケース C: ワーカー消滅済み・TurnFinished なしの真の孤児クラッシュ。
                            let err_msg =
                                "daemon restarted during stage execution (worker unreachable)"
                                    .to_owned();
                            let _ = scheduler.mark_failed(&stage.stage_id, err_msg.clone());
                            let _ = self
                                .storage
                                .update_workflow_stage_status(
                                    &run.workflow_run_id,
                                    &stage.stage_id,
                                    WorkflowStageStatusUpdate::new(
                                        WorkflowStageRunStatus::Failed,
                                        now,
                                    )
                                    .with_last_error(Some(&err_msg))
                                    .with_finished_at_ms(Some(now)),
                                )
                                .await;
                        }
                        WorkflowStageRunStatus::WaitingGate => {
                            let pending_att = match stage.active_attention_id.as_deref() {
                                Some(att_id) => self
                                    .storage
                                    .get_attention_item(att_id)
                                    .await
                                    .ok()
                                    .flatten()
                                    .filter(|item| item.status == AttentionStatus::Pending),
                                None => None,
                            };

                            if let Some(att) = pending_att {
                                protected_gate_attention_ids.insert(att.attention_id.clone());
                                let _ = scheduler.mark_waiting_gate(&stage.stage_id);
                                resumed_gate_stages
                                    .push((stage.stage_id.clone(), att.attention_id));
                            } else {
                                let err_msg =
                                    "daemon restarted while human_gate attention was unavailable"
                                        .to_owned();
                                let _ = scheduler.mark_failed(&stage.stage_id, err_msg.clone());
                                let _ = self
                                    .storage
                                    .update_workflow_stage_status(
                                        &run.workflow_run_id,
                                        &stage.stage_id,
                                        WorkflowStageStatusUpdate::new(
                                            WorkflowStageRunStatus::Failed,
                                            now,
                                        )
                                        .with_active_attention_id(None)
                                        .with_last_error(Some(&err_msg))
                                        .with_finished_at_ms(Some(now)),
                                    )
                                    .await;
                            }
                        }
                    }
                }

                self.sync_skipped_and_cancelled_stages(&run.workflow_run_id, &scheduler, now)
                    .await;

                let wf_status = scheduler.workflow_status();
                if is_terminal_workflow_status(wf_status)
                    && resumed_agent_stages.is_empty()
                    && resumed_gate_stages.is_empty()
                {
                    let last_error = match wf_status {
                        WorkflowRunStatus::Failed => scheduler
                            .stage_errors()
                            .values()
                            .next()
                            .cloned()
                            .or_else(|| Some("workflow failed".to_owned())),
                        WorkflowRunStatus::Cancelled => Some("workflow cancelled".to_owned()),
                        _ => None,
                    };
                    let _ = self
                        .storage
                        .update_workflow_run_status(
                            &run.workflow_run_id,
                            wf_status,
                            last_error.as_deref(),
                            now,
                            Some(now),
                        )
                        .await;
                    self.emit_workflow_updated(&run.workflow_run_id).await;
                    continue;
                }

                // 継続可能なワークフローのバックグラウンド監視タスクを再起動する。
                let (cancel_tx, cancel_rx) = watch::channel(WorkflowStopSignal::Running);
                self.active_runs
                    .lock()
                    .await
                    .insert(run.workflow_run_id.clone(), cancel_tx);

                let coordinator = self.clone();
                let run_id = run.workflow_run_id.clone();
                let run_id_for_map = run.workflow_run_id.clone();
                let ws_id = run.workspace_id.clone();
                let goal_prompt = run.goal_prompt.clone();
                let handle = tokio::spawn(async move {
                    coordinator
                        .run_workflow_loop_with_state(
                            run_id,
                            ws_id,
                            goal_prompt,
                            scheduler,
                            stage_session_ids,
                            resumed_agent_stages,
                            resumed_gate_stages,
                            cancel_rx,
                        )
                        .await;
                });
                self.run_handles.lock().await.insert(run_id_for_map, handle);
            }
        }

        Ok(protected_gate_attention_ids)
    }

    async fn fail_unresumable_workflow(&self, run: &WorkflowRunDetail, now: u64, reason: &str) {
        for stage in &run.stages {
            if matches!(
                stage.status,
                WorkflowStageRunStatus::Running | WorkflowStageRunStatus::WaitingGate
            ) {
                let _ = self
                    .storage
                    .update_workflow_stage_status(
                        &run.workflow_run_id,
                        &stage.stage_id,
                        WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Failed, now)
                            .with_active_attention_id(None)
                            .with_last_error(Some(reason))
                            .with_finished_at_ms(Some(now)),
                    )
                    .await;
            } else if stage.status == WorkflowStageRunStatus::Pending {
                let _ = self
                    .storage
                    .update_workflow_stage_status(
                        &run.workflow_run_id,
                        &stage.stage_id,
                        WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Cancelled, now)
                            .with_active_attention_id(None)
                            .with_finished_at_ms(Some(now)),
                    )
                    .await;
            }
        }
        let _ = self
            .storage
            .update_workflow_run_status(
                &run.workflow_run_id,
                WorkflowRunStatus::Failed,
                Some(reason),
                now,
                Some(now),
            )
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_workflow_loop_with_state(
        &self,
        workflow_run_id: String,
        workspace_id: String,
        goal_prompt: String,
        mut scheduler: DagScheduler,
        stage_session_ids: HashMap<String, String>,
        resumed_agent_stages: Vec<(String, String)>,
        resumed_gate_stages: Vec<(String, String)>,
        mut cancel_rx: watch::Receiver<WorkflowStopSignal>,
    ) {
        let mut join_set: JoinSet<StageOutcome> = JoinSet::new();
        let mut running_stages: HashMap<String, String> = HashMap::new();
        let mut active_gate_attentions: HashMap<String, String> = HashMap::new();
        let preserve_detach = Arc::new(AtomicBool::new(false));

        // 再アタッチ済みの稼働中 Agent ステージを再観測接続する。
        for (stage_id, session_id) in resumed_agent_stages {
            running_stages.insert(stage_id.clone(), session_id.clone());
            let storage = self.storage.clone();
            let orchestrator = self.orchestrator.clone();
            let events = self.events.clone();
            let preserve_flag = Arc::clone(&preserve_detach);
            let stage_id_owned = stage_id.clone();
            join_set.spawn(async move {
                let res = observe_reattached_agent_stage(
                    &storage,
                    &orchestrator,
                    &events,
                    &session_id,
                    preserve_flag,
                )
                .await;
                StageOutcome::AgentFinished {
                    stage_id: stage_id_owned,
                    result: res,
                }
            });
        }

        // 保留中の HumanGate ステージの oneshot 待機を再登録する。
        for (stage_id, attention_id) in resumed_gate_stages {
            let (tx, rx) = oneshot::channel::<bool>();
            {
                let mut waiters = self.gate_waiters.lock().await;
                waiters.insert(attention_id.clone(), tx);
            }
            active_gate_attentions.insert(stage_id.clone(), attention_id.clone());
            join_set.spawn(async move {
                let approved = rx.await.unwrap_or(false);
                StageOutcome::GateResolved {
                    stage_id,
                    attention_id,
                    approved,
                }
            });
        }

        'workflow: loop {
            let stop_sig = *cancel_rx.borrow();
            match stop_sig {
                WorkflowStopSignal::PreserveDetach => {
                    preserve_detach.store(true, Ordering::Release);
                    join_set.abort_all();
                    let gate_ids: Vec<String> =
                        active_gate_attentions.drain().map(|(_, id)| id).collect();
                    if !gate_ids.is_empty() {
                        let mut waiters = self.gate_waiters.lock().await;
                        for att_id in gate_ids {
                            waiters.remove(&att_id);
                        }
                    }
                    self.active_runs.lock().await.remove(&workflow_run_id);
                    return;
                }
                WorkflowStopSignal::Cancel => {
                    self.abort_active_stages(
                        &mut join_set,
                        &mut running_stages,
                        &mut active_gate_attentions,
                        &stage_session_ids,
                        "workflow cancelled",
                    )
                    .await;
                    scheduler.cancel_all();
                    let now = unix_time_ms();
                    self.sync_skipped_and_cancelled_stages(&workflow_run_id, &scheduler, now)
                        .await;
                    break 'workflow;
                }
                WorkflowStopSignal::Running => {}
            }

            // 解禁された全ステージを並列起動
            let ready_ids: Vec<String> = scheduler
                .ready_stages()
                .into_iter()
                .map(|s| s.id.clone())
                .collect();

            for stage_id in ready_ids {
                let stop_sig = *cancel_rx.borrow();
                match stop_sig {
                    WorkflowStopSignal::PreserveDetach => {
                        preserve_detach.store(true, Ordering::Release);
                        join_set.abort_all();
                        self.active_runs.lock().await.remove(&workflow_run_id);
                        return;
                    }
                    WorkflowStopSignal::Cancel => {
                        self.abort_active_stages(
                            &mut join_set,
                            &mut running_stages,
                            &mut active_gate_attentions,
                            &stage_session_ids,
                            "workflow cancelled",
                        )
                        .await;
                        scheduler.cancel_all();
                        let now = unix_time_ms();
                        self.sync_skipped_and_cancelled_stages(&workflow_run_id, &scheduler, now)
                            .await;
                        break 'workflow;
                    }
                    WorkflowStopSignal::Running => {}
                }

                let Some(stage) = scheduler.plan().stage(&stage_id).cloned() else {
                    continue;
                };
                let Some(session_id) = stage_session_ids.get(&stage_id).cloned() else {
                    continue;
                };

                let now = unix_time_ms();
                match stage.kind {
                    WorkflowStageKind::Agent => {
                        if scheduler.mark_running(&stage_id).is_err() {
                            continue;
                        }
                        running_stages.insert(stage_id.clone(), session_id.clone());
                        let _ = self
                            .storage
                            .update_workflow_stage_status(
                                &workflow_run_id,
                                &stage_id,
                                WorkflowStageStatusUpdate::new(
                                    WorkflowStageRunStatus::Running,
                                    now,
                                )
                                .with_started_at_ms(Some(now)),
                            )
                            .await;
                        self.emit_workflow_updated(&workflow_run_id).await;

                        let template = stage
                            .prompt_template
                            .as_deref()
                            .unwrap_or("{{workflow_goal}}");
                        let rendered_prompt = render_stage_prompt_template(
                            template,
                            &goal_prompt,
                            scheduler.stage_outputs(),
                        );

                        let storage = self.storage.clone();
                        let orchestrator = self.orchestrator.clone();
                        let events = self.events.clone();
                        let preserve_flag = Arc::clone(&preserve_detach);
                        let stage_id_owned = stage_id.clone();
                        join_set.spawn(async move {
                            let res = execute_agent_stage(
                                &storage,
                                &orchestrator,
                                &events,
                                &session_id,
                                rendered_prompt,
                                preserve_flag,
                            )
                            .await;
                            StageOutcome::AgentFinished {
                                stage_id: stage_id_owned,
                                result: res,
                            }
                        });
                    }
                    WorkflowStageKind::HumanGate => {
                        if scheduler.mark_waiting_gate(&stage_id).is_err() {
                            continue;
                        }
                        let attention_id = new_id("att");
                        let blocked_downstream_count = self
                            .storage
                            .count_downstream_dependents(&workspace_id, &session_id)
                            .await
                            .unwrap_or(0);

                        let gate_title = if stage.display_name.trim().is_empty() {
                            format!("Gate: {}", stage.id)
                        } else {
                            stage.display_name.clone()
                        };
                        let gate_desc = stage.gate_prompt.clone().unwrap_or_else(|| {
                            format!("Approve stage '{}' to continue workflow?", stage.id)
                        });

                        let item = AttentionItem {
                            attention_id: attention_id.clone(),
                            workspace_id: workspace_id.clone(),
                            session_id: session_id.clone(),
                            turn_id: None,
                            kind: AttentionKind::StageOrBudgetGate,
                            status: AttentionStatus::Pending,
                            title: gate_title,
                            description: Some(gate_desc),
                            payload_json: Some(
                                serde_json::json!({
                                    "workflow_run_id": workflow_run_id,
                                    "stage_id": stage_id,
                                })
                                .to_string(),
                            ),
                            options: vec![
                                AttentionOption {
                                    option_id: "approve".to_owned(),
                                    label: "Approve".to_owned(),
                                    description: Some("Proceed to downstream stages".to_owned()),
                                    tone: AttentionOptionTone::ApproveOnce,
                                },
                                AttentionOption {
                                    option_id: "deny".to_owned(),
                                    label: "Reject".to_owned(),
                                    description: Some("Cancel downstream stages".to_owned()),
                                    tone: AttentionOptionTone::Deny,
                                },
                            ],
                            blocked_downstream_count,
                            resolution_summary: None,
                            created_at_ms: now,
                            resolved_at_ms: None,
                        };

                        let created = match self.storage.create_attention_item(&item).await {
                            Ok(created) => created,
                            Err(err) => {
                                let err_msg =
                                    format!("failed to create human_gate attention item: {err}");
                                if scheduler.mark_failed(&stage_id, err_msg.clone()).is_ok() {
                                    let _ = self
                                        .storage
                                        .update_workflow_stage_status(
                                            &workflow_run_id,
                                            &stage_id,
                                            WorkflowStageStatusUpdate::new(
                                                WorkflowStageRunStatus::Failed,
                                                now,
                                            )
                                            .with_active_attention_id(None)
                                            .with_last_error(Some(&err_msg))
                                            .with_finished_at_ms(Some(now)),
                                        )
                                        .await;
                                    self.sync_skipped_and_cancelled_stages(
                                        &workflow_run_id,
                                        &scheduler,
                                        now,
                                    )
                                    .await;
                                }
                                if scheduler.plan().fail_fast {
                                    self.abort_active_stages(
                                        &mut join_set,
                                        &mut running_stages,
                                        &mut active_gate_attentions,
                                        &stage_session_ids,
                                        "workflow failed fast",
                                    )
                                    .await;
                                    break 'workflow;
                                }
                                continue;
                            }
                        };

                        let (tx, rx) = oneshot::channel::<bool>();
                        {
                            let mut waiters = self.gate_waiters.lock().await;
                            waiters.insert(attention_id.clone(), tx);
                        }
                        active_gate_attentions.insert(stage_id.clone(), attention_id.clone());

                        let _ = self
                            .events
                            .publish_daemon_event(
                                Some(&session_id),
                                DaemonEvent::AttentionCreated {
                                    item: Box::new(created),
                                },
                            )
                            .await;

                        let _ = self
                            .storage
                            .update_workflow_stage_status(
                                &workflow_run_id,
                                &stage_id,
                                WorkflowStageStatusUpdate::new(
                                    WorkflowStageRunStatus::WaitingGate,
                                    now,
                                )
                                .with_active_attention_id(Some(&attention_id))
                                .with_started_at_ms(Some(now)),
                            )
                            .await;
                        let wf_status = scheduler.workflow_status();
                        let _ = self
                            .storage
                            .update_workflow_run_status(
                                &workflow_run_id,
                                wf_status,
                                None,
                                now,
                                None,
                            )
                            .await;
                        self.emit_workflow_updated(&workflow_run_id).await;

                        let stage_id_owned = stage_id.clone();
                        let att_id_owned = attention_id.clone();
                        join_set.spawn(async move {
                            let approved = rx.await.unwrap_or(false);
                            StageOutcome::GateResolved {
                                stage_id: stage_id_owned,
                                attention_id: att_id_owned,
                                approved,
                            }
                        });
                    }
                }
            }

            if join_set.is_empty() {
                break 'workflow;
            }

            tokio::select! {
                biased;
                _ = async {
                    while *cancel_rx.borrow() == WorkflowStopSignal::Running {
                        if cancel_rx.changed().await.is_err() {
                            break;
                        }
                    }
                } => {
                    let stop_sig = *cancel_rx.borrow();
                    if stop_sig == WorkflowStopSignal::PreserveDetach {
                        preserve_detach.store(true, Ordering::Release);
                        join_set.abort_all();
                        let gate_ids: Vec<String> =
                            active_gate_attentions.drain().map(|(_, id)| id).collect();
                        if !gate_ids.is_empty() {
                            let mut waiters = self.gate_waiters.lock().await;
                            for att_id in gate_ids {
                                waiters.remove(&att_id);
                            }
                        }
                        self.active_runs.lock().await.remove(&workflow_run_id);
                        return;
                    }
                    self.abort_active_stages(
                        &mut join_set,
                        &mut running_stages,
                        &mut active_gate_attentions,
                        &stage_session_ids,
                        "workflow cancelled",
                    )
                    .await;
                    scheduler.cancel_all();
                    let now = unix_time_ms();
                    self.sync_skipped_and_cancelled_stages(&workflow_run_id, &scheduler, now)
                        .await;
                    break 'workflow;
                }
                Some(joined) = join_set.join_next() => {
                    let Ok(outcome) = joined else {
                        continue;
                    };
                    let now = unix_time_ms();
                    let mut triggered_fail_fast = false;
                    match outcome {
                        StageOutcome::AgentFinished { stage_id, result } => {
                            running_stages.remove(&stage_id);
                            match result {
                                Ok(output) => {
                                    if scheduler.mark_completed(&stage_id, output.clone()).is_ok() {
                                        let _ = self
                                            .storage
                                            .update_workflow_stage_status(
                                                &workflow_run_id,
                                                &stage_id,
                                                WorkflowStageStatusUpdate::new(
                                                    WorkflowStageRunStatus::Completed,
                                                    now,
                                                )
                                                .with_output_summary(Some(&output))
                                                .with_finished_at_ms(Some(now)),
                                            )
                                            .await;
                                    }
                                }
                                Err(err_msg) => {
                                    if scheduler.mark_failed(&stage_id, err_msg.clone()).is_ok() {
                                        let _ = self
                                            .storage
                                            .update_workflow_stage_status(
                                                &workflow_run_id,
                                                &stage_id,
                                                WorkflowStageStatusUpdate::new(
                                                    WorkflowStageRunStatus::Failed,
                                                    now,
                                                )
                                                .with_last_error(Some(&err_msg))
                                                .with_finished_at_ms(Some(now)),
                                            )
                                            .await;
                                        self.sync_skipped_and_cancelled_stages(
                                            &workflow_run_id,
                                            &scheduler,
                                            now,
                                        )
                                        .await;
                                        if scheduler.plan().fail_fast {
                                            triggered_fail_fast = true;
                                        }
                                    }
                                }
                            }
                        }
                        StageOutcome::GateResolved {
                            stage_id,
                            attention_id,
                            approved,
                        } => {
                            active_gate_attentions.remove(&stage_id);
                            self.gate_waiters.lock().await.remove(&attention_id);
                            if scheduler.mark_gate_resolved(&stage_id, approved).is_ok() {
                                let stage_status = if approved {
                                    WorkflowStageRunStatus::Completed
                                } else {
                                    WorkflowStageRunStatus::Cancelled
                                };
                                let summary = if approved { "approved" } else { "rejected" };
                                let _ = self
                                    .storage
                                    .update_workflow_stage_status(
                                        &workflow_run_id,
                                        &stage_id,
                                        WorkflowStageStatusUpdate::new(stage_status, now)
                                            .with_active_attention_id(None)
                                            .with_output_summary(Some(summary))
                                            .with_finished_at_ms(Some(now)),
                                    )
                                    .await;
                                if !approved {
                                    self.sync_skipped_and_cancelled_stages(
                                        &workflow_run_id,
                                        &scheduler,
                                        now,
                                    )
                                    .await;
                                }
                            }
                        }
                    }

                    if triggered_fail_fast {
                        self.abort_active_stages(
                            &mut join_set,
                            &mut running_stages,
                            &mut active_gate_attentions,
                            &stage_session_ids,
                            "workflow failed fast",
                        )
                        .await;
                        self.sync_skipped_and_cancelled_stages(&workflow_run_id, &scheduler, now)
                            .await;
                        break 'workflow;
                    }

                    let wf_status = scheduler.workflow_status();
                    if !is_terminal_workflow_status(wf_status) {
                        let _ = self
                            .storage
                            .update_workflow_run_status(
                                &workflow_run_id,
                                wf_status,
                                None,
                                now,
                                None,
                            )
                            .await;
                        self.emit_workflow_updated(&workflow_run_id).await;
                    }
                }
            }
        }

        // キャンセル信号が立っていた場合は終端の Completed 上書きを絶対に防止する
        let final_now = unix_time_ms();
        let final_stop_sig = *cancel_rx.borrow();
        if final_stop_sig == WorkflowStopSignal::Cancel {
            scheduler.cancel_all();
            self.sync_skipped_and_cancelled_stages(&workflow_run_id, &scheduler, final_now)
                .await;
        }

        // 最終ステータスを確定して 1 回のみ配信し、アクティブマップから除去
        let final_status = scheduler.workflow_status();
        let last_error = match final_status {
            WorkflowRunStatus::Failed => scheduler
                .stage_errors()
                .values()
                .next()
                .cloned()
                .or_else(|| Some("workflow failed".to_owned())),
            WorkflowRunStatus::Cancelled => Some("workflow cancelled".to_owned()),
            _ => None,
        };
        let _ = self
            .storage
            .update_workflow_run_status(
                &workflow_run_id,
                final_status,
                last_error.as_deref(),
                final_now,
                Some(final_now),
            )
            .await;
        self.emit_workflow_updated(&workflow_run_id).await;
        self.active_runs.lock().await.remove(&workflow_run_id);
        self.run_handles.lock().await.remove(&workflow_run_id);
    }

    async fn sync_skipped_and_cancelled_stages(
        &self,
        workflow_run_id: &str,
        scheduler: &DagScheduler,
        now: u64,
    ) {
        for stage in &scheduler.plan().stages {
            if let Some(status) = scheduler.stage_status(&stage.id)
                && matches!(
                    status,
                    WorkflowStageRunStatus::Skipped | WorkflowStageRunStatus::Cancelled
                )
            {
                let _ = self
                    .storage
                    .update_workflow_stage_status(
                        workflow_run_id,
                        &stage.id,
                        WorkflowStageStatusUpdate::new(status, now)
                            .with_active_attention_id(None)
                            .with_finished_at_ms(Some(now)),
                    )
                    .await;
            }
        }
    }

    async fn emit_workflow_updated(&self, workflow_run_id: &str) {
        if let Ok(Some(run)) = self.storage.get_workflow_run_detail(workflow_run_id).await {
            let _ = self
                .events
                .publish_daemon_event(None, DaemonEvent::WorkflowRunUpdated { run: Box::new(run) })
                .await;
        }
    }
}

enum StageOutcome {
    AgentFinished {
        stage_id: String,
        result: Result<String, String>,
    },
    GateResolved {
        stage_id: String,
        attention_id: String,
        approved: bool,
    },
}

fn is_terminal_workflow_status(status: WorkflowRunStatus) -> bool {
    matches!(
        status,
        WorkflowRunStatus::Completed | WorkflowRunStatus::Failed | WorkflowRunStatus::Cancelled
    )
}

struct StopSessionOnDrop {
    orchestrator: SessionOrchestrator,
    session_id: String,
    armed: bool,
    preserve_detach: Arc<AtomicBool>,
}

impl Drop for StopSessionOnDrop {
    fn drop(&mut self) {
        if self.armed && !self.preserve_detach.load(Ordering::Acquire) {
            let orchestrator = self.orchestrator.clone();
            let session_id = self.session_id.clone();
            tokio::spawn(async move {
                let _ = orchestrator.stop_session(&session_id).await;
            });
        }
    }
}

/// ハーネス定義または DB の `WorkflowRunDetail` から `DagPlan` を復元する。
fn reconstruct_dag_plan(ws_root: &str, run: &WorkflowRunDetail) -> Result<DagPlan, String> {
    if let Ok(loaded) = HarnessRepository::new(Some(PathBuf::from(ws_root))).get(&run.harness_name)
        && let Some(wf) = loaded.config.workflow
        && wf.id == run.workflow_id
    {
        let run_stage_ids: HashSet<&str> = run.stages.iter().map(|s| s.stage_id.as_str()).collect();
        let cfg_stage_ids: HashSet<&str> = wf.stages.iter().map(|s| s.id.as_str()).collect();
        if run_stage_ids == cfg_stage_ids
            && let Ok(plan) = DagPlan::validate(&wf)
        {
            return Ok(plan);
        }
    }

    let stages: Vec<WorkflowStageSpec> = run
        .stages
        .iter()
        .map(|s| WorkflowStageSpec {
            id: s.stage_id.clone(),
            display_name: s.display_name.clone(),
            kind: s.stage_kind,
            driver_id: if s.stage_kind == WorkflowStageKind::Agent {
                Some(s.driver_id.clone())
            } else {
                None
            },
            harness_name: s.harness_name.clone(),
            role: s.role.clone(),
            depends_on: s.depends_on.clone(),
            worktree: StageWorktreePolicy::Shared,
            lease: None,
            prompt_template: None,
            gate_prompt: None,
        })
        .collect();

    let cfg = WorkflowAxisConfig {
        id: run.workflow_id.clone(),
        display_name: run.display_name.clone(),
        fail_fast: true,
        stages,
    };
    DagPlan::validate(&cfg).map_err(|err| format!("failed to reconstruct workflow DAG: {err}"))
}

/// 不在中のイベントリプレイにより既に `TurnFinished` が SQLite へ到達しているかを検査する。
async fn check_stage_finished_in_storage(
    storage: &SqliteStorage,
    session_id: &str,
) -> Option<Result<String, String>> {
    let mut cursor: Option<u64> = None;
    let mut output_by_turn: HashMap<String, String> = HashMap::new();
    let mut last_error: Option<String> = None;
    let mut latest_finished: Option<(String, TurnStopReason)> = None;

    loop {
        let Ok((events, has_more)) = storage.list_session_events(session_id, cursor, 500).await
        else {
            break;
        };
        if events.is_empty() {
            break;
        }
        for item in events {
            cursor = Some(item.seq_id);
            match item.event {
                NormalizedAgentEvent::TextDelta { turn_id, delta } => {
                    output_by_turn.entry(turn_id).or_default().push_str(&delta);
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    last_error = Some(format!("{code}: {message}"));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } => {
                    latest_finished = Some((turn_id, stop_reason));
                }
                _ => {}
            }
        }
        if !has_more {
            break;
        }
    }

    let (turn_id, stop_reason) = latest_finished?;
    let output = output_by_turn.remove(&turn_id).unwrap_or_default();
    Some(match stop_reason {
        TurnStopReason::Completed => Ok(output),
        TurnStopReason::Cancelled => Err("stage turn cancelled".to_owned()),
        TurnStopReason::Error => {
            Err(last_error.unwrap_or_else(|| "stage turn finished with error".to_owned()))
        }
    })
}

/// 再アタッチ済みの実行中 Agent ステージのイベントを継続観測し、ターン完了を待つ。
async fn observe_reattached_agent_stage(
    storage: &SqliteStorage,
    orchestrator: &SessionOrchestrator,
    events: &EventBus,
    session_id: &str,
    preserve_detach: Arc<AtomicBool>,
) -> Result<String, String> {
    let mut rx = events.subscribe();

    let expected_turn_id = match storage.get_session_worker_cursor(session_id).await {
        Ok(Some((_, _, Some(tid)))) => tid,
        _ => {
            // フォールバック: session_events から最新の UserMessage の turn_id を取得
            let mut found = None;
            let mut cursor = None;
            while let Ok((evs, has_more)) =
                storage.list_session_events(session_id, cursor, 500).await
            {
                if evs.is_empty() {
                    break;
                }
                for item in evs {
                    cursor = Some(item.seq_id);
                    if let NormalizedAgentEvent::UserMessage { turn_id, .. } = item.event {
                        found = Some(turn_id);
                    }
                }
                if !has_more {
                    break;
                }
            }
            found.ok_or_else(|| "cannot resume agent stage: active turn_id not found".to_owned())?
        }
    };

    let mut last_seq_id: u64 = 0;
    let mut output = String::new();
    let mut last_error: Option<String> = None;

    // 購読開始前に既到着したイベント（再起動前の TextDelta や直前の TurnFinished）を漏れなく回収する。
    if let Some(already_done) = recover_stage_events_from_storage(
        storage,
        session_id,
        &expected_turn_id,
        &mut last_seq_id,
        &mut output,
        &mut last_error,
    )
    .await
    {
        return already_done;
    }

    let mut stop_guard = StopSessionOnDrop {
        orchestrator: orchestrator.clone(),
        session_id: session_id.to_owned(),
        armed: true,
        preserve_detach,
    };

    let deadline = tokio::time::Instant::now() + AGENT_STAGE_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(env)) => {
                if env.seq_id <= last_seq_id {
                    continue;
                }
                last_seq_id = env.seq_id;
                match env.event {
                    DaemonEvent::AgentEvent {
                        session_id: ev_sid,
                        event,
                    } if ev_sid == session_id => match event {
                        NormalizedAgentEvent::TextDelta { turn_id, delta }
                            if turn_id == expected_turn_id =>
                        {
                            output.push_str(&delta);
                        }
                        NormalizedAgentEvent::SessionError { code, message } => {
                            last_error = Some(format!("{code}: {message}"));
                        }
                        NormalizedAgentEvent::TurnFinished {
                            turn_id,
                            stop_reason,
                        } if turn_id == expected_turn_id => {
                            stop_guard.armed = false;
                            return match stop_reason {
                                TurnStopReason::Completed => Ok(output),
                                TurnStopReason::Cancelled => Err("stage turn cancelled".to_owned()),
                                TurnStopReason::Error => Err(last_error.unwrap_or_else(|| {
                                    "stage turn finished with error".to_owned()
                                })),
                            };
                        }
                        _ => {}
                    },
                    DaemonEvent::SessionUpdated { session }
                        if session.session_id == session_id
                            && matches!(
                                session.status,
                                SessionStatus::Error | SessionStatus::Stopped
                            ) =>
                    {
                        stop_guard.armed = false;
                        return Err(session.last_error.or(last_error).unwrap_or_else(|| {
                            "stage session terminated unexpectedly".to_owned()
                        }));
                    }
                    _ => {}
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                if let Some(recovered) = recover_stage_events_from_storage(
                    storage,
                    session_id,
                    &expected_turn_id,
                    &mut last_seq_id,
                    &mut output,
                    &mut last_error,
                )
                .await
                {
                    stop_guard.armed = false;
                    return recovered;
                }
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                stop_guard.armed = false;
                let _ = orchestrator.stop_session(session_id).await;
                return Err("daemon event bus closed".to_owned());
            }
            Err(_) => {
                stop_guard.armed = false;
                let _ = orchestrator.stop_session(session_id).await;
                return Err("workflow stage execution timed out".to_owned());
            }
        }
    }
}

async fn recover_stage_events_from_storage(
    storage: &SqliteStorage,
    session_id: &str,
    expected_turn_id: &str,
    last_seq_id: &mut u64,
    output: &mut String,
    last_error: &mut Option<String>,
) -> Option<Result<String, String>> {
    loop {
        let Ok((events, has_more)) = storage
            .list_session_events(session_id, Some(*last_seq_id), 500)
            .await
        else {
            break;
        };
        if events.is_empty() {
            break;
        }
        for item in events {
            *last_seq_id = (*last_seq_id).max(item.seq_id);
            match item.event {
                NormalizedAgentEvent::TextDelta { turn_id, delta }
                    if turn_id == expected_turn_id =>
                {
                    output.push_str(&delta);
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    *last_error = Some(format!("{code}: {message}"));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } if turn_id == expected_turn_id => {
                    return Some(match stop_reason {
                        TurnStopReason::Completed => Ok(std::mem::take(output)),
                        TurnStopReason::Cancelled => Err("stage turn cancelled".to_owned()),
                        TurnStopReason::Error => Err(last_error
                            .take()
                            .unwrap_or_else(|| "stage turn finished with error".to_owned())),
                    });
                }
                _ => {}
            }
        }
        if !has_more {
            break;
        }
    }

    if let Ok(Some(session)) = storage.get_session(session_id).await
        && matches!(
            session.status,
            SessionStatus::Error | SessionStatus::Stopped
        )
    {
        return Some(Err(session
            .last_error
            .or_else(|| last_error.take())
            .unwrap_or_else(|| {
                "stage session terminated unexpectedly".to_owned()
            })));
    }

    None
}

async fn execute_agent_stage(
    storage: &SqliteStorage,
    orchestrator: &SessionOrchestrator,
    events: &EventBus,
    session_id: &str,
    prompt: String,
    preserve_detach: Arc<AtomicBool>,
) -> Result<String, String> {
    let mut last_seq_id = events.current_seq_id();
    let mut rx = events.subscribe();
    let send_res = orchestrator
        .send_turn(session_id, prompt)
        .await
        .map_err(|err| err.message)?;
    let expected_turn_id = send_res.turn_id;

    let mut stop_guard = StopSessionOnDrop {
        orchestrator: orchestrator.clone(),
        session_id: session_id.to_owned(),
        armed: true,
        preserve_detach,
    };

    let deadline = tokio::time::Instant::now() + AGENT_STAGE_TIMEOUT;
    let mut output = String::new();
    let mut last_error: Option<String> = None;

    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(env)) => {
                if env.seq_id <= last_seq_id {
                    continue;
                }
                last_seq_id = env.seq_id;
                match env.event {
                    DaemonEvent::AgentEvent {
                        session_id: ev_sid,
                        event,
                    } if ev_sid == session_id => match event {
                        NormalizedAgentEvent::TextDelta { turn_id, delta }
                            if turn_id == expected_turn_id =>
                        {
                            output.push_str(&delta);
                        }
                        NormalizedAgentEvent::SessionError { code, message } => {
                            last_error = Some(format!("{code}: {message}"));
                        }
                        NormalizedAgentEvent::TurnFinished {
                            turn_id,
                            stop_reason,
                        } if turn_id == expected_turn_id => {
                            stop_guard.armed = false;
                            return match stop_reason {
                                TurnStopReason::Completed => Ok(output),
                                TurnStopReason::Cancelled => Err("stage turn cancelled".to_owned()),
                                TurnStopReason::Error => Err(last_error.unwrap_or_else(|| {
                                    "stage turn finished with error".to_owned()
                                })),
                            };
                        }
                        _ => {}
                    },
                    DaemonEvent::SessionUpdated { session }
                        if session.session_id == session_id
                            && matches!(
                                session.status,
                                SessionStatus::Error | SessionStatus::Stopped
                            ) =>
                    {
                        stop_guard.armed = false;
                        return Err(session.last_error.or(last_error).unwrap_or_else(|| {
                            "stage session terminated unexpectedly".to_owned()
                        }));
                    }
                    _ => {}
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                if let Some(recovered) = recover_stage_events_from_storage(
                    storage,
                    session_id,
                    &expected_turn_id,
                    &mut last_seq_id,
                    &mut output,
                    &mut last_error,
                )
                .await
                {
                    stop_guard.armed = false;
                    return recovered;
                }
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                stop_guard.armed = false;
                let _ = orchestrator.stop_session(session_id).await;
                return Err("daemon event bus closed".to_owned());
            }
            Err(_) => {
                stop_guard.armed = false;
                let _ = orchestrator.stop_session(session_id).await;
                return Err("workflow stage execution timed out".to_owned());
            }
        }
    }
}

/// `nexum-harness` の `subagent_spawn` ツールから親セッション配下の子セッションを生成・実行する実装。
pub struct DaemonSubagentSpawner {
    parent_session_id: String,
    storage: SqliteStorage,
    events: EventBus,
    orchestrator: SessionOrchestrator,
}

impl DaemonSubagentSpawner {
    /// 親セッション ID とデーモン依存からスポーナーを構築する。
    pub fn new(
        parent_session_id: String,
        storage: SqliteStorage,
        events: EventBus,
        orchestrator: SessionOrchestrator,
    ) -> Self {
        Self {
            parent_session_id,
            storage,
            events,
            orchestrator,
        }
    }
}

#[async_trait]
impl SubagentSpawner for DaemonSubagentSpawner {
    async fn spawn_subagent(
        &self,
        request: SubagentSpawnRequest,
    ) -> Result<SubagentSpawnResult, HarnessError> {
        let parent = self
            .storage
            .get_session(&self.parent_session_id)
            .await
            .map_err(|err| HarnessError::Internal(err.to_string()))?
            .ok_or_else(|| {
                HarnessError::Internal(format!(
                    "parent session not found: {}",
                    self.parent_session_id
                ))
            })?;

        // サブエージェント再帰深度制限（MAX_SUBAGENT_DEPTH = 4）を検証する
        let mut parent_depth: usize = 0;
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(parent.session_id.clone());
        let mut ancestor_id = parent.parent_session_id.clone();
        while let Some(pid) = ancestor_id {
            if !visited.insert(pid.clone()) {
                return Err(HarnessError::ToolExecutionFailed(
                    "subagent parent chain cycle detected".to_owned(),
                ));
            }
            parent_depth += 1;
            if parent_depth >= MAX_SUBAGENT_DEPTH {
                return Err(HarnessError::ToolExecutionFailed(format!(
                    "maximum subagent depth ({MAX_SUBAGENT_DEPTH}) exceeded"
                )));
            }
            ancestor_id = self
                .storage
                .get_session(&pid)
                .await
                .map_err(|err| HarnessError::Internal(err.to_string()))?
                .and_then(|s| s.parent_session_id);
        }

        let now = unix_time_ms();
        let child_session_id = new_id("ses");
        let title = request
            .title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Subagent ({})", request.role));

        let child_summary = SessionSummary {
            session_id: child_session_id.clone(),
            workspace_id: parent.workspace_id.clone(),
            driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
            external_session_id: None,
            parent_session_id: Some(parent.session_id.clone()),
            title,
            status: SessionStatus::Idle,
            target: parent.target.clone(),
            worktree_path: parent.worktree_path.clone(),
            model_override: parent.model_override.clone(),
            reasoning_effort: parent.reasoning_effort.clone(),
            permission_mode: parent.permission_mode,
            project_id: parent.project_id.clone(),
            sort_order: 0,
            project_sort_order: 0,
            completed_at_ms: None,
            last_turn_started_at_ms: None,
            last_output_at_ms: None,
            harness_name: parent.harness_name.clone(),
            harness_role: Some(request.role),
            workflow_run_id: parent.workflow_run_id.clone(),
            workflow_stage_id: None,
            last_error: None,
            created_at_ms: now,
            updated_at_ms: now,
        };

        let persisted = self
            .storage
            .create_session(
                &child_summary,
                &parent.target,
                Some(&parent.session_id),
                parent.model_override.as_deref(),
            )
            .await
            .map_err(|err| HarnessError::Internal(err.to_string()))?;

        let _ = self
            .orchestrator
            .record_parent_child_edge(&parent.workspace_id, &parent.session_id, &child_session_id)
            .await;

        let _ = self
            .events
            .publish_daemon_event(
                Some(&child_session_id),
                DaemonEvent::SessionUpdated {
                    session: Box::new(persisted),
                },
            )
            .await;

        let output = execute_agent_stage(
            &self.storage,
            &self.orchestrator,
            &self.events,
            &child_session_id,
            request.prompt,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .map_err(HarnessError::ToolExecutionFailed)?;

        Ok(SubagentSpawnResult {
            child_session_id,
            summary: output,
        })
    }
}

/// 指定パスの親ワークスペースルートを SQLite セッション台帳から解決するアダプタ。
pub struct StorageWorkspaceRootResolver {
    storage: SqliteStorage,
}

impl StorageWorkspaceRootResolver {
    pub fn new(storage: SqliteStorage) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl nexum_harness::driver::WorkspaceRootResolver for StorageWorkspaceRootResolver {
    async fn resolve_workspace_root(&self, session_id: &str) -> Option<PathBuf> {
        let session = self.storage.get_session(session_id).await.ok()??;
        let ws = self
            .storage
            .get_workspace(&session.workspace_id)
            .await
            .ok()??;
        Some(Path::new(&ws.root_path).to_path_buf())
    }
}

/// 自動コンパクション結果を `session_compactions` テーブルへ永続化するアダプタ。
pub struct StorageCompactionRecorder {
    storage: SqliteStorage,
    events: EventBus,
}

impl StorageCompactionRecorder {
    pub fn new(storage: SqliteStorage, events: EventBus) -> Self {
        Self { storage, events }
    }
}

#[async_trait]
impl nexum_harness::driver::CompactionRecorder for StorageCompactionRecorder {
    async fn record_compaction(
        &self,
        mut record: nexum_contracts::SessionCompactionRecord,
    ) -> Result<(), HarnessError> {
        if record.seq_id == 0 {
            record.seq_id = self.events.current_seq_id().max(1);
        }
        self.storage
            .insert_session_compaction(&record)
            .await
            .map_err(|err| HarnessError::Internal(err.to_string()))
    }
}

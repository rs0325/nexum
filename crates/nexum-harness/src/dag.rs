//! 軸 7: ステージ DAG トポロジカル検証・単一パステンプレート展開・`DagScheduler`。

use std::collections::{HashMap, HashSet, VecDeque};

use nexum_contracts::{
    StageWorktreePolicy, WorkflowAxisConfig, WorkflowRunStatus, WorkflowStageKind,
    WorkflowStageRunStatus, WorkflowStageSpec,
};
use nexum_core::security::validate_git_branch_name;

use crate::config::validate_harness_name;
use crate::ports::HarnessError;

/// 内蔵ハーネスドライバーの固定識別子（認証二層分離チェック基準）。
pub const BUILTIN_HARNESS_DRIVER_ID: &str = "nexum-harness";

/// 検証済みワークフロー DAG 実行計画。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DagPlan {
    pub workflow_id: String,
    pub display_name: String,
    pub fail_fast: bool,
    pub stages: Vec<WorkflowStageSpec>,
    pub topological_order: Vec<String>,
}

impl DagPlan {
    /// ワークフロー定義のステージ整合性・認証境界・DAG 無閉路（Kahn 法）を検証して `DagPlan` を構築する。
    pub fn validate(workflow: &WorkflowAxisConfig) -> Result<Self, HarnessError> {
        if workflow.id.trim().is_empty() || validate_harness_name(&workflow.id).is_err() {
            return Err(HarnessError::InvalidWorkflowDag(format!(
                "invalid workflow id: {:?}",
                workflow.id
            )));
        }

        if workflow.stages.is_empty() {
            return Err(HarnessError::InvalidWorkflowDag(
                "workflow must contain at least one stage".to_owned(),
            ));
        }

        let mut index_by_id: HashMap<&str, usize> = HashMap::with_capacity(workflow.stages.len());
        for (idx, stage) in workflow.stages.iter().enumerate() {
            if stage.id.trim().is_empty() || validate_harness_name(&stage.id).is_err() {
                return Err(HarnessError::InvalidWorkflowDag(format!(
                    "invalid stage id: {:?}",
                    stage.id
                )));
            }
            if index_by_id.insert(stage.id.as_str(), idx).is_some() {
                return Err(HarnessError::InvalidWorkflowDag(format!(
                    "duplicate stage id: {}",
                    stage.id
                )));
            }

            match stage.kind {
                WorkflowStageKind::Agent => {
                    let driver_id = stage
                        .driver_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            HarnessError::InvalidWorkflowDag(format!(
                                "agent stage {:?} must specify driver_id",
                                stage.id
                            ))
                        })?;

                    // 認証二層分離: 外部 PlanCli / Mock ドライバーへ内蔵ハーネス設定・役割を混在指定することを禁止
                    if driver_id != BUILTIN_HARNESS_DRIVER_ID
                        && (stage.harness_name.is_some() || stage.role.is_some())
                    {
                        return Err(HarnessError::AuthBoundaryViolation(format!(
                            "stage {:?} uses external driver {:?} and must not specify harness_name or role",
                            stage.id, driver_id
                        )));
                    }

                    // 内蔵ハーネスドライバー指定時は harness_name の識別子整合性を検証
                    if driver_id == BUILTIN_HARNESS_DRIVER_ID
                        && let Some(harness_name) = stage.harness_name.as_deref()
                    {
                        validate_harness_name(harness_name).map_err(|err| {
                            HarnessError::InvalidWorkflowDag(format!(
                                "stage {:?} has invalid harness_name {:?}: {err}",
                                stage.id, harness_name
                            ))
                        })?;
                    }
                }
                WorkflowStageKind::HumanGate => {
                    if stage.harness_name.is_some() || stage.role.is_some() {
                        return Err(HarnessError::InvalidWorkflowDag(format!(
                            "human_gate stage {:?} must not specify harness_name or role",
                            stage.id
                        )));
                    }
                    if let Some(driver_id) = stage.driver_id.as_deref().filter(|s| !s.is_empty())
                        && driver_id != "human_gate"
                    {
                        return Err(HarnessError::InvalidWorkflowDag(format!(
                            "human_gate stage {:?} must not specify agent driver_id {:?}",
                            stage.id, driver_id
                        )));
                    }
                }
            }

            if let StageWorktreePolicy::Isolated {
                branch_prefix: Some(prefix),
            } = &stage.worktree
            {
                validate_branch_prefix(prefix, &stage.id)?;
            }
        }

        // 依存関係と Kahn 法によるトポロジカルソート
        let n = workflow.stages.len();
        let mut in_degree = vec![0usize; n];
        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); n];

        for (idx, stage) in workflow.stages.iter().enumerate() {
            let mut seen_deps: HashSet<&str> = HashSet::new();
            for dep in &stage.depends_on {
                if dep == &stage.id {
                    return Err(HarnessError::InvalidWorkflowDag(format!(
                        "stage {:?} cannot depend on itself",
                        stage.id
                    )));
                }
                let Some(&dep_idx) = index_by_id.get(dep.as_str()) else {
                    return Err(HarnessError::InvalidWorkflowDag(format!(
                        "stage {:?} depends on undefined stage {:?}",
                        stage.id, dep
                    )));
                };
                if seen_deps.insert(dep.as_str()) {
                    adjacency[dep_idx].push(idx);
                    in_degree[idx] += 1;
                }
            }
        }

        let mut queue: VecDeque<usize> = VecDeque::new();
        for (idx, &deg) in in_degree.iter().enumerate() {
            if deg == 0 {
                queue.push_back(idx);
            }
        }

        let mut topological_order = Vec::with_capacity(n);
        while let Some(u) = queue.pop_front() {
            topological_order.push(workflow.stages[u].id.clone());
            for &v in &adjacency[u] {
                in_degree[v] -= 1;
                if in_degree[v] == 0 {
                    queue.push_back(v);
                }
            }
        }

        if topological_order.len() != n {
            return Err(HarnessError::InvalidWorkflowDag(format!(
                "cycle detected in workflow {:?} DAG",
                workflow.id
            )));
        }

        Ok(Self {
            workflow_id: workflow.id.clone(),
            display_name: if workflow.display_name.trim().is_empty() {
                workflow.id.clone()
            } else {
                workflow.display_name.clone()
            },
            fail_fast: workflow.fail_fast,
            stages: workflow.stages.clone(),
            topological_order,
        })
    }

    /// ステージ ID から定義を検索する。
    pub fn stage(&self, stage_id: &str) -> Option<&WorkflowStageSpec> {
        self.stages.iter().find(|s| s.id == stage_id)
    }
}

/// ステージプロンプトテンプレートを単一パスで安全に展開する。
///
/// `{{workflow_goal}}` および `{{stages.<stage_id>.output}}` を置換する。
/// 置換結果に含まれる `{{...}}` を再帰展開しない。
pub fn render_stage_prompt_template(
    template: &str,
    workflow_goal: &str,
    stage_outputs: &HashMap<String, String>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut cursor = 0usize;

    while let Some(rel_start) = template[cursor..].find("{{") {
        let start = cursor + rel_start;
        out.push_str(&template[cursor..start]);

        let after_open = start + 2;
        if let Some(rel_end) = template[after_open..].find("}}") {
            let end = after_open + rel_end;
            let key = template[after_open..end].trim();

            if key == "workflow_goal" {
                out.push_str(workflow_goal);
            } else if let Some(rest) = key.strip_prefix("stages.")
                && let Some(stage_id) = rest.strip_suffix(".output")
                && let Some(val) = stage_outputs.get(stage_id)
            {
                out.push_str(val);
            } else {
                out.push_str(&template[start..end + 2]);
            }

            cursor = end + 2;
        } else {
            out.push_str(&template[start..]);
            return out;
        }
    }

    out.push_str(&template[cursor..]);
    out
}

/// ステージ DAG の並列解禁・ゲート停止・失敗伝播・全体ステータス導出を担うスケジューラ。
#[derive(Debug, Clone)]
pub struct DagScheduler {
    plan: DagPlan,
    statuses: HashMap<String, WorkflowStageRunStatus>,
    outputs: HashMap<String, String>,
    errors: HashMap<String, String>,
    cancelled: bool,
}

impl DagScheduler {
    /// 検証済み `DagPlan` から全ステージ `Pending` 状態のスケジューラを生成する。
    pub fn new(plan: DagPlan) -> Self {
        let mut statuses = HashMap::with_capacity(plan.stages.len());
        for stage in &plan.stages {
            statuses.insert(stage.id.clone(), WorkflowStageRunStatus::Pending);
        }
        Self {
            plan,
            statuses,
            outputs: HashMap::new(),
            errors: HashMap::new(),
            cancelled: false,
        }
    }

    /// 検証済み DAG 計画を返す。
    pub fn plan(&self) -> &DagPlan {
        &self.plan
    }

    /// 指定ステージの現在ステータスを返す。
    pub fn stage_status(&self, stage_id: &str) -> Option<WorkflowStageRunStatus> {
        self.statuses.get(stage_id).copied()
    }

    /// 完了済みステージの出力マップを返す。
    pub fn stage_outputs(&self) -> &HashMap<String, String> {
        &self.outputs
    }

    /// 失敗したステージのエラーマップを返す。
    pub fn stage_errors(&self) -> &HashMap<String, String> {
        &self.errors
    }

    /// 全依存ステージが `Completed` である `Pending` ステージを宣言順で返す（並列解禁対応）。
    pub fn ready_stages(&self) -> Vec<&WorkflowStageSpec> {
        if self.cancelled {
            return Vec::new();
        }
        if self.plan.fail_fast
            && self
                .statuses
                .values()
                .any(|s| *s == WorkflowStageRunStatus::Failed)
        {
            return Vec::new();
        }

        self.plan
            .stages
            .iter()
            .filter(|stage| {
                self.statuses.get(&stage.id) == Some(&WorkflowStageRunStatus::Pending)
                    && stage.depends_on.iter().all(|dep| {
                        self.statuses.get(dep) == Some(&WorkflowStageRunStatus::Completed)
                    })
            })
            .collect()
    }

    /// 指定ステージを `Running` へ遷移させる。
    pub fn mark_running(&mut self, stage_id: &str) -> Result<(), HarnessError> {
        self.set_status(stage_id, WorkflowStageRunStatus::Running)
    }

    /// 指定ステージ（主に `human_gate`）を `WaitingGate` へ遷移させる。
    pub fn mark_waiting_gate(&mut self, stage_id: &str) -> Result<(), HarnessError> {
        self.set_status(stage_id, WorkflowStageRunStatus::WaitingGate)
    }

    /// 指定ステージを `Completed` へ遷移させ、出力を保存する。
    pub fn mark_completed(&mut self, stage_id: &str, output: String) -> Result<(), HarnessError> {
        self.set_status(stage_id, WorkflowStageRunStatus::Completed)?;
        self.outputs.insert(stage_id.to_owned(), output);
        Ok(())
    }

    /// `human_gate` ステージの承認・拒否結果を反映する。
    ///
    /// `approved == true` 時は `Completed` へ遷移して下流を解禁し、
    /// `approved == false` 時は自身を `Cancelled`、全下流の未実行ステージを `Skipped` へ遷移させる。
    pub fn mark_gate_resolved(
        &mut self,
        stage_id: &str,
        approved: bool,
    ) -> Result<(), HarnessError> {
        if approved {
            self.set_status(stage_id, WorkflowStageRunStatus::Completed)?;
            self.outputs
                .entry(stage_id.to_owned())
                .or_insert_with(|| "approved".to_owned());
        } else {
            self.set_status(stage_id, WorkflowStageRunStatus::Cancelled)?;
            for downstream in self.downstream_stage_ids(stage_id) {
                if self.statuses.get(&downstream) == Some(&WorkflowStageRunStatus::Pending) {
                    self.statuses
                        .insert(downstream, WorkflowStageRunStatus::Skipped);
                }
            }
        }
        Ok(())
    }

    /// 指定ステージを `Failed` へ遷移させ、下流を `Skipped`、`fail_fast` 時は他の未実行ステージを `Cancelled` へ遷移させる。
    pub fn mark_failed(&mut self, stage_id: &str, error: String) -> Result<(), HarnessError> {
        self.set_status(stage_id, WorkflowStageRunStatus::Failed)?;
        self.errors.insert(stage_id.to_owned(), error);

        for downstream in self.downstream_stage_ids(stage_id) {
            if self.statuses.get(&downstream) == Some(&WorkflowStageRunStatus::Pending) {
                self.statuses
                    .insert(downstream, WorkflowStageRunStatus::Skipped);
            }
        }

        if self.plan.fail_fast {
            for (id, status) in self.statuses.iter_mut() {
                if id != stage_id
                    && matches!(
                        *status,
                        WorkflowStageRunStatus::Pending
                            | WorkflowStageRunStatus::Running
                            | WorkflowStageRunStatus::WaitingGate
                    )
                {
                    *status = WorkflowStageRunStatus::Cancelled;
                }
            }
        }

        Ok(())
    }

    /// ワークフロー全体をキャンセルし、未完了ステージを `Cancelled` へ遷移させる。
    pub fn cancel_all(&mut self) {
        self.cancelled = true;
        for status in self.statuses.values_mut() {
            if matches!(
                *status,
                WorkflowStageRunStatus::Pending
                    | WorkflowStageRunStatus::Running
                    | WorkflowStageRunStatus::WaitingGate
            ) {
                *status = WorkflowStageRunStatus::Cancelled;
            }
        }
    }

    /// 全ステージの現在状態からワークフロー全体の実行ステータスを導出する。
    pub fn workflow_status(&self) -> WorkflowRunStatus {
        let mut any_running = false;
        let mut any_waiting_gate = false;
        let mut any_failed = false;
        let mut any_cancelled = false;
        let mut all_completed = true;

        for status in self.statuses.values() {
            match status {
                WorkflowStageRunStatus::Running => {
                    any_running = true;
                    all_completed = false;
                }
                WorkflowStageRunStatus::WaitingGate => {
                    any_waiting_gate = true;
                    all_completed = false;
                }
                WorkflowStageRunStatus::Pending => {
                    all_completed = false;
                }
                WorkflowStageRunStatus::Completed => {}
                WorkflowStageRunStatus::Failed => {
                    any_failed = true;
                    all_completed = false;
                }
                WorkflowStageRunStatus::Cancelled => {
                    any_cancelled = true;
                    all_completed = false;
                }
                WorkflowStageRunStatus::Skipped => {
                    all_completed = false;
                }
            }
        }

        if any_running {
            return WorkflowRunStatus::Running;
        }
        if any_waiting_gate {
            return WorkflowRunStatus::WaitingGate;
        }
        if !self.ready_stages().is_empty() {
            return WorkflowRunStatus::Running;
        }
        if self.cancelled {
            return WorkflowRunStatus::Cancelled;
        }
        if all_completed {
            return WorkflowRunStatus::Completed;
        }
        if any_failed {
            return WorkflowRunStatus::Failed;
        }
        if any_cancelled {
            return WorkflowRunStatus::Cancelled;
        }

        WorkflowRunStatus::Completed
    }

    fn set_status(
        &mut self,
        stage_id: &str,
        status: WorkflowStageRunStatus,
    ) -> Result<(), HarnessError> {
        let Some(slot) = self.statuses.get_mut(stage_id) else {
            return Err(HarnessError::InvalidWorkflowDag(format!(
                "unknown stage id: {stage_id}"
            )));
        };
        if is_terminal_status(*slot) {
            return Err(HarnessError::InvalidWorkflowDag(format!(
                "stage {:?} is already in terminal state {:?} and cannot transition to {:?}",
                stage_id, *slot, status
            )));
        }
        *slot = status;
        Ok(())
    }

    fn downstream_stage_ids(&self, root_stage_id: &str) -> Vec<String> {
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(root_stage_id.to_owned());

        let mut result = Vec::new();
        while let Some(current) = queue.pop_front() {
            for stage in &self.plan.stages {
                if stage.depends_on.iter().any(|dep| dep == &current)
                    && visited.insert(stage.id.clone())
                {
                    result.push(stage.id.clone());
                    queue.push_back(stage.id.clone());
                }
            }
        }
        result
    }
}

fn is_terminal_status(status: WorkflowStageRunStatus) -> bool {
    matches!(
        status,
        WorkflowStageRunStatus::Completed
            | WorkflowStageRunStatus::Failed
            | WorkflowStageRunStatus::Skipped
            | WorkflowStageRunStatus::Cancelled
    )
}

fn validate_branch_prefix(prefix: &str, stage_id: &str) -> Result<(), HarnessError> {
    if prefix.is_empty() || prefix.len() > 64 || prefix != prefix.trim() {
        return Err(HarnessError::InvalidWorkflowDag(format!(
            "stage {stage_id:?} has invalid worktree branch_prefix: {prefix:?}"
        )));
    }
    if prefix.starts_with('/')
        || prefix.ends_with('/')
        || prefix.starts_with('.')
        || prefix.ends_with('.')
        || prefix.contains("..")
        || prefix.contains("//")
        || prefix.contains("/.")
        || prefix.contains(".lock")
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
        || validate_git_branch_name(prefix).is_err()
        || validate_git_branch_name(&format!("{prefix}-00000000-{stage_id}")).is_err()
    {
        return Err(HarnessError::InvalidWorkflowDag(format!(
            "stage {stage_id:?} has disallowed characters in worktree branch_prefix: {prefix:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 単一パステンプレート展開が置換結果内のプレースホルダを再帰展開しない() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "design".to_owned(),
            "uses {{stages.secret.output}}".to_owned(),
        );
        outputs.insert("secret".to_owned(), "SHOULD_NOT_APPEAR".to_owned());

        let rendered = render_stage_prompt_template(
            "Goal={{workflow_goal}}; Design={{stages.design.output}}",
            "Build {{stages.secret.output}}",
            &outputs,
        );
        assert_eq!(
            rendered,
            "Goal=Build {{stages.secret.output}}; Design=uses {{stages.secret.output}}"
        );
    }

    #[test]
    fn fail_fast時のmark_failedが稼働中の兄弟ステージもcancelled化しラン状態をfailedにする() {
        let cfg = WorkflowAxisConfig {
            id: "ff_test".to_owned(),
            display_name: "FF Test".to_owned(),
            fail_fast: true,
            stages: vec![
                WorkflowStageSpec {
                    id: "a".to_owned(),
                    display_name: "A".to_owned(),
                    kind: WorkflowStageKind::Agent,
                    driver_id: Some(BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                    harness_name: None,
                    role: None,
                    depends_on: vec![],
                    prompt_template: None,
                    gate_prompt: None,
                    worktree: StageWorktreePolicy::Shared,
                    lease: None,
                },
                WorkflowStageSpec {
                    id: "b".to_owned(),
                    display_name: "B".to_owned(),
                    kind: WorkflowStageKind::Agent,
                    driver_id: Some(BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                    harness_name: None,
                    role: None,
                    depends_on: vec![],
                    prompt_template: None,
                    gate_prompt: None,
                    worktree: StageWorktreePolicy::Shared,
                    lease: None,
                },
            ],
        };
        let plan = DagPlan::validate(&cfg).expect("valid plan");
        let mut sched = DagScheduler::new(plan);
        sched.mark_running("a").expect("a running");
        sched.mark_running("b").expect("b running");
        sched.mark_failed("a", "boom".to_owned()).expect("a failed");

        assert_eq!(
            sched.stage_status("a"),
            Some(WorkflowStageRunStatus::Failed)
        );
        assert_eq!(
            sched.stage_status("b"),
            Some(WorkflowStageRunStatus::Cancelled)
        );
        assert_eq!(sched.workflow_status(), WorkflowRunStatus::Failed);
    }
}

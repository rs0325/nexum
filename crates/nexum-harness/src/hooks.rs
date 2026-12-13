//! 軸 5: 6 ライフサイクルフック `stdio JSON` 実行器および `on_stop_check` 差し戻し制御。

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use nexum_contracts::{HookEventKind, HookSpec, HooksAxisConfig};
use nexum_core::security::{sanitize_plan_cli_env, strip_windows_verbatim_prefix};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::config::validate_relative_confined_path;
use crate::ports::{HarnessError, HookAction, HookExecutor, HookInput, HookOutcome};
use crate::tools::TrackedPidGuard;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 指定されたライフサイクルイベントに対応する `HookSpec` を返す。
pub fn hook_spec_for_event(hooks: &HooksAxisConfig, event: HookEventKind) -> Option<&HookSpec> {
    match event {
        HookEventKind::OnSessionStart => hooks.on_session_start.as_ref(),
        HookEventKind::PreModelCall => hooks.pre_model_call.as_ref(),
        HookEventKind::PreToolUse => hooks.pre_tool_use.as_ref(),
        HookEventKind::PostToolUse => hooks.post_tool_use.as_ref(),
        HookEventKind::PreCompact => hooks.pre_compact.as_ref(),
        HookEventKind::OnStopCheck => hooks.on_stop_check.as_ref(),
    }
}

/// シェル非経由の安全な `stdio JSON` ライフサイクルフック実行器。
#[derive(Debug, Clone)]
pub struct StdioHookExecutor {
    workspace_root: PathBuf,
    tracked_pids: Option<Arc<StdMutex<HashSet<u32>>>>,
}

impl StdioHookExecutor {
    /// ワークスペースルートを基準にフック実行器を構築する。
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            tracked_pids: None,
        }
    }

    /// 実行中フック子プロセスの PID 追跡先集合を設定する。
    pub fn with_tracked_pids(mut self, tracked_pids: Arc<StdMutex<HashSet<u32>>>) -> Self {
        self.tracked_pids = Some(tracked_pids);
        self
    }

    fn resolve_executable(&self, executable: &str) -> Result<Option<PathBuf>, HarnessError> {
        let trimmed = executable.trim();
        if trimmed.is_empty() {
            return Err(HarnessError::InvalidConfig(
                "hook executable must not be empty".to_owned(),
            ));
        }

        let exec_path = Path::new(trimmed);
        if exec_path.is_absolute() {
            if trimmed.split(['/', '\\']).any(|seg| seg == "..")
                || exec_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return Err(HarnessError::PathDenied(format!(
                    "hook executable must not contain parent directory traversal: {executable:?}"
                )));
            }
            return Ok(Some(exec_path.to_path_buf()));
        }

        validate_relative_confined_path(trimmed, "hooks.executable")?;
        let canonical_ws = fs::canonicalize(&self.workspace_root).map_err(|err| {
            HarnessError::Io(format!("failed to canonicalize workspace_root: {err}"))
        })?;
        let candidate = self.workspace_root.join(exec_path);

        match fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // ファイル不存在であっても、中間ディレクトリがシンボリックリンクで境界脱出していないか検証
                let mut ancestor = candidate.parent();
                while let Some(cur) = ancestor {
                    match fs::symlink_metadata(cur) {
                        Ok(_) => {
                            let canonical_ancestor = fs::canonicalize(cur).map_err(|e| {
                                HarnessError::PathDenied(format!(
                                    "hook executable ancestor failed to resolve: {e}"
                                ))
                            })?;
                            if !canonical_ancestor.starts_with(&canonical_ws) {
                                return Err(HarnessError::PathDenied(format!(
                                    "hook executable escapes workspace boundary: {trimmed}"
                                )));
                            }
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            ancestor = cur.parent();
                        }
                        Err(e) => {
                            return Err(HarnessError::Io(format!(
                                "failed to inspect hook executable ancestor: {e}"
                            )));
                        }
                    }
                }
                return Ok(None);
            }
            Err(err) => {
                return Err(HarnessError::Io(format!(
                    "failed to inspect hook executable {trimmed}: {err}"
                )));
            }
        }

        let canonical_exec = fs::canonicalize(&candidate).map_err(|err| {
            HarnessError::PathDenied(format!(
                "failed to canonicalize hook executable {trimmed}: {err}"
            ))
        })?;
        if !canonical_exec.starts_with(&canonical_ws) {
            return Err(HarnessError::PathDenied(format!(
                "hook executable escapes workspace boundary: {trimmed}"
            )));
        }

        Ok(Some(strip_windows_verbatim_prefix(canonical_exec)))
    }
}

#[async_trait]
impl HookExecutor for StdioHookExecutor {
    async fn run_hook(
        &self,
        spec: &HookSpec,
        input: &HookInput,
    ) -> Result<HookOutcome, HarnessError> {
        if spec.timeout_ms == 0 || spec.max_output_bytes == 0 {
            return Err(HarnessError::InvalidConfig(
                "hook timeout_ms and max_output_bytes must be greater than 0".to_owned(),
            ));
        }

        let resolved_exec = match self.resolve_executable(&spec.executable)? {
            Some(path) => path,
            None => {
                if spec.fail_closed {
                    return Err(HarnessError::HookExecutionFailed(format!(
                        "hook executable not found inside workspace: {}",
                        spec.executable.trim()
                    )));
                }
                tracing::warn!(
                    event = ?input.event,
                    executable = %spec.executable.trim(),
                    "hook executable not found (fail_open); continuing"
                );
                return Ok(HookOutcome {
                    action: HookAction::Continue,
                    reject_reason: None,
                    modified_payload: None,
                    stdout: String::new(),
                    stderr: format!(
                        "hook executable not found (fail_open): {}",
                        spec.executable.trim()
                    ),
                    exit_code: None,
                });
            }
        };
        let input_json = serde_json::to_vec(input).map_err(|err| {
            HarnessError::Internal(format!("failed to serialize hook input JSON: {err}"))
        })?;

        let mut cmd = Command::new(&resolved_exec);
        cmd.args(&spec.args);
        cmd.current_dir(&self.workspace_root);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        sanitize_plan_cli_env(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                if spec.fail_closed {
                    return Err(HarnessError::HookExecutionFailed(format!(
                        "failed to spawn hook {:?}: {err}",
                        input.event
                    )));
                }
                tracing::warn!(
                    event = ?input.event,
                    error = %err,
                    "hook spawn failed (fail_open); continuing"
                );
                return Ok(HookOutcome {
                    action: HookAction::Continue,
                    reject_reason: None,
                    modified_payload: None,
                    stdout: String::new(),
                    stderr: format!("hook spawn failed (fail_open): {err}"),
                    exit_code: None,
                });
            }
        };
        let _tracked_pid_guard = TrackedPidGuard::register(&self.tracked_pids, child.id());

        let mut stdin = child.stdin.take();
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let max_bytes = spec.max_output_bytes;

        let mut stdout_task = tokio::spawn(async move {
            match stdout_pipe {
                Some(pipe) => read_bounded_and_drain(pipe, max_bytes).await,
                None => Ok(Vec::new()),
            }
        });
        let mut stderr_task = tokio::spawn(async move {
            match stderr_pipe {
                Some(pipe) => read_bounded_and_drain(pipe, max_bytes).await,
                None => Ok(Vec::new()),
            }
        });

        let wait_fut = async {
            if let Some(mut stdin_handle) = stdin.take() {
                let _ = stdin_handle.write_all(&input_json).await;
                let _ = stdin_handle.flush().await;
                drop(stdin_handle);
            }
            let status = child.wait().await?;
            let (stdout_res, stderr_res) = tokio::join!(&mut stdout_task, &mut stderr_task);
            let stdout_bytes = stdout_res.ok().and_then(Result::ok).unwrap_or_default();
            let stderr_bytes = stderr_res.ok().and_then(Result::ok).unwrap_or_default();
            Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), std::io::Error>((
                status,
                stdout_bytes,
                stderr_bytes,
            ))
        };

        let (status, stdout_bytes, stderr_bytes) =
            match tokio::time::timeout(Duration::from_millis(spec.timeout_ms), wait_fut).await {
                Ok(Ok(result)) => result,
                Ok(Err(err)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    if spec.fail_closed {
                        return Err(HarnessError::HookExecutionFailed(format!(
                            "hook {:?} wait error: {err}",
                            input.event
                        )));
                    }
                    tracing::warn!(
                        event = ?input.event,
                        error = %err,
                        "hook wait failed (fail_open); continuing"
                    );
                    return Ok(HookOutcome {
                        action: HookAction::Continue,
                        reject_reason: None,
                        modified_payload: None,
                        stdout: String::new(),
                        stderr: format!("hook wait failed (fail_open): {err}"),
                        exit_code: None,
                    });
                }
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    stdout_task.abort();
                    stderr_task.abort();

                    if spec.fail_closed {
                        return Err(HarnessError::HookExecutionFailed(format!(
                            "hook {:?} timed out after {}ms",
                            input.event, spec.timeout_ms
                        )));
                    }
                    tracing::warn!(
                        event = ?input.event,
                        timeout_ms = spec.timeout_ms,
                        "hook timed out (fail_open); continuing"
                    );
                    return Ok(HookOutcome {
                        action: HookAction::Continue,
                        reject_reason: None,
                        modified_payload: None,
                        stdout: String::new(),
                        stderr: format!("hook timed out after {}ms (fail_open)", spec.timeout_ms),
                        exit_code: None,
                    });
                }
            };

        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
        let exit_code = status.code();

        let parsed = parse_hook_outcome_json(&stdout);

        if status.success() {
            if let Some(mut outcome) = parsed {
                outcome.stdout = stdout;
                outcome.stderr = stderr;
                outcome.exit_code = exit_code;
                return Ok(outcome);
            }
            return Ok(HookOutcome {
                action: HookAction::Continue,
                reject_reason: None,
                modified_payload: None,
                stdout,
                stderr,
                exit_code,
            });
        }

        // 非ゼロ終了
        if let Some(mut outcome) = parsed
            && outcome.action == HookAction::Reject
        {
            outcome.stdout = stdout;
            outcome.stderr = stderr;
            outcome.exit_code = exit_code;
            if outcome.reject_reason.is_none() {
                outcome.reject_reason = Some(default_nonzero_reason(
                    input.event,
                    exit_code,
                    &outcome.stderr,
                ));
            }
            return Ok(outcome);
        }

        if spec.fail_closed {
            let reason = default_nonzero_reason(input.event, exit_code, &stderr);
            Ok(HookOutcome {
                action: HookAction::Reject,
                reject_reason: Some(reason),
                modified_payload: None,
                stdout,
                stderr,
                exit_code,
            })
        } else {
            tracing::warn!(
                event = ?input.event,
                exit_code = ?exit_code,
                "hook exited non-zero (fail_open); continuing"
            );
            Ok(HookOutcome {
                action: HookAction::Continue,
                reject_reason: None,
                modified_payload: None,
                stdout,
                stderr,
                exit_code,
            })
        }
    }
}

async fn read_bounded_and_drain<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut limited = (&mut reader).take(max_bytes);
    limited.read_to_end(&mut buf).await?;

    // パイプ満杯による子プロセスデッドロックを防ぐため、超過分はメモリ保持せず破棄ドレインする
    let mut sink = tokio::io::sink();
    let _ = tokio::io::copy(&mut reader, &mut sink).await;
    Ok(buf)
}

fn parse_hook_outcome_json(stdout: &str) -> Option<HookOutcome> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<HookOutcome>(trimmed).ok()
}

fn default_nonzero_reason(event: HookEventKind, exit_code: Option<i32>, stderr: &str) -> String {
    let detail = stderr.trim();
    if !detail.is_empty() {
        format!("hook {event:?} failed (exit={exit_code:?}): {detail}")
    } else {
        format!("hook {event:?} exited with non-zero status: {exit_code:?}")
    }
}

/// `on_stop_check` 評価結果に対するターンループ判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopCheckDecision {
    /// 完了を許可して `TurnFinished` を送出してよい。
    AllowStop,
    /// 差し戻し理由をフィードバックとして再推論を継続する。
    RetryWithFeedback { attempt: u32, reason: String },
    /// 最大差し戻し回数に到達したため強制停止する。
    MaxRetriesExceeded { last_reason: String },
}

/// `on_stop_check` 差し戻しループの回数制限コントローラ。
#[derive(Debug, Clone)]
pub struct StopCheckLoopController {
    max_retries: u32,
    retries_used: u32,
}

impl StopCheckLoopController {
    /// 最大差し戻し回数（既定 3）でコントローラを初期化する。
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            retries_used: 0,
        }
    }

    /// `on_stop_check` の結果を評価し、完了許可・差し戻し・上限超過のいずれかを返す。
    pub fn evaluate(&mut self, outcome: &HookOutcome) -> StopCheckDecision {
        if outcome.action != HookAction::Reject {
            return StopCheckDecision::AllowStop;
        }

        let reason = outcome
            .reject_reason
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "on_stop_check rejected turn completion".to_owned());

        if self.retries_used < self.max_retries {
            self.retries_used += 1;
            StopCheckDecision::RetryWithFeedback {
                attempt: self.retries_used,
                reason,
            }
        } else {
            StopCheckDecision::MaxRetriesExceeded {
                last_reason: reason,
            }
        }
    }

    /// 新規ターン開始時に使用済み差し戻し回数をリセットする。
    pub fn reset(&mut self) {
        self.retries_used = 0;
    }

    /// 使用済み差し戻し回数を返す。
    pub fn retries_used(&self) -> u32 {
        self.retries_used
    }

    /// 最大差し戻し回数を返す。
    pub fn max_retries(&self) -> u32 {
        self.max_retries
    }

    /// 残り差し戻し可能回数を返す。
    pub fn remaining_retries(&self) -> u32 {
        self.max_retries.saturating_sub(self.retries_used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_checkコントローラが最大回数まで差し戻し後に上限超過を返す() {
        let mut ctrl = StopCheckLoopController::new(2);
        let reject = HookOutcome {
            action: HookAction::Reject,
            reject_reason: Some("missing [VERIFIED]".to_owned()),
            modified_payload: None,
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(0),
        };

        assert_eq!(
            ctrl.evaluate(&reject),
            StopCheckDecision::RetryWithFeedback {
                attempt: 1,
                reason: "missing [VERIFIED]".to_owned()
            }
        );
        assert_eq!(
            ctrl.evaluate(&reject),
            StopCheckDecision::RetryWithFeedback {
                attempt: 2,
                reason: "missing [VERIFIED]".to_owned()
            }
        );
        assert_eq!(
            ctrl.evaluate(&reject),
            StopCheckDecision::MaxRetriesExceeded {
                last_reason: "missing [VERIFIED]".to_owned()
            }
        );

        let cont = HookOutcome {
            action: HookAction::Continue,
            reject_reason: None,
            modified_payload: None,
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(0),
        };
        assert_eq!(ctrl.evaluate(&cont), StopCheckDecision::AllowStop);
    }
}

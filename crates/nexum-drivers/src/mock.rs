//! テスト専用決定論的モックエージェントドライバー実装モジュール。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ExecutionTarget,
    NormalizedAgentEvent, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::security::validate_workspace_root;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

/// 決定論的モックドライバーの構成設定。
#[derive(Debug, Clone)]
pub struct MockDriverConfig {
    pub driver_id: String,
    pub display_name: String,
    /// 1 ターンあたりに送出する `TextDelta` チャンク数。
    pub chunks: usize,
    /// 各チャンク送出前の待機時間。
    pub chunk_delay: Duration,
    /// `ThoughtDelta` を送出するか。
    pub emit_thought: bool,
    /// ツール呼び出しイベント列（`ToolCallRequested` / `ToolCallOutputDelta` / `ToolCallCompleted`）を送出するか。
    pub emit_tool_call: bool,
    /// すべてのターンを強制的にエラー終了させるか。
    pub fail_all_turns: bool,
    /// この接頭辞で始まるプロンプトを受け取った際にエラー終了を模擬する。
    pub error_prompt_prefix: Option<String>,
    /// `check_availability` が利用可能を返すか。
    pub available: bool,
}

impl Default for MockDriverConfig {
    fn default() -> Self {
        Self {
            driver_id: "mock".to_owned(),
            display_name: "Mock Agent".to_owned(),
            chunks: 3,
            chunk_delay: Duration::from_millis(10),
            emit_thought: true,
            emit_tool_call: false,
            fail_all_turns: false,
            error_prompt_prefix: Some("[ERROR]".to_owned()),
            available: true,
        }
    }
}

/// 外部通信・課金なしで決定論的に動作するテスト専用モックドライバー。
#[derive(Debug, Clone)]
pub struct MockDriver {
    config: MockDriverConfig,
}

impl MockDriver {
    /// 既定設定で `MockDriver` を生成する。
    pub fn new() -> Self {
        Self::with_config(MockDriverConfig::default())
    }

    /// 明示的な構成で `MockDriver` を生成する。
    pub fn with_config(config: MockDriverConfig) -> Self {
        Self { config }
    }

    /// 現在の設定への参照を返す。
    pub fn config(&self) -> &MockDriverConfig {
        &self.config
    }
}

impl Default for MockDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentDriver for MockDriver {
    fn driver_id(&self) -> &str {
        &self.config.driver_id
    }

    fn display_name(&self) -> &str {
        &self.config.display_name
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: true,
            supports_fork_session: true,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::Mock,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        let available = self.config.available;
        Box::pin(async move {
            if available {
                DriverAvailability {
                    available: true,
                    resolved_command: Some("builtin:mock".to_owned()),
                    reason: None,
                }
            } else {
                DriverAvailability {
                    available: false,
                    resolved_command: None,
                    reason: Some("mock driver configured as unavailable".to_owned()),
                }
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let config = self.config.clone();
        Box::pin(async move {
            validate_local_target(&spec.target)?;
            if let Some(model) = spec.model_override.as_deref() {
                validate_cli_arg_value("model_override", model)?;
            }
            if let Some(resume_id) = spec.resume_external_id.as_deref() {
                validate_cli_arg_value("resume_external_id", resume_id)?;
            }

            let external_session_id = match (spec.resume_external_id, spec.fork_session) {
                (Some(existing), false) => existing,
                (Some(existing), true) => format!("{existing}-fork"),
                (None, _) => format!("mock-ext-{}", spec.session_id),
            };

            let _ = event_tx
                .send(NormalizedAgentEvent::ExternalSessionBound {
                    external_session_id: external_session_id.clone(),
                })
                .await;

            let session = MockLiveSession {
                config,
                external_session_id,
                event_tx,
                state: Arc::new(Mutex::new(MockSessionState {
                    is_shutdown: false,
                    next_turn_seq: 0,
                    active_turn: None,
                })),
            };
            Ok(Arc::new(session) as Arc<dyn LiveSession>)
        })
    }
}

struct ActiveMockTurn {
    turn_seq: u64,
    finishing: Arc<AtomicBool>,
    cancel_tx: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

struct MockSessionState {
    is_shutdown: bool,
    next_turn_seq: u64,
    active_turn: Option<ActiveMockTurn>,
}

struct MockLiveSession {
    config: MockDriverConfig,
    external_session_id: String,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    state: Arc<Mutex<MockSessionState>>,
}

impl LiveSession for MockLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some(self.external_session_id.clone())
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let mut guard = loop {
                let mut guard = self.state.lock().await;
                if guard.is_shutdown {
                    return Err(DriverError::InvalidState(
                        "mock session is already shut down".to_owned(),
                    ));
                }
                let finished_turn = if let Some(active) = guard.active_turn.as_ref() {
                    if active.finishing.load(Ordering::SeqCst) || active.handle.is_finished() {
                        guard.active_turn.take()
                    } else {
                        return Err(DriverError::InvalidState(
                            "a turn is already running in this mock session".to_owned(),
                        ));
                    }
                } else {
                    None
                };
                if let Some(turn) = finished_turn {
                    drop(guard);
                    let _ = turn.handle.await;
                    continue;
                }
                break guard;
            };

            guard.next_turn_seq += 1;
            let turn_seq = guard.next_turn_seq;
            let finishing = Arc::new(AtomicBool::new(false));
            let finishing_for_task = Arc::clone(&finishing);
            let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
            let config = self.config.clone();
            let event_tx = self.event_tx.clone();
            let state = Arc::clone(&self.state);
            let turn_id = input.turn_id.clone();
            let prompt = input.prompt.clone();

            let _ = event_tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .await;

            let handle = tokio::spawn(async move {
                let should_fail = config.fail_all_turns
                    || config
                        .error_prompt_prefix
                        .as_deref()
                        .is_some_and(|prefix| prompt.starts_with(prefix));

                if should_fail {
                    let _ = event_tx
                        .send(NormalizedAgentEvent::SessionError {
                            code: "mock_error".to_owned(),
                            message: format!("simulated mock error for turn {turn_id}"),
                        })
                        .await;
                    finishing_for_task.store(true, Ordering::SeqCst);
                    let _ = event_tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id,
                            stop_reason: TurnStopReason::Error,
                        })
                        .await;
                    clear_active_turn(&state, turn_seq).await;
                    return;
                }

                if config.emit_thought {
                    let _ = event_tx
                        .send(NormalizedAgentEvent::ThoughtDelta {
                            turn_id: turn_id.clone(),
                            delta: format!("mock thinking about: {prompt}"),
                        })
                        .await;
                }

                if config.emit_tool_call {
                    let call_id = format!("mock-call-{turn_id}");
                    let _ = event_tx
                        .send(NormalizedAgentEvent::ToolCallRequested {
                            turn_id: turn_id.clone(),
                            call_id: call_id.clone(),
                            tool_name: "mock_tool".to_owned(),
                            arguments_json: serde_json::json!({ "prompt": prompt }).to_string(),
                        })
                        .await;
                    let _ = event_tx
                        .send(NormalizedAgentEvent::ToolCallOutputDelta {
                            turn_id: turn_id.clone(),
                            call_id: call_id.clone(),
                            delta: "mock tool output".to_owned(),
                        })
                        .await;
                    let _ = event_tx
                        .send(NormalizedAgentEvent::ToolCallCompleted {
                            turn_id: turn_id.clone(),
                            call_id,
                            is_error: false,
                            summary: Some("mock tool completed".to_owned()),
                        })
                        .await;
                }

                let total_chunks = config.chunks.max(1);
                for idx in 0..total_chunks {
                    if !config.chunk_delay.is_zero() {
                        tokio::select! {
                            biased;
                            _ = &mut cancel_rx => {
                                finishing_for_task.store(true, Ordering::SeqCst);
                                let _ = event_tx
                                    .send(NormalizedAgentEvent::TurnFinished {
                                        turn_id,
                                        stop_reason: TurnStopReason::Cancelled,
                                    })
                                    .await;
                                clear_active_turn(&state, turn_seq).await;
                                return;
                            }
                            () = tokio::time::sleep(config.chunk_delay) => {}
                        }
                    } else if cancel_rx.try_recv().is_ok() {
                        finishing_for_task.store(true, Ordering::SeqCst);
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id,
                                stop_reason: TurnStopReason::Cancelled,
                            })
                            .await;
                        clear_active_turn(&state, turn_seq).await;
                        return;
                    }

                    let delta = if idx + 1 == total_chunks {
                        format!("[chunk {}/{}] {}", idx + 1, total_chunks, prompt)
                    } else {
                        format!("[chunk {}/{}] ", idx + 1, total_chunks)
                    };
                    let _ = event_tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: turn_id.clone(),
                            delta,
                        })
                        .await;
                }

                let _ = event_tx
                    .send(NormalizedAgentEvent::UsageReported {
                        turn_id: Some(turn_id.clone()),
                        input_tokens: prompt.len() as u64,
                        output_tokens: (total_chunks as u64) * 16,
                    })
                    .await;
                finishing_for_task.store(true, Ordering::SeqCst);
                let _ = event_tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
                clear_active_turn(&state, turn_seq).await;
            });

            guard.active_turn = Some(ActiveMockTurn {
                turn_seq,
                finishing,
                cancel_tx: Some(cancel_tx),
                handle,
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let active = {
                let mut guard = self.state.lock().await;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                if !turn.finishing.load(Ordering::SeqCst)
                    && !turn.handle.is_finished()
                    && let Some(cancel_tx) = turn.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }
                let _ = turn.handle.await;
            }
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let active = {
                let mut guard = self.state.lock().await;
                guard.is_shutdown = true;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                if !turn.finishing.load(Ordering::SeqCst)
                    && !turn.handle.is_finished()
                    && let Some(cancel_tx) = turn.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }
                let _ = turn.handle.await;
            }
            Ok(())
        })
    }
}

async fn clear_active_turn(state: &Arc<Mutex<MockSessionState>>, turn_seq: u64) {
    let mut guard = state.lock().await;
    if guard
        .active_turn
        .as_ref()
        .is_some_and(|turn| turn.turn_seq == turn_seq)
    {
        guard.active_turn = None;
    }
}

fn validate_local_target(target: &ExecutionTarget) -> Result<(), DriverError> {
    match target {
        ExecutionTarget::Local { working_dir } => validate_workspace_root(Path::new(working_dir))
            .map(|_| ())
            .map_err(|err| DriverError::InvalidState(err.to_string())),
        ExecutionTarget::SshLease { target_id, .. } => Err(DriverError::UnsupportedTarget(
            format!("ssh_lease target '{target_id}' is not supported by mock driver"),
        )),
    }
}

fn validate_cli_arg_value(field: &str, value: &str) -> Result<(), DriverError> {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(DriverError::InvalidState(format!(
            "invalid {field}: must be non-empty, not start with '-', and contain no control or whitespace characters"
        )));
    }
    Ok(())
}

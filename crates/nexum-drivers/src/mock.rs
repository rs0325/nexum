//! テスト専用決定論的モックエージェントドライバー実装モジュール。

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, AuthLayer,
    DriverAvailability, DriverCapabilities, DriverTurnInput, ExecutionTarget, NormalizedAgentEvent,
    TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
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
    /// ターン内でツール承認（`ToolApproval`）待機を発生させるか。
    pub require_approval: bool,
    /// ターン内で確認質問（`ClarificationQuestion`）待機を発生させるか。
    pub require_question: bool,
    /// ターン内で秘密情報入力（`SecretInput`）待機を発生させるか。
    pub require_secret: bool,
    /// 単体・統合テスト用に `tracked_pids()` から返却する OS PID 一覧。
    pub tracked_pids: Vec<u32>,
    /// 実行中ターンへの途中ステアリング（`steer_turn`）をサポートするか。
    pub supports_mid_turn_steer: bool,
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
            require_approval: false,
            require_question: false,
            require_secret: false,
            tracked_pids: Vec::new(),
            supports_mid_turn_steer: false,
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
            supports_mid_turn_steer: self.config.supports_mid_turn_steer,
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
                pending_attentions: Arc::new(std::sync::Mutex::new(HashMap::new())),
                is_shutdown: Arc::new(AtomicBool::new(false)),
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

type PendingMockAttentionMap = Arc<std::sync::Mutex<HashMap<String, PendingMockAttention>>>;

struct PendingMockAttention {
    kind: AttentionKind,
    valid_option_ids: Vec<String>,
    tx: oneshot::Sender<AttentionDecision>,
}

struct ActiveMockTurn {
    turn_seq: u64,
    finishing: Arc<AtomicBool>,
    steered_prompts: Arc<std::sync::Mutex<VecDeque<String>>>,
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
    pending_attentions: PendingMockAttentionMap,
    is_shutdown: Arc<AtomicBool>,
    state: Arc<Mutex<MockSessionState>>,
}

impl LiveSession for MockLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some(self.external_session_id.clone())
    }

    fn tracked_pids(&self) -> Vec<u32> {
        if self.is_shutdown.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.config
            .tracked_pids
            .iter()
            .copied()
            .filter(|&pid| pid != 0)
            .collect()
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
            let steered_prompts = Arc::new(std::sync::Mutex::new(VecDeque::new()));
            let steered_prompts_for_task = Arc::clone(&steered_prompts);
            let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
            let config = self.config.clone();
            let event_tx = self.event_tx.clone();
            let pending_attentions = Arc::clone(&self.pending_attentions);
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

                if let Some(attention_kind) = detect_mock_attention_scenario(&config, &prompt) {
                    let outcome = run_mock_attention_scenario(
                        attention_kind,
                        &turn_id,
                        &prompt,
                        &event_tx,
                        &pending_attentions,
                        &mut cancel_rx,
                    )
                    .await;

                    if outcome == TurnStopReason::Completed {
                        let _ = event_tx
                            .send(NormalizedAgentEvent::UsageReported {
                                turn_id: Some(turn_id.clone()),
                                input_tokens: prompt.len() as u64,
                                output_tokens: 16,
                                cached_input_tokens: None,
                                cache_creation_input_tokens: None,
                                cost_microdollars: None,
                            })
                            .await;
                    }
                    finishing_for_task.store(true, Ordering::SeqCst);
                    let _ = event_tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id,
                            stop_reason: outcome,
                        })
                        .await;
                    clear_active_turn(&state, turn_seq).await;
                    return;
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
                    drain_steered_prompts(&steered_prompts_for_task, &turn_id, &event_tx).await;
                }

                // `steer_turn` とターン終了の境界を `state` ロックで線形化し、
                // 受理済みプロンプトを取りこぼさず `TurnFinished` 前にすべて送出する。
                {
                    let _finish_guard = state.lock().await;
                    finishing_for_task.store(true, Ordering::SeqCst);
                }
                drain_steered_prompts(&steered_prompts_for_task, &turn_id, &event_tx).await;

                let _ = event_tx
                    .send(NormalizedAgentEvent::UsageReported {
                        turn_id: Some(turn_id.clone()),
                        input_tokens: prompt.len() as u64,
                        output_tokens: (total_chunks as u64) * 16,
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        cost_microdollars: None,
                    })
                    .await;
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
                steered_prompts,
                cancel_tx: Some(cancel_tx),
                handle,
            });
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if !self.config.supports_mid_turn_steer {
                return Err(DriverError::Unsupported(
                    "mid-turn steering is not supported by this mock driver".to_owned(),
                ));
            }
            let guard = self.state.lock().await;
            if guard.is_shutdown {
                return Err(DriverError::InvalidState(
                    "mock session is already shut down".to_owned(),
                ));
            }
            let Some(active) = guard.active_turn.as_ref() else {
                return Err(DriverError::InvalidState(
                    "no active turn running in mock session".to_owned(),
                ));
            };
            if active.finishing.load(Ordering::SeqCst) || active.handle.is_finished() {
                return Err(DriverError::InvalidState(
                    "active turn is already finishing in mock session".to_owned(),
                ));
            }
            active
                .steered_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(input.prompt);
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
            clear_all_pending_attentions(&self.pending_attentions);
            Ok(())
        })
    }

    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let pending = {
                let mut map = self
                    .pending_attentions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(entry) = map.get(attention_id) else {
                    return Err(DriverError::InvalidState(format!(
                        "no pending mock attention for attention_id '{attention_id}'"
                    )));
                };
                validate_mock_attention_decision(entry.kind, &entry.valid_option_ids, &decision)?;
                map.remove(attention_id).expect("entry just verified")
            };

            pending.tx.send(decision).map_err(|_| {
                DriverError::InvalidState(format!(
                    "mock attention '{attention_id}' is no longer waiting for a decision"
                ))
            })
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            self.is_shutdown.store(true, Ordering::Release);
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
            clear_all_pending_attentions(&self.pending_attentions);
            Ok(())
        })
    }
}

fn detect_mock_attention_scenario(
    config: &MockDriverConfig,
    prompt: &str,
) -> Option<AttentionKind> {
    if prompt.starts_with("[APPROVAL]") {
        Some(AttentionKind::ToolApproval)
    } else if prompt.starts_with("[QUESTION]") {
        Some(AttentionKind::ClarificationQuestion)
    } else if prompt.starts_with("[SECRET]") {
        Some(AttentionKind::SecretInput)
    } else if config.require_approval {
        Some(AttentionKind::ToolApproval)
    } else if config.require_question {
        Some(AttentionKind::ClarificationQuestion)
    } else if config.require_secret {
        Some(AttentionKind::SecretInput)
    } else {
        None
    }
}

fn validate_mock_attention_decision(
    kind: AttentionKind,
    valid_option_ids: &[String],
    decision: &AttentionDecision,
) -> Result<(), DriverError> {
    match kind {
        AttentionKind::ToolApproval => match decision {
            AttentionDecision::Approve
            | AttentionDecision::ApproveAlways
            | AttentionDecision::Deny { .. } => Ok(()),
            AttentionDecision::SelectOption { option_id }
                if valid_option_ids.iter().any(|id| id == option_id) =>
            {
                Ok(())
            }
            AttentionDecision::SelectOption { option_id } => Err(DriverError::InvalidState(
                format!("unknown mock approval option_id '{option_id}'"),
            )),
            AttentionDecision::TextResponse { .. } | AttentionDecision::SecretResponse { .. } => {
                Err(DriverError::InvalidState(
                    "text/secret response is incompatible with mock tool approval".to_owned(),
                ))
            }
        },
        AttentionKind::ClarificationQuestion => match decision {
            AttentionDecision::TextResponse { .. } | AttentionDecision::Deny { .. } => Ok(()),
            AttentionDecision::SelectOption { option_id }
                if valid_option_ids.iter().any(|id| id == option_id) =>
            {
                Ok(())
            }
            AttentionDecision::SelectOption { option_id } => Err(DriverError::InvalidState(
                format!("unknown mock question option_id '{option_id}'"),
            )),
            AttentionDecision::Approve
            | AttentionDecision::ApproveAlways
            | AttentionDecision::SecretResponse { .. } => Err(DriverError::InvalidState(
                "decision kind is incompatible with mock clarification question".to_owned(),
            )),
        },
        AttentionKind::SecretInput => match decision {
            AttentionDecision::SecretResponse { .. } | AttentionDecision::Deny { .. } => Ok(()),
            _ => Err(DriverError::InvalidState(
                "only secret_response or deny is accepted for mock secret input".to_owned(),
            )),
        },
        _ => Err(DriverError::InvalidState(
            "unsupported mock attention kind".to_owned(),
        )),
    }
}

async fn run_mock_attention_scenario(
    kind: AttentionKind,
    turn_id: &str,
    prompt: &str,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
    pending_attentions: &PendingMockAttentionMap,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> TurnStopReason {
    let attention_id = new_id("att");
    let call_id = format!("mock-approval-{turn_id}");

    let (title, reason, description, payload_json, options) = match kind {
        AttentionKind::ToolApproval => {
            let _ = event_tx
                .send(NormalizedAgentEvent::ToolCallRequested {
                    turn_id: turn_id.to_owned(),
                    call_id: call_id.clone(),
                    tool_name: "mock_sensitive_tool".to_owned(),
                    arguments_json: serde_json::json!({ "prompt": prompt }).to_string(),
                })
                .await;
            (
                "Tool approval required".to_owned(),
                "Mock tool execution requires user approval".to_owned(),
                Some("Approve or deny execution of mock_sensitive_tool.".to_owned()),
                Some(
                    serde_json::json!({ "call_id": call_id, "tool": "mock_sensitive_tool" })
                        .to_string(),
                ),
                vec![
                    AttentionOption {
                        option_id: "allow_once".to_owned(),
                        label: "Allow once".to_owned(),
                        description: None,
                        tone: AttentionOptionTone::ApproveOnce,
                    },
                    AttentionOption {
                        option_id: "allow_always".to_owned(),
                        label: "Allow always".to_owned(),
                        description: None,
                        tone: AttentionOptionTone::ApproveAlways,
                    },
                    AttentionOption {
                        option_id: "reject_once".to_owned(),
                        label: "Reject".to_owned(),
                        description: None,
                        tone: AttentionOptionTone::Deny,
                    },
                ],
            )
        }
        AttentionKind::ClarificationQuestion => (
            "Clarification question".to_owned(),
            "Mock agent needs clarification to proceed".to_owned(),
            Some("Choose an option or enter a free-form response.".to_owned()),
            Some(serde_json::json!({ "prompt": prompt }).to_string()),
            vec![
                AttentionOption {
                    option_id: "opt_1".to_owned(),
                    label: "Option 1".to_owned(),
                    description: None,
                    tone: AttentionOptionTone::Neutral,
                },
                AttentionOption {
                    option_id: "opt_2".to_owned(),
                    label: "Option 2".to_owned(),
                    description: None,
                    tone: AttentionOptionTone::Neutral,
                },
            ],
        ),
        AttentionKind::SecretInput => (
            "Secret input required".to_owned(),
            "Mock agent requires a secret credential".to_owned(),
            Some("Provide a secret value or deny the request.".to_owned()),
            None,
            Vec::new(),
        ),
        _ => return TurnStopReason::Error,
    };

    let valid_option_ids: Vec<String> = options.iter().map(|opt| opt.option_id.clone()).collect();
    let (decision_tx, decision_rx) = oneshot::channel::<AttentionDecision>();
    {
        let mut map = pending_attentions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(
            attention_id.clone(),
            PendingMockAttention {
                kind,
                valid_option_ids,
                tx: decision_tx,
            },
        );
    }

    let _ = event_tx
        .send(NormalizedAgentEvent::AttentionRequired {
            turn_id: turn_id.to_owned(),
            attention_id: attention_id.clone(),
            reason,
            kind: Some(kind),
            title: Some(title),
            description,
            payload_json,
            options,
        })
        .await;

    let decision = tokio::select! {
        biased;
        _ = cancel_rx => {
            pending_attentions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&attention_id);
            return TurnStopReason::Cancelled;
        }
        res = decision_rx => {
            match res {
                Ok(decision) => decision,
                Err(_) => {
                    pending_attentions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&attention_id);
                    return TurnStopReason::Cancelled;
                }
            }
        }
    };

    match kind {
        AttentionKind::ToolApproval => {
            let (is_error, outcome_text) = match decision {
                AttentionDecision::Approve => (false, "approved"),
                AttentionDecision::ApproveAlways => (false, "approved_always"),
                AttentionDecision::SelectOption { ref option_id } if option_id == "allow_once" => {
                    (false, "approved")
                }
                AttentionDecision::SelectOption { ref option_id }
                    if option_id == "allow_always" =>
                {
                    (false, "approved_always")
                }
                AttentionDecision::Deny { .. } | AttentionDecision::SelectOption { .. } => {
                    (true, "denied")
                }
                _ => (true, "denied"),
            };
            let _ = event_tx
                .send(NormalizedAgentEvent::ToolCallCompleted {
                    turn_id: turn_id.to_owned(),
                    call_id,
                    is_error,
                    summary: Some(outcome_text.to_owned()),
                })
                .await;
            let _ = event_tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: turn_id.to_owned(),
                    delta: outcome_text.to_owned(),
                })
                .await;
        }
        AttentionKind::ClarificationQuestion => {
            let delta = match decision {
                AttentionDecision::SelectOption { option_id } => {
                    format!("question_selected:{option_id}")
                }
                AttentionDecision::TextResponse { text } => format!("question_answered:{text}"),
                AttentionDecision::Deny { reason } => {
                    match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(trimmed) => format!("question_denied:{trimmed}"),
                        None => "question_denied".to_owned(),
                    }
                }
                _ => "question_denied".to_owned(),
            };
            let _ = event_tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: turn_id.to_owned(),
                    delta,
                })
                .await;
        }
        AttentionKind::SecretInput => {
            // 秘密情報（value）の平文は絶対に TextDelta・エラー・ログへ出力しない。
            let delta = match decision {
                AttentionDecision::SecretResponse { value } => {
                    format!("secret_accepted=true (len={})", value.len())
                }
                AttentionDecision::Deny { .. } => "secret_denied".to_owned(),
                _ => "secret_denied".to_owned(),
            };
            let _ = event_tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: turn_id.to_owned(),
                    delta,
                })
                .await;
        }
        _ => {}
    }

    TurnStopReason::Completed
}

async fn drain_steered_prompts(
    queue: &Arc<std::sync::Mutex<VecDeque<String>>>,
    turn_id: &str,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
) {
    let drained: Vec<String> = {
        let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain(..).collect()
    };
    for steered_prompt in drained {
        let _ = event_tx
            .send(NormalizedAgentEvent::TextDelta {
                turn_id: turn_id.to_owned(),
                delta: format!("[steered] {steered_prompt}"),
            })
            .await;
    }
}

fn clear_all_pending_attentions(pending_attentions: &PendingMockAttentionMap) {
    let mut map = pending_attentions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mockドライバーがtracked_pidsを返しshutdown後にクリアする() {
        let driver = MockDriver::with_config(MockDriverConfig {
            tracked_pids: vec![4242, 0, 9999],
            ..MockDriverConfig::default()
        });
        let workdir = std::env::temp_dir();
        let (tx, _rx) = mpsc::channel(16);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_mock_pid".to_owned(),
                    driver_id: "mock".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: workdir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: nexum_contracts::PermissionMode::default(),
                },
                tx,
            )
            .await
            .expect("start mock session");

        assert_eq!(session.tracked_pids(), vec![4242, 9999]);
        session.shutdown().await.expect("shutdown mock session");
        assert!(session.tracked_pids().is_empty());
    }

    #[tokio::test]
    async fn mockドライバーの途中ステアリング対応と非対応およびidleエラーを検証する() {
        let workdir = std::env::temp_dir().to_string_lossy().into_owned();

        // 既定設定（supports_mid_turn_steer = false）は Unsupported を返す。
        let unsupported_driver = MockDriver::new();
        assert!(!unsupported_driver.capabilities().supports_mid_turn_steer);
        let (tx_u, _rx_u) = mpsc::channel(16);
        let sess_u = unsupported_driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_mock_steer_unsupported".to_owned(),
                    driver_id: "mock".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: workdir.clone(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: nexum_contracts::PermissionMode::default(),
                },
                tx_u,
            )
            .await
            .expect("start unsupported mock session");
        let err = sess_u
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_1".to_owned(),
                prompt: "follow up".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect_err("default mock driver must reject steer_turn");
        assert!(matches!(err, DriverError::Unsupported(_)));
        sess_u.shutdown().await.expect("shutdown unsupported");

        // supports_mid_turn_steer = true: 実行中ターンなしは InvalidState、実行中は TextDelta 送出。
        let driver = MockDriver::with_config(MockDriverConfig {
            chunks: 4,
            chunk_delay: Duration::from_millis(25),
            supports_mid_turn_steer: true,
            ..MockDriverConfig::default()
        });
        assert!(driver.capabilities().supports_mid_turn_steer);
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_mock_steer_ok".to_owned(),
                    driver_id: "mock".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: workdir,
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: nexum_contracts::PermissionMode::default(),
                },
                tx,
            )
            .await
            .expect("start steerable mock session");

        let idle_err = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_none".to_owned(),
                prompt: "too early".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect_err("steer without active turn must return InvalidState");
        assert!(matches!(idle_err, DriverError::InvalidState(_)));

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer".to_owned(),
                prompt: "initial prompt".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("start turn");

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer".to_owned(),
                prompt: "mid-turn addition".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("steer active turn");

        let mut text_deltas = Vec::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                NormalizedAgentEvent::TextDelta { delta, .. } => text_deltas.push(delta),
                NormalizedAgentEvent::TurnFinished { stop_reason, .. } => {
                    assert_eq!(stop_reason, TurnStopReason::Completed);
                    break;
                }
                _ => {}
            }
        }
        assert!(
            text_deltas
                .iter()
                .any(|d| d == "[steered] mid-turn addition"),
            "expected steered text delta, got: {text_deltas:?}"
        );
        session.shutdown().await.expect("shutdown steerable");
    }
}

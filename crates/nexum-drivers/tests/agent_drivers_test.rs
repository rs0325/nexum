//! `AcpDriver`・`ClaudeCliDriver`・`MockDriver` の決定論的統合テスト。
//!
//! 外部ネットワークや商用 CLI を一切呼び出さず、`tests/fixtures/mock_agent_cli.rs` を
//! `rustc` で 1 回だけ一時バイナリへコンパイルしてサブプロセス通信を検証する。

use std::ffi::OsString;
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, AuthLayer,
    DriverTurnInput, ExecutionTarget, LeaseToken, NormalizedAgentEvent, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, DriverError, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::presets::{DriverProtocol, load_builtin_external_agents};
use nexum_drivers::acp::AcpDriver;
use nexum_drivers::claude::ClaudeCliDriver;
use nexum_drivers::codex_app_server::CodexAppServerDriver;
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use tokio::sync::mpsc;

static MOCK_CLI_BIN: OnceLock<PathBuf> = OnceLock::new();
static ENV_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn mock_cli_binary() -> &'static Path {
    MOCK_CLI_BIN
        .get_or_init(|| {
            let src = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
                .join("mock_agent_cli.rs");
            let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("nexum-drivers-mock-cli-{}", std::process::id()));
            fs::create_dir_all(&out_dir).expect("create target tmpdir for mock cli");
            let bin_name = if cfg!(windows) {
                "mock_agent_cli.exe"
            } else {
                "mock_agent_cli"
            };
            let out_bin = out_dir.join(bin_name);
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
            let output = Command::new(&rustc)
                .arg("--edition")
                .arg("2021")
                .arg(&src)
                .arg("-o")
                .arg(&out_bin)
                .output()
                .expect("failed to invoke rustc for mock_agent_cli");
            assert!(
                output.status.success(),
                "rustc failed to compile mock_agent_cli.rs:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            out_bin
        })
        .as_path()
}

struct TempWorkdir {
    path: PathBuf,
}

impl Deref for TempWorkdir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for TempWorkdir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkdir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn make_temp_workdir(label: &str) -> TempWorkdir {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("nexum-drv-{label}-{}", new_id("ws")));
    fs::create_dir_all(&dir).expect("create temp workdir");
    TempWorkdir { path: dir }
}

fn local_spec(driver_id: &str, workdir: &Path) -> SessionStartSpec {
    SessionStartSpec {
        reasoning_effort: None,
        session_id: new_id("sess"),
        driver_id: driver_id.to_owned(),
        target: ExecutionTarget::Local {
            working_dir: workdir.to_string_lossy().into_owned(),
        },
        resume_external_id: None,
        fork_session: false,
        model_override: None,
        harness_name: None,
        harness_role: None,
        permission_mode: nexum_contracts::PermissionMode::default(),
    }
}

async fn collect_until_turn_finished(
    rx: &mut mpsc::Receiver<NormalizedAgentEvent>,
    target_turn_id: &str,
) -> (Vec<NormalizedAgentEvent>, TurnStopReason) {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for agent event")
            .expect("event channel closed before TurnFinished");
        if let NormalizedAgentEvent::TurnFinished {
            ref turn_id,
            stop_reason,
        } = event
            && turn_id == target_turn_id
        {
            events.push(event);
            return (events, stop_reason);
        }
        events.push(event);
    }
}

async fn wait_for_text_delta_containing(
    rx: &mut mpsc::Receiver<NormalizedAgentEvent>,
    needle: &str,
) -> Vec<NormalizedAgentEvent> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for TextDelta")
            .expect("event channel closed unexpectedly");
        let matched = matches!(
            &event,
            NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains(needle)
        );
        events.push(event);
        if matched {
            return events;
        }
    }
}

fn collect_text(events: &[NormalizedAgentEvent]) -> String {
    let mut text = String::new();
    for event in events {
        if let NormalizedAgentEvent::TextDelta { delta, .. } = event {
            text.push_str(delta);
        }
    }
    text
}

struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for (key, val) in vars {
            saved.push(((*key).to_owned(), std::env::var_os(key)));
            // SAFETY: ENV_MUTEX によりテストプロセス内の環境変数変更は直列化されている。
            unsafe {
                std::env::set_var(key, val);
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, orig) in self.saved.drain(..) {
            // SAFETY: ENV_MUTEX 保持中に元の値へ復元する。
            unsafe {
                match orig {
                    Some(v) => std::env::set_var(&key, v),
                    None => std::env::remove_var(&key),
                }
            }
        }
    }
}

#[tokio::test]
async fn acpドライバーがv1接続とストリーミングと複数ターンとキャンセルと終了を実行できる() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("acp-e2e");
    let driver = AcpDriver::new(
        "acp:mock",
        "Mock ACP",
        mock_cli_binary().to_string_lossy().into_owned(),
        vec!["--mode".to_owned(), "acp".to_owned()],
    );
    assert_eq!(driver.capabilities().auth_layer, AuthLayer::PlanCli);

    let (tx, mut rx) = mpsc::channel(128);
    let session = driver
        .start_session(local_spec("acp:mock", &workdir), tx)
        .await
        .expect("start acp session");

    assert_eq!(
        session.external_session_id().as_deref(),
        Some("acp-sess-001")
    );

    // 1 ターン目: 思考・ツール呼び出し・複数テキストチャンク・使用量・正常完了
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn-1".to_owned(),
            prompt: "hello acp".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn 1");

    let (events1, stop1) = collect_until_turn_finished(&mut rx, "turn-1").await;
    assert_eq!(stop1, TurnStopReason::Completed);
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ExternalSessionBound {
            external_session_id
        } if external_session_id == "acp-sess-001"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ThoughtDelta { turn_id, delta }
            if turn_id == "turn-1" && delta.contains("hello acp")
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ToolCallRequested {
            turn_id,
            call_id,
            tool_name,
            ..
        } if turn_id == "turn-1" && call_id == "tc-1" && tool_name == "read_file"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ToolCallOutputDelta {
            turn_id,
            call_id,
            delta
        } if turn_id == "turn-1" && call_id == "tc-1" && delta == "tool-output-1"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ToolCallCompleted {
            turn_id,
            call_id,
            is_error: false,
            summary: Some(summary)
        } if turn_id == "turn-1" && call_id == "tc-1" && summary == "tool-done"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::UsageReported {
            turn_id: Some(turn_id),
            input_tokens: 42,
            ..
        } if turn_id == "turn-1"
    )));
    assert_eq!(collect_text(&events1), "acp-chunk-1 acp-chunk-2:hello acp");

    // 2 ターン目
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn-2".to_owned(),
            prompt: "second turn".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn 2");
    let (events2, stop2) = collect_until_turn_finished(&mut rx, "turn-2").await;
    assert_eq!(stop2, TurnStopReason::Completed);
    assert_eq!(
        collect_text(&events2),
        "acp-chunk-1 acp-chunk-2:second turn"
    );

    // 3 ターン目: 遅延モードで cancel_turn
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn-3".to_owned(),
            prompt: "SLOW_CANCEL".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send slow turn");
    let _ = wait_for_text_delta_containing(&mut rx, "slow-start").await;
    session.cancel_turn().await.expect("cancel acp turn");
    let (events3, stop3) = collect_until_turn_finished(&mut rx, "turn-3").await;
    assert_eq!(stop3, TurnStopReason::Cancelled);
    let finished_count = events3
        .iter()
        .filter(|e| matches!(e, NormalizedAgentEvent::TurnFinished { .. }))
        .count();
    assert_eq!(finished_count, 1);

    // shutdown 後の send_turn は拒否される
    session.shutdown().await.expect("shutdown acp session");
    let err = session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn-after-shutdown".to_owned(),
            prompt: "should fail".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect_err("send_turn after shutdown must fail");
    assert!(matches!(err, DriverError::InvalidState(_)));

    // session/load による再開確認
    let (tx_resume, mut rx_resume) = mpsc::channel(64);
    let mut resume_spec = local_spec("acp:mock", &workdir);
    resume_spec.resume_external_id = Some("acp-resumed-777".to_owned());
    let resumed = driver
        .start_session(resume_spec, tx_resume)
        .await
        .expect("start resumed acp session");
    assert_eq!(
        resumed.external_session_id().as_deref(),
        Some("acp-resumed-777")
    );
    let bound = rx_resume.recv().await.expect("bound event");
    assert_eq!(
        bound,
        NormalizedAgentEvent::ExternalSessionBound {
            external_session_id: "acp-resumed-777".to_owned()
        }
    );
    resumed.shutdown().await.expect("shutdown resumed session");
}

#[tokio::test]
async fn claudeドライバーがストリーミングとresume継続と初回fork指定を正しく扱う() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("claude-e2e");
    let driver = ClaudeCliDriver::new(
        "claude-cli",
        "Mock Claude CLI",
        mock_cli_binary().to_string_lossy().into_owned(),
        vec!["--mode".to_owned(), "claude".to_owned()],
    );

    let (tx, mut rx) = mpsc::channel(128);
    let session = driver
        .start_session(local_spec("claude-cli", &workdir), tx)
        .await
        .expect("start claude session");
    assert_eq!(session.external_session_id(), None);

    // 1 ターン目: stream-json ストリーミング・重複防止・tool_result・UsageReported・完了
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "c-turn-1".to_owned(),
            prompt: "hello claude".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send claude turn 1");

    let (events1, stop1) = collect_until_turn_finished(&mut rx, "c-turn-1").await;
    assert_eq!(stop1, TurnStopReason::Completed);
    assert_eq!(
        session.external_session_id().as_deref(),
        Some("claude-sess-001")
    );
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ExternalSessionBound {
            external_session_id
        } if external_session_id == "claude-sess-001"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ThoughtDelta { delta, .. } if delta == "claude-thought"
    )));
    let tool_req_count = events1
        .iter()
        .filter(|e| matches!(e, NormalizedAgentEvent::ToolCallRequested { call_id, .. } if call_id == "toolu_1"))
        .count();
    assert_eq!(
        tool_req_count, 1,
        "tool_use must not be duplicated by assistant frame"
    );
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ToolCallCompleted {
            call_id,
            is_error: false,
            summary: Some(summary),
            ..
        } if call_id == "toolu_1" && summary == "file-ok"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::UsageReported {
            turn_id: Some(turn_id),
            input_tokens: 120,
            output_tokens: 45,
            ..
        } if turn_id == "c-turn-1"
    )));
    assert_eq!(
        collect_text(&events1),
        "claude-chunk-1 claude-chunk-2:hello claude",
        "assistant frame must not duplicate already-streamed text"
    );

    // 2 ターン目: --resume claude-sess-001 が付与されること
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "c-turn-2".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send claude turn 2");
    let (events2, stop2) = collect_until_turn_finished(&mut rx, "c-turn-2").await;
    assert_eq!(stop2, TurnStopReason::Completed);
    let args2 = collect_text(&events2);
    assert!(
        args2.contains("--resume claude-sess-001"),
        "expected --resume in turn 2 args, got: {args2}"
    );
    assert!(!args2.contains("--fork-session"));
    session.shutdown().await.expect("shutdown claude session");

    // フォーク再開: 初回ターンのみ --fork-session が付き、2 ターン目には付かない
    let (tx_fork, mut rx_fork) = mpsc::channel(128);
    let mut fork_spec = local_spec("claude-cli", &workdir);
    fork_spec.resume_external_id = Some("base-sess-42".to_owned());
    fork_spec.fork_session = true;
    let fork_session = driver
        .start_session(fork_spec, tx_fork)
        .await
        .expect("start forked claude session");
    assert_eq!(
        fork_session.external_session_id().as_deref(),
        Some("base-sess-42")
    );

    fork_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "fork-1".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send fork turn 1");
    let (f_events1, f_stop1) = collect_until_turn_finished(&mut rx_fork, "fork-1").await;
    assert_eq!(f_stop1, TurnStopReason::Completed);
    let f_args1 = collect_text(&f_events1);
    assert!(f_args1.contains("--resume base-sess-42"), "got: {f_args1}");
    assert!(f_args1.contains("--fork-session"), "got: {f_args1}");
    assert_eq!(
        fork_session.external_session_id().as_deref(),
        Some("base-sess-42-forked")
    );

    fork_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "fork-2".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send fork turn 2");
    let (f_events2, f_stop2) = collect_until_turn_finished(&mut rx_fork, "fork-2").await;
    assert_eq!(f_stop2, TurnStopReason::Completed);
    let f_args2 = collect_text(&f_events2);
    assert!(
        f_args2.contains("--resume base-sess-42-forked"),
        "got: {f_args2}"
    );
    assert!(
        !f_args2.contains("--fork-session"),
        "second turn must not pass --fork-session, got: {f_args2}"
    );
    fork_session
        .shutdown()
        .await
        .expect("shutdown fork session");
}

#[tokio::test]
async fn claudeドライバーの複合終了判定3パターンとキャンセル後のsession_id保持を検証する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("claude-err-cancel");
    let driver = ClaudeCliDriver::new(
        "claude-cli",
        "Mock Claude CLI",
        mock_cli_binary().to_string_lossy().into_owned(),
        vec!["--mode".to_owned(), "claude".to_owned()],
    );

    let (tx, mut rx) = mpsc::channel(128);
    let session = driver
        .start_session(local_spec("claude-cli", &workdir), tx)
        .await
        .expect("start claude session");

    // (a) 非ゼロ終了
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "err-nonzero".to_owned(),
            prompt: "NONZERO_EXIT".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send nonzero turn");
    let (ev_a, stop_a) = collect_until_turn_finished(&mut rx, "err-nonzero").await;
    assert_eq!(stop_a, TurnStopReason::Error);
    assert!(ev_a.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::SessionError { code, .. } if code == "claude_cli_nonzero_exit"
    )));

    // (b) exit 0 だが type: result 未着
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "err-missing".to_owned(),
            prompt: "MISSING_RESULT".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send missing-result turn");
    let (ev_b, stop_b) = collect_until_turn_finished(&mut rx, "err-missing").await;
    assert_eq!(stop_b, TurnStopReason::Error);
    assert!(ev_b.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::SessionError { code, .. } if code == "claude_cli_missing_result"
    )));

    // (c) is_error: true
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "err-result".to_owned(),
            prompt: "RESULT_ERROR".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send result-error turn");
    let (ev_c, stop_c) = collect_until_turn_finished(&mut rx, "err-result").await;
    assert_eq!(stop_c, TurnStopReason::Error);
    assert!(ev_c.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::SessionError { code, message }
            if code == "claude_cli_result_error" && message.contains("simulated claude failure")
    )));

    // キャンセル時に TurnFinished(Cancelled) となり external_session_id が保持され次ターンで --resume 継続できる
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "cancel-turn".to_owned(),
            prompt: "SLOW_CANCEL".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send slow cancel turn");
    let _ = wait_for_text_delta_containing(&mut rx, "slow-claude-start").await;
    session.cancel_turn().await.expect("cancel claude turn");
    let (ev_cancel, stop_cancel) = collect_until_turn_finished(&mut rx, "cancel-turn").await;
    assert_eq!(stop_cancel, TurnStopReason::Cancelled);
    assert_eq!(
        ev_cancel
            .iter()
            .filter(|e| matches!(e, NormalizedAgentEvent::TurnFinished { .. }))
            .count(),
        1
    );
    assert_eq!(
        session.external_session_id().as_deref(),
        Some("claude-sess-001")
    );

    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "after-cancel".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn after cancel");
    let (ev_after, stop_after) = collect_until_turn_finished(&mut rx, "after-cancel").await;
    assert_eq!(stop_after, TurnStopReason::Completed);
    assert!(
        collect_text(&ev_after).contains("--resume claude-sess-001"),
        "expected preserved --resume after cancel, got: {}",
        collect_text(&ev_after)
    );

    session.shutdown().await.expect("shutdown session");
}

#[tokio::test]
async fn 定額プランcli起動時に従量apiキーとnexum環境変数がacpとclaude双方で除去される() {
    let _env_write = ENV_LOCK.write().await;
    let _guard = EnvGuard::set(&[
        ("ANTHROPIC_API_KEY", "dummy-anthropic-key"),
        ("OPENAI_API_KEY", "dummy-openai-key"),
        ("GEMINI_API_KEY", "dummy-gemini-key"),
        ("NEXUM_SECRET_TEST", "dummy-nexum-secret"),
    ]);

    let workdir = make_temp_workdir("env-isolation");
    let bin = mock_cli_binary().to_string_lossy().into_owned();

    // ACP ドライバー検査
    let acp = AcpDriver::new(
        "acp:env-audit",
        "ACP Env Audit",
        bin.clone(),
        vec!["--mode".to_owned(), "acp".to_owned()],
    );
    let (tx_acp, mut rx_acp) = mpsc::channel(64);
    let acp_session = acp
        .start_session(local_spec("acp:env-audit", &workdir), tx_acp)
        .await
        .expect("start acp env session");
    acp_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "acp-env".to_owned(),
            prompt: "ENV_AUDIT".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send acp env audit");
    let (acp_events, acp_stop) = collect_until_turn_finished(&mut rx_acp, "acp-env").await;
    assert_eq!(acp_stop, TurnStopReason::Completed);
    assert_eq!(collect_text(&acp_events), "ENV_OK");
    acp_session.shutdown().await.expect("shutdown acp");

    // Claude CLI ドライバー検査
    let claude = ClaudeCliDriver::new(
        "claude:env-audit",
        "Claude Env Audit",
        bin,
        vec!["--mode".to_owned(), "claude".to_owned()],
    );
    let (tx_claude, mut rx_claude) = mpsc::channel(64);
    let claude_session = claude
        .start_session(local_spec("claude:env-audit", &workdir), tx_claude)
        .await
        .expect("start claude env session");
    claude_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "claude-env".to_owned(),
            prompt: "ENV_AUDIT".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send claude env audit");
    let (claude_events, claude_stop) =
        collect_until_turn_finished(&mut rx_claude, "claude-env").await;
    assert_eq!(claude_stop, TurnStopReason::Completed);
    assert_eq!(collect_text(&claude_events), "ENV_OK");
    claude_session.shutdown().await.expect("shutdown claude");
}

#[tokio::test]
async fn mockドライバーの並列ストリーミングとキャンセルとエラー模擬および境界検証() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("mock-boundary");
    let mock = MockDriver::with_config(MockDriverConfig {
        chunks: 4,
        chunk_delay: Duration::from_millis(15),
        emit_thought: true,
        emit_tool_call: true,
        ..MockDriverConfig::default()
    });
    assert_eq!(mock.capabilities().auth_layer, AuthLayer::Mock);
    assert!(mock.check_availability().await.available);

    // 複数セッション並列ストリーミング
    let (tx1, mut rx1) = mpsc::channel(64);
    let (tx2, mut rx2) = mpsc::channel(64);
    let s1 = mock
        .start_session(local_spec("mock", &workdir), tx1)
        .await
        .expect("start mock session 1");
    let s2 = mock
        .start_session(local_spec("mock", &workdir), tx2)
        .await
        .expect("start mock session 2");

    s1.send_turn(DriverTurnInput {
        reasoning_effort: None,
        turn_id: "m1".to_owned(),
        prompt: "alpha".to_owned(),
        permission_mode: nexum_contracts::PermissionMode::default(),
        attachments: Vec::new(),
    })
    .await
    .expect("send m1");
    s2.send_turn(DriverTurnInput {
        reasoning_effort: None,
        turn_id: "m2".to_owned(),
        prompt: "beta".to_owned(),
        permission_mode: nexum_contracts::PermissionMode::default(),
        attachments: Vec::new(),
    })
    .await
    .expect("send m2");

    let ((ev1, stop1), (ev2, stop2)) = tokio::join!(
        collect_until_turn_finished(&mut rx1, "m1"),
        collect_until_turn_finished(&mut rx2, "m2")
    );
    assert_eq!(stop1, TurnStopReason::Completed);
    assert_eq!(stop2, TurnStopReason::Completed);
    assert!(collect_text(&ev1).contains("alpha"));
    assert!(collect_text(&ev2).contains("beta"));

    // エラー模擬
    s1.send_turn(DriverTurnInput {
        reasoning_effort: None,
        turn_id: "m-err".to_owned(),
        prompt: "[ERROR] trigger".to_owned(),
        permission_mode: nexum_contracts::PermissionMode::default(),
        attachments: Vec::new(),
    })
    .await
    .expect("send error turn");
    let (ev_err, stop_err) = collect_until_turn_finished(&mut rx1, "m-err").await;
    assert_eq!(stop_err, TurnStopReason::Error);
    assert!(
        ev_err
            .iter()
            .any(|e| matches!(e, NormalizedAgentEvent::SessionError { .. }))
    );

    // キャンセル検証
    let slow_mock = MockDriver::with_config(MockDriverConfig {
        chunks: 20,
        chunk_delay: Duration::from_millis(40),
        ..MockDriverConfig::default()
    });
    let (tx_slow, mut rx_slow) = mpsc::channel(64);
    let slow_session = slow_mock
        .start_session(local_spec("mock", &workdir), tx_slow)
        .await
        .expect("start slow mock");
    slow_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "m-cancel".to_owned(),
            prompt: "slow".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send slow turn");
    let _ = wait_for_text_delta_containing(&mut rx_slow, "[chunk 1/20]").await;
    slow_session.cancel_turn().await.expect("cancel slow mock");
    let (_, stop_cancel) = collect_until_turn_finished(&mut rx_slow, "m-cancel").await;
    assert_eq!(stop_cancel, TurnStopReason::Cancelled);
    slow_session.shutdown().await.expect("shutdown slow mock");
    assert!(matches!(
        slow_session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "after-stop".to_owned(),
                prompt: "nope".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::InvalidState(_))
    ));

    // セキュリティ境界: ExecutionTarget::SshLease 拒否 & model_override 先頭 '-' 拒否
    let bin = mock_cli_binary().to_string_lossy().into_owned();
    let acp = AcpDriver::new("acp:sec", "ACP Sec", bin.clone(), vec![]);
    let claude = ClaudeCliDriver::new("claude:sec", "Claude Sec", bin, vec![]);

    assert!(acp.check_availability().await.available);
    assert!(claude.check_availability().await.available);

    let missing_acp = AcpDriver::new(
        "acp:missing",
        "Missing ACP",
        "nexum-nonexistent-binary-xyz-99999",
        vec![],
    );
    let missing_avail = missing_acp.check_availability().await;
    assert!(!missing_avail.available);
    assert!(missing_avail.resolved_command.is_none());

    let ssh_spec = SessionStartSpec {
        reasoning_effort: None,
        session_id: new_id("sess"),
        driver_id: "any".to_owned(),
        target: ExecutionTarget::SshLease {
            target_id: "ssh-1".to_owned(),
            os_user: "remote".to_owned(),
            working_dir: "/tmp".to_owned(),
            lease: LeaseToken {
                lease_id: "lease-1".to_owned(),
                lease_epoch: 1,
            },
        },
        resume_external_id: None,
        fork_session: false,
        model_override: None,
        harness_name: None,
        harness_role: None,
        permission_mode: nexum_contracts::PermissionMode::default(),
    };

    for drv in [
        &mock as &dyn AgentDriver,
        &acp as &dyn AgentDriver,
        &claude as &dyn AgentDriver,
    ] {
        let (tx_ssh, _rx_ssh) = mpsc::channel(8);
        let res = drv.start_session(ssh_spec.clone(), tx_ssh).await;
        assert!(
            matches!(res, Err(DriverError::UnsupportedTarget(_))),
            "expected UnsupportedTarget for {}",
            drv.driver_id()
        );

        let (tx_flag, _rx_flag) = mpsc::channel(8);
        let mut bad_model = local_spec(drv.driver_id(), &workdir);
        bad_model.model_override = Some("--malicious-flag".to_owned());
        let res_flag = drv.start_session(bad_model, tx_flag).await;
        assert!(
            matches!(res_flag, Err(DriverError::InvalidState(_))),
            "expected InvalidState for leading '-' model_override on {}",
            drv.driver_id()
        );
    }

    // 組み込みプリセットからの構築検証
    let presets = load_builtin_external_agents();
    for preset in presets {
        match preset.protocol {
            DriverProtocol::Acp => {
                let d = AcpDriver::from_preset(preset.clone());
                assert_eq!(d.driver_id(), preset.id);
                assert_eq!(d.capabilities().auth_layer, AuthLayer::PlanCli);
            }
            DriverProtocol::ClaudeCli => {
                let d = ClaudeCliDriver::from_preset(preset.clone());
                assert_eq!(d.driver_id(), preset.id);
                assert_eq!(d.capabilities().auth_layer, AuthLayer::PlanCli);
            }
            DriverProtocol::CodexAppServer => {
                let d = CodexAppServerDriver::from_preset(preset.clone());
                assert_eq!(d.driver_id(), preset.id);
                assert_eq!(d.capabilities().auth_layer, AuthLayer::PlanCli);
            }
        }
    }

    s1.shutdown().await.expect("shutdown s1");
    s2.shutdown().await.expect("shutdown s2");
}

#[tokio::test]
async fn turnfinished受信直後の即時連続send_turnが全3ドライバーで成功する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("rapid-turns");
    let bin = mock_cli_binary().to_string_lossy().into_owned();

    // MockDriver: chunk_delay = 0 で 5 ターン連続送信
    let mock = MockDriver::with_config(MockDriverConfig {
        chunks: 1,
        chunk_delay: Duration::ZERO,
        emit_thought: false,
        ..MockDriverConfig::default()
    });
    let (tx_m, mut rx_m) = mpsc::channel(64);
    let mock_session = mock
        .start_session(local_spec("mock", &workdir), tx_m)
        .await
        .expect("start mock session");
    for i in 0..5 {
        let tid = format!("mock-rapid-{i}");
        mock_session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: tid.clone(),
                prompt: format!("ping-{i}"),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("immediate next send_turn on mock must succeed");
        let (_, stop) = collect_until_turn_finished(&mut rx_m, &tid).await;
        assert_eq!(stop, TurnStopReason::Completed);
    }
    mock_session.shutdown().await.expect("shutdown mock");

    // ClaudeCliDriver: 3 ターン連続送信
    let claude = ClaudeCliDriver::new(
        "claude-rapid",
        "Claude Rapid",
        bin.clone(),
        vec!["--mode".to_owned(), "claude".to_owned()],
    );
    let (tx_c, mut rx_c) = mpsc::channel(64);
    let claude_session = claude
        .start_session(local_spec("claude-rapid", &workdir), tx_c)
        .await
        .expect("start claude session");
    for i in 0..3 {
        let tid = format!("claude-rapid-{i}");
        claude_session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: tid.clone(),
                prompt: format!("ping-{i}"),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("immediate next send_turn on claude must succeed");
        let (_, stop) = collect_until_turn_finished(&mut rx_c, &tid).await;
        assert_eq!(stop, TurnStopReason::Completed);
    }
    claude_session.shutdown().await.expect("shutdown claude");

    // AcpDriver: 5 ターン連続送信
    let acp = AcpDriver::new(
        "acp-rapid",
        "ACP Rapid",
        bin,
        vec!["--mode".to_owned(), "acp".to_owned()],
    );
    let (tx_a, mut rx_a) = mpsc::channel(64);
    let acp_session = acp
        .start_session(local_spec("acp-rapid", &workdir), tx_a)
        .await
        .expect("start acp session");
    for i in 0..5 {
        let tid = format!("acp-rapid-{i}");
        acp_session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: tid.clone(),
                prompt: format!("ping-{i}"),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("immediate next send_turn on acp must succeed");
        let (_, stop) = collect_until_turn_finished(&mut rx_a, &tid).await;
        assert_eq!(stop, TurnStopReason::Completed);
    }
    acp_session.shutdown().await.expect("shutdown acp");
}

#[tokio::test]
async fn claudeドライバーの即時終了brokenpipe時に実エラーを回収しstream_json拡張とmodel指定を正しく扱う()
 {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("claude-regression");
    let bin = mock_cli_binary().to_string_lossy().into_owned();

    // 1. 子が stdin 読取前に即終了（BrokenPipe）しても send_turn は成功し、
    //    子の stderr と非ゼロ終了ステータスを SessionError + TurnFinished(Error) で回収する。
    let early_exit_driver = ClaudeCliDriver::new(
        "claude-early-exit",
        "Claude Early Exit",
        bin.clone(),
        vec!["--mode".to_owned(), "claude-early-exit".to_owned()],
    );
    let (tx_early, mut rx_early) = mpsc::channel(32);
    let early_session = early_exit_driver
        .start_session(local_spec("claude-early-exit", &workdir), tx_early)
        .await
        .expect("start early-exit session");
    early_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "early-1".to_owned(),
            prompt: "x".repeat(256 * 1024),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send_turn must not fail synchronously on BrokenPipe");
    let (early_events, early_stop) = collect_until_turn_finished(&mut rx_early, "early-1").await;
    assert_eq!(early_stop, TurnStopReason::Error);
    assert!(early_events.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::SessionError { code, message }
            if code == "claude_cli_nonzero_exit" && message.contains("early exit real error reason")
    )));
    early_session.shutdown().await.expect("shutdown early");

    // 2. --model 指定とカスタムプリセット重複フラグフィルタ・input_json_delta 蓄積・
    //    assistant 後リセット・is_error 欠落エラーの検証
    let custom_driver = ClaudeCliDriver::new(
        "claude-custom",
        "Claude Custom",
        bin,
        vec![
            "--mode".to_owned(),
            "claude".to_owned(),
            "--model".to_owned(),
            "old-preset-model".to_owned(),
            "--resume".to_owned(),
            "old-preset-resume".to_owned(),
            "--fork-session".to_owned(),
        ],
    );
    let (tx_custom, mut rx_custom) = mpsc::channel(128);
    let mut spec = local_spec("claude-custom", &workdir);
    spec.model_override = Some("claude-sonnet-4-5".to_owned());
    spec.resume_external_id = Some("target-sess-99".to_owned());
    let custom_session = custom_driver
        .start_session(spec, tx_custom)
        .await
        .expect("start custom claude session");

    // プリセットの重複フラグが除去され動的フラグが適用されること
    custom_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "args-1".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send ARGS_ECHO");
    let (ev_args, stop_args) = collect_until_turn_finished(&mut rx_custom, "args-1").await;
    assert_eq!(stop_args, TurnStopReason::Completed);
    let echoed = collect_text(&ev_args);
    assert!(
        echoed.contains("--model claude-sonnet-4-5"),
        "got: {echoed}"
    );
    assert!(!echoed.contains("old-preset-model"), "got: {echoed}");
    assert!(echoed.contains("--resume target-sess-99"), "got: {echoed}");
    assert!(!echoed.contains("old-preset-resume"), "got: {echoed}");
    assert!(!echoed.contains("--fork-session"), "got: {echoed}");

    // input_json_delta 蓄積と assistant 後の streamed_text リセット
    custom_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "stream-tool-1".to_owned(),
            prompt: "STREAM_TOOL_AND_MULTI_STEP".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send STREAM_TOOL_AND_MULTI_STEP");
    let (ev_stream, stop_stream) =
        collect_until_turn_finished(&mut rx_custom, "stream-tool-1").await;
    assert_eq!(stop_stream, TurnStopReason::Completed);
    assert!(ev_stream.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ToolCallRequested {
            call_id,
            tool_name,
            arguments_json,
            ..
        } if call_id == "toolu_stream_1"
            && tool_name == "read_file"
            && arguments_json == r#"{"path":"README.md"}"#
    )));
    assert_eq!(
        collect_text(&ev_stream),
        "step-1-streamed step-2-non-streamed"
    );

    // is_error フィールド欠落時はエラー扱い
    custom_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "missing-is-error".to_owned(),
            prompt: "MISSING_IS_ERROR".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send MISSING_IS_ERROR");
    let (ev_missing_err, stop_missing_err) =
        collect_until_turn_finished(&mut rx_custom, "missing-is-error").await;
    assert_eq!(stop_missing_err, TurnStopReason::Error);
    assert!(ev_missing_err.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::SessionError { code, .. } if code == "claude_cli_result_error"
    )));

    custom_session.shutdown().await.expect("shutdown custom");
}

#[tokio::test]
async fn 空白含むmodel_overrideとresume_external_idを全3ドライバーが拒否する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("ws-reject");
    let bin = mock_cli_binary().to_string_lossy().into_owned();
    let mock = MockDriver::new();
    let acp = AcpDriver::new("acp:ws", "ACP WS", bin.clone(), vec![]);
    let claude = ClaudeCliDriver::new("claude:ws", "Claude WS", bin, vec![]);

    for drv in [
        &mock as &dyn AgentDriver,
        &acp as &dyn AgentDriver,
        &claude as &dyn AgentDriver,
    ] {
        let (tx_m, _rx_m) = mpsc::channel(8);
        let mut bad_model = local_spec(drv.driver_id(), &workdir);
        bad_model.model_override = Some("claude sonnet".to_owned());
        assert!(
            matches!(
                drv.start_session(bad_model, tx_m).await,
                Err(DriverError::InvalidState(_))
            ),
            "expected InvalidState for whitespace model_override on {}",
            drv.driver_id()
        );

        let (tx_r, _rx_r) = mpsc::channel(8);
        let mut bad_resume = local_spec(drv.driver_id(), &workdir);
        bad_resume.resume_external_id = Some("sess 123".to_owned());
        assert!(
            matches!(
                drv.start_session(bad_resume, tx_r).await,
                Err(DriverError::InvalidState(_))
            ),
            "expected InvalidState for whitespace resume_external_id on {}",
            drv.driver_id()
        );
    }
}

#[tokio::test]
async fn check_availabilityが空文字とディレクトリと拡張子なしシムを拒否する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("avail-strict");

    // 拡張子なしの POSIX シム相当ファイル（Windows では PATHEXT 外、Unix では実行ビットなし）
    let shim_path = workdir.join("claude-shim");
    fs::write(&shim_path, "#!/bin/sh\necho hi\n").expect("write shim file");

    let empty_cases = ["", "   "];
    for cmd in empty_cases {
        let acp = AcpDriver::new("acp:empty", "ACP Empty", cmd, vec![]);
        let claude = ClaudeCliDriver::new("claude:empty", "Claude Empty", cmd, vec![]);
        assert!(!acp.check_availability().await.available);
        assert!(!claude.check_availability().await.available);
    }

    // ディレクトリパスは拒否される
    let dir_str = workdir.to_string_lossy().into_owned();
    let acp_dir = AcpDriver::new("acp:dir", "ACP Dir", dir_str.clone(), vec![]);
    let claude_dir = ClaudeCliDriver::new("claude:dir", "Claude Dir", dir_str, vec![]);
    assert!(!acp_dir.check_availability().await.available);
    assert!(!claude_dir.check_availability().await.available);

    // 拡張子なしシム（非実行ファイル / PATHEXT 外）は拒否される
    let shim_str = shim_path.to_string_lossy().into_owned();
    let acp_shim = AcpDriver::new("acp:shim", "ACP Shim", shim_str.clone(), vec![]);
    let claude_shim = ClaudeCliDriver::new("claude:shim", "Claude Shim", shim_str, vec![]);
    assert!(!acp_shim.check_availability().await.available);
    assert!(!claude_shim.check_availability().await.available);
}

async fn wait_for_attention_required(
    rx: &mut mpsc::Receiver<NormalizedAgentEvent>,
    target_turn_id: &str,
) -> (
    String,
    Option<AttentionKind>,
    Option<String>,
    Option<String>,
    Vec<AttentionOption>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for AttentionRequired")
            .expect("event channel closed before AttentionRequired");
        if let NormalizedAgentEvent::AttentionRequired {
            turn_id,
            attention_id,
            kind,
            title,
            payload_json,
            options,
            ..
        } = event
            && turn_id == target_turn_id
        {
            return (attention_id, kind, title, payload_json, options);
        }
    }
}

#[tokio::test]
async fn acpドライバーの双方向承認ブリッジが承認と拒否と不正決定保護とキャンセルとタイムアウトを処理する()
 {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("acp-permission");
    let bin = mock_cli_binary().to_string_lossy().into_owned();
    let driver = AcpDriver::new(
        "acp:perm",
        "ACP Perm",
        bin.clone(),
        vec!["--mode".to_owned(), "acp".to_owned()],
    );

    let (tx, mut rx) = mpsc::channel(128);
    let session = driver
        .start_session(local_spec("acp:perm", &workdir), tx)
        .await
        .expect("start acp perm session");

    // 1. Approve (AllowOnce)
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-1".to_owned(),
            prompt: "[PERMISSION] allow once".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-1");
    let (att_id, kind, title, payload_json, options) =
        wait_for_attention_required(&mut rx, "perm-1").await;
    assert_eq!(kind, Some(AttentionKind::ToolApproval));
    assert_eq!(title.as_deref(), Some("run_shell_command"));
    assert!(
        payload_json
            .as_deref()
            .is_some_and(|p| p.contains("tc-perm-1") && p.contains("echo hi"))
    );
    assert_eq!(options.len(), 3);
    assert_eq!(options[0].tone, AttentionOptionTone::ApproveOnce);
    assert_eq!(options[1].tone, AttentionOptionTone::ApproveAlways);
    assert_eq!(options[2].tone, AttentionOptionTone::Deny);

    // 不適合決定（SecretResponse）は InvalidState を返すが Responder を喪失させない
    let bad_err = session
        .resolve_attention(
            &att_id,
            AttentionDecision::SecretResponse {
                value: "should-not-consume".to_owned(),
            },
        )
        .await
        .expect_err("SecretResponse must be rejected for ACP permission");
    assert!(matches!(bad_err, DriverError::InvalidState(_)));

    // 同じ attention_id へ Approve で再回答して完走できる
    session
        .resolve_attention(&att_id, AttentionDecision::Approve)
        .await
        .expect("resolve perm-1 with Approve");
    let (ev1, stop1) = collect_until_turn_finished(&mut rx, "perm-1").await;
    assert_eq!(stop1, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev1), "perm:selected:allow_once");

    // 2. ApproveAlways
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-2".to_owned(),
            prompt: "[PERMISSION] allow always".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-2");
    let (att_id2, ..) = wait_for_attention_required(&mut rx, "perm-2").await;
    session
        .resolve_attention(&att_id2, AttentionDecision::ApproveAlways)
        .await
        .expect("resolve perm-2 with ApproveAlways");
    let (ev2, stop2) = collect_until_turn_finished(&mut rx, "perm-2").await;
    assert_eq!(stop2, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev2), "perm:selected:allow_always");

    // 3. Deny (RejectOnce へ写像)
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-3".to_owned(),
            prompt: "[PERMISSION] deny".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-3");
    let (att_id3, ..) = wait_for_attention_required(&mut rx, "perm-3").await;
    session
        .resolve_attention(
            &att_id3,
            AttentionDecision::Deny {
                reason: Some("unsafe command".to_owned()),
            },
        )
        .await
        .expect("resolve perm-3 with Deny");
    let (ev3, stop3) = collect_until_turn_finished(&mut rx, "perm-3").await;
    assert_eq!(stop3, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev3), "perm:selected:reject_once");

    // 4. SelectOption
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-4".to_owned(),
            prompt: "[PERMISSION] select option".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-4");
    let (att_id4, ..) = wait_for_attention_required(&mut rx, "perm-4").await;
    session
        .resolve_attention(
            &att_id4,
            AttentionDecision::SelectOption {
                option_id: "reject_once".to_owned(),
            },
        )
        .await
        .expect("resolve perm-4 with SelectOption");
    let (ev4, stop4) = collect_until_turn_finished(&mut rx, "perm-4").await;
    assert_eq!(stop4, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev4), "perm:selected:reject_once");

    // 5. 承認待ち中の cancel_turn でハングせず Cancelled 終了する
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-cancel".to_owned(),
            prompt: "[PERMISSION] cancel while waiting".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-cancel");
    let (att_cancel_id, ..) = wait_for_attention_required(&mut rx, "perm-cancel").await;
    session
        .cancel_turn()
        .await
        .expect("cancel_turn during pending permission");
    let (_ev_cancel, stop_cancel) = collect_until_turn_finished(&mut rx, "perm-cancel").await;
    assert_eq!(stop_cancel, TurnStopReason::Cancelled);
    // キャンセル済み attention_id はマップから解放済み
    assert!(matches!(
        session
            .resolve_attention(&att_cancel_id, AttentionDecision::Approve)
            .await,
        Err(DriverError::InvalidState(_))
    ));
    session.shutdown().await.expect("shutdown perm session");

    // 6. 短縮タイムアウト注入で未解決権限要求が自動的に Cancelled 解放される
    let timeout_driver = AcpDriver::new(
        "acp:perm-timeout",
        "ACP Perm Timeout",
        bin,
        vec!["--mode".to_owned(), "acp".to_owned()],
    )
    .with_permission_timeout(Duration::from_millis(120));
    let (tx_to, mut rx_to) = mpsc::channel(128);
    let to_session = timeout_driver
        .start_session(local_spec("acp:perm-timeout", &workdir), tx_to)
        .await
        .expect("start timeout acp session");
    to_session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-timeout".to_owned(),
            prompt: "[PERMISSION] wait timeout".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-timeout");
    let (att_to_id, ..) = wait_for_attention_required(&mut rx_to, "perm-timeout").await;
    let (ev_to, stop_to) = collect_until_turn_finished(&mut rx_to, "perm-timeout").await;
    assert_eq!(stop_to, TurnStopReason::Cancelled);
    assert_eq!(collect_text(&ev_to), "perm:cancelled");
    assert!(matches!(
        to_session
            .resolve_attention(&att_to_id, AttentionDecision::Approve)
            .await,
        Err(DriverError::InvalidState(_))
    ));
    to_session
        .shutdown()
        .await
        .expect("shutdown timeout session");
}

#[tokio::test]
async fn mockドライバーが3種attention待機と機密非漏洩とキャンセルを正しく処理する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("mock-attention");
    let mock = MockDriver::new();
    let (tx, mut rx) = mpsc::channel(128);
    let session = mock
        .start_session(local_spec("mock", &workdir), tx)
        .await
        .expect("start mock attention session");

    // 1. ToolApproval
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "m-att-1".to_owned(),
            prompt: "[APPROVAL] run tool".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send approval turn");
    let (att1, kind1, _, _, opts1) = wait_for_attention_required(&mut rx, "m-att-1").await;
    assert_eq!(kind1, Some(AttentionKind::ToolApproval));
    assert_eq!(opts1.len(), 3);
    assert_eq!(opts1[0].tone, AttentionOptionTone::ApproveOnce);
    assert_eq!(opts1[1].tone, AttentionOptionTone::ApproveAlways);
    assert_eq!(opts1[2].tone, AttentionOptionTone::Deny);

    // 不適合決定は消費されずにエラー
    assert!(matches!(
        session
            .resolve_attention(
                &att1,
                AttentionDecision::SecretResponse {
                    value: "nope".to_owned(),
                },
            )
            .await,
        Err(DriverError::InvalidState(_))
    ));

    session
        .resolve_attention(&att1, AttentionDecision::ApproveAlways)
        .await
        .expect("resolve approval");
    let (ev1, stop1) = collect_until_turn_finished(&mut rx, "m-att-1").await;
    assert_eq!(stop1, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev1), "approved_always");
    assert!(ev1.iter().any(|e| matches!(
        e,
        NormalizedAgentEvent::ToolCallCompleted {
            is_error: false,
            summary: Some(s),
            ..
        } if s == "approved_always"
    )));

    // 2. ClarificationQuestion
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "m-att-2".to_owned(),
            prompt: "[QUESTION] choose option".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send question turn");
    let (att2, kind2, _, _, opts2) = wait_for_attention_required(&mut rx, "m-att-2").await;
    assert_eq!(kind2, Some(AttentionKind::ClarificationQuestion));
    assert_eq!(opts2.len(), 2);
    assert_eq!(opts2[0].option_id, "opt_1");
    assert_eq!(opts2[1].option_id, "opt_2");
    assert_eq!(opts2[0].tone, AttentionOptionTone::Neutral);

    session
        .resolve_attention(
            &att2,
            AttentionDecision::TextResponse {
                text: "use option B".to_owned(),
            },
        )
        .await
        .expect("resolve question");
    let (ev2, stop2) = collect_until_turn_finished(&mut rx, "m-att-2").await;
    assert_eq!(stop2, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev2), "question_answered:use option B");

    // 3. SecretInput（平文秘密値が全イベント列に一切含まれないことを厳密検証）
    let secret_plaintext = "SUPER_SECRET_CREDENTIAL_99887766";
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "m-att-3".to_owned(),
            prompt: "[SECRET] provide token".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send secret turn");
    let (att3, kind3, _, _, opts3) = wait_for_attention_required(&mut rx, "m-att-3").await;
    assert_eq!(kind3, Some(AttentionKind::SecretInput));
    assert!(opts3.is_empty());

    // Approve 等は SecretInput に不適合
    assert!(matches!(
        session
            .resolve_attention(&att3, AttentionDecision::Approve)
            .await,
        Err(DriverError::InvalidState(_))
    ));

    session
        .resolve_attention(
            &att3,
            AttentionDecision::SecretResponse {
                value: secret_plaintext.to_owned(),
            },
        )
        .await
        .expect("resolve secret");
    let (ev3, stop3) = collect_until_turn_finished(&mut rx, "m-att-3").await;
    assert_eq!(stop3, TurnStopReason::Completed);
    assert_eq!(
        collect_text(&ev3),
        format!("secret_accepted=true (len={})", secret_plaintext.len())
    );
    for ev in &ev3 {
        let serialized = serde_json::to_string(ev).expect("serialize event");
        assert!(
            !serialized.contains(secret_plaintext),
            "secret plaintext leaked in event: {serialized}"
        );
    }

    // 4. 待機中 cancel_turn で即座に Cancelled 終了する
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "m-att-cancel".to_owned(),
            prompt: "[APPROVAL] cancel me".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send cancel attention turn");
    let (att_c, ..) = wait_for_attention_required(&mut rx, "m-att-cancel").await;
    session
        .cancel_turn()
        .await
        .expect("cancel during mock attention wait");
    let (_ev_c, stop_c) = collect_until_turn_finished(&mut rx, "m-att-cancel").await;
    assert_eq!(stop_c, TurnStopReason::Cancelled);
    assert!(matches!(
        session
            .resolve_attention(&att_c, AttentionDecision::Approve)
            .await,
        Err(DriverError::InvalidState(_))
    ));

    session.shutdown().await.expect("shutdown mock attention");
}

#[tokio::test]
async fn acpドライバーがゼロタイムアウト権限要求で喪失ハングせずcancelled終了する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("acp-perm-zero-timeout");
    let bin = mock_cli_binary().to_string_lossy().into_owned();
    let driver = AcpDriver::new(
        "acp:perm-zero-timeout",
        "ACP Perm Zero Timeout",
        bin,
        vec!["--mode".to_owned(), "acp".to_owned()],
    )
    .with_permission_timeout(Duration::ZERO);

    let (tx, mut rx) = mpsc::channel(128);
    let session = driver
        .start_session(local_spec("acp:perm-zero-timeout", &workdir), tx)
        .await
        .expect("start zero-timeout acp session");

    // 複数回連続実行し、ロック保持下 spawn により map.insert 前発火レースが起きないことを検証する
    for i in 0..5 {
        let turn_id = format!("perm-zero-{i}");
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: turn_id.clone(),
                prompt: format!("[PERMISSION] zero timeout {i}"),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("send zero-timeout permission turn");

        let (events, stop) = collect_until_turn_finished(&mut rx, &turn_id).await;
        assert_eq!(stop, TurnStopReason::Cancelled);
        assert_eq!(collect_text(&events), "perm:cancelled");

        for ev in &events {
            if let NormalizedAgentEvent::AttentionRequired { attention_id, .. } = ev {
                assert!(matches!(
                    session
                        .resolve_attention(attention_id, AttentionDecision::Approve)
                        .await,
                    Err(DriverError::InvalidState(_))
                ));
            }
        }
    }

    session
        .shutdown()
        .await
        .expect("shutdown zero-timeout session");
}

#[tokio::test]
async fn acpドライバーのevent_tx満杯と受信側クローズ時に権限要求がdispatchループをブロックせずcancelled返却する()
 {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("acp-perm-backpressure");
    let bin = mock_cli_binary().to_string_lossy().into_owned();
    let driver = AcpDriver::new(
        "acp:perm-backpressure",
        "ACP Perm Backpressure",
        bin,
        vec!["--mode".to_owned(), "acp".to_owned()],
    );

    // 1. event_tx が満杯（capacity=1 が TurnStarted で埋まった状態）
    let (tx_full, mut rx_full) = mpsc::channel(1);
    let session_full = driver
        .start_session(local_spec("acp:perm-backpressure", &workdir), tx_full)
        .await
        .expect("start full-channel acp session");
    let bound = rx_full.recv().await.expect("ExternalSessionBound");
    assert!(matches!(
        bound,
        NormalizedAgentEvent::ExternalSessionBound { .. }
    ));

    // send_turn が TurnStarted を 1 件投入してチャネルを満杯にする
    session_full
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-full".to_owned(),
            prompt: "[PERMISSION] full channel".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-full");

    // PERMISSION_EVENT_SEND_TIMEOUT (200ms) を超えるまで受信せず満杯状態を維持する
    tokio::time::sleep(Duration::from_millis(350)).await;

    let (ev_full, stop_full) = collect_until_turn_finished(&mut rx_full, "perm-full").await;
    assert_eq!(stop_full, TurnStopReason::Cancelled);
    assert_eq!(collect_text(&ev_full), "perm:cancelled");
    assert!(
        !ev_full
            .iter()
            .any(|e| matches!(e, NormalizedAgentEvent::AttentionRequired { .. })),
        "AttentionRequired must not be emitted when event_tx timed out full"
    );

    // dispatch ループが生存しており後続の通常ターンを処理できること
    session_full
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "after-full".to_owned(),
            prompt: "alive".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send follow-up turn after full channel");
    let (ev_after, stop_after) = collect_until_turn_finished(&mut rx_full, "after-full").await;
    assert_eq!(stop_after, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev_after), "acp-chunk-1 acp-chunk-2:alive");
    session_full
        .shutdown()
        .await
        .expect("shutdown full-channel session");

    // 2. event_tx 受信側がクローズ済みの場合も即 Cancelled 返却しマップ清掃・ハングなし
    let (tx_closed, rx_closed) = mpsc::channel(8);
    let session_closed = driver
        .start_session(local_spec("acp:perm-backpressure", &workdir), tx_closed)
        .await
        .expect("start closed-channel acp session");
    drop(rx_closed);

    session_closed
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "perm-closed".to_owned(),
            prompt: "[PERMISSION] closed channel".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send perm-closed");

    // 権限要求が即 Cancelled 返却されてターンが完了するため、短時間で次ターン送信が可能になる
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match session_closed
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "perm-closed-followup".to_owned(),
                prompt: "still responsive".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
        {
            Ok(()) => break,
            Err(DriverError::InvalidState(_)) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(err) => panic!("expected first turn to finish via Cancelled, got: {err}"),
        }
    }

    tokio::time::timeout(Duration::from_secs(3), session_closed.shutdown())
        .await
        .expect("shutdown closed-channel session must not hang")
        .expect("shutdown closed-channel session");
}

#[tokio::test]
async fn mockドライバーの設定フラグ経由3種attention待機と待機中shutdown即時キャンセルを検証する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("mock-attention-flags");

    // 1. require_approval フラグ経由（プロンプト接頭辞なし）
    let approval_mock = MockDriver::with_config(MockDriverConfig {
        require_approval: true,
        ..MockDriverConfig::default()
    });
    let (tx_a, mut rx_a) = mpsc::channel(64);
    let sess_a = approval_mock
        .start_session(local_spec("mock", &workdir), tx_a)
        .await
        .expect("start require_approval mock");
    sess_a
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "flag-approval".to_owned(),
            prompt: "ordinary prompt without prefix".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send flag-approval");
    let (att_a, kind_a, ..) = wait_for_attention_required(&mut rx_a, "flag-approval").await;
    assert_eq!(kind_a, Some(AttentionKind::ToolApproval));
    sess_a
        .resolve_attention(&att_a, AttentionDecision::Approve)
        .await
        .expect("resolve flag-approval");
    let (ev_a, stop_a) = collect_until_turn_finished(&mut rx_a, "flag-approval").await;
    assert_eq!(stop_a, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev_a), "approved");
    sess_a.shutdown().await.expect("shutdown require_approval");

    // 2. require_question フラグ経由（プロンプト接頭辞なし）
    let question_mock = MockDriver::with_config(MockDriverConfig {
        require_question: true,
        ..MockDriverConfig::default()
    });
    let (tx_q, mut rx_q) = mpsc::channel(64);
    let sess_q = question_mock
        .start_session(local_spec("mock", &workdir), tx_q)
        .await
        .expect("start require_question mock");
    sess_q
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "flag-question".to_owned(),
            prompt: "ordinary prompt without prefix".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send flag-question");
    let (att_q, kind_q, ..) = wait_for_attention_required(&mut rx_q, "flag-question").await;
    assert_eq!(kind_q, Some(AttentionKind::ClarificationQuestion));
    sess_q
        .resolve_attention(
            &att_q,
            AttentionDecision::SelectOption {
                option_id: "opt_1".to_owned(),
            },
        )
        .await
        .expect("resolve flag-question");
    let (ev_q, stop_q) = collect_until_turn_finished(&mut rx_q, "flag-question").await;
    assert_eq!(stop_q, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev_q), "question_selected:opt_1");
    sess_q.shutdown().await.expect("shutdown require_question");

    // 3. require_secret フラグ経由（プロンプト接頭辞なし・平文非漏洩）
    let secret_mock = MockDriver::with_config(MockDriverConfig {
        require_secret: true,
        ..MockDriverConfig::default()
    });
    let (tx_s, mut rx_s) = mpsc::channel(64);
    let sess_s = secret_mock
        .start_session(local_spec("mock", &workdir), tx_s)
        .await
        .expect("start require_secret mock");
    sess_s
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "flag-secret".to_owned(),
            prompt: "ordinary prompt without prefix".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send flag-secret");
    let (att_s, kind_s, ..) = wait_for_attention_required(&mut rx_s, "flag-secret").await;
    assert_eq!(kind_s, Some(AttentionKind::SecretInput));
    let secret_val = "FLAG_SECRET_TOKEN_123456";
    sess_s
        .resolve_attention(
            &att_s,
            AttentionDecision::SecretResponse {
                value: secret_val.to_owned(),
            },
        )
        .await
        .expect("resolve flag-secret");
    let (ev_s, stop_s) = collect_until_turn_finished(&mut rx_s, "flag-secret").await;
    assert_eq!(stop_s, TurnStopReason::Completed);
    assert_eq!(
        collect_text(&ev_s),
        format!("secret_accepted=true (len={})", secret_val.len())
    );
    for ev in &ev_s {
        let serialized = serde_json::to_string(ev).expect("serialize event");
        assert!(!serialized.contains(secret_val));
    }
    sess_s.shutdown().await.expect("shutdown require_secret");

    // 4. Attention 待機中の shutdown() で即座にキャンセル解除されること
    let (tx_sd, mut rx_sd) = mpsc::channel(64);
    let sess_sd = approval_mock
        .start_session(local_spec("mock", &workdir), tx_sd)
        .await
        .expect("start shutdown-during-attention mock");
    sess_sd
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "flag-shutdown".to_owned(),
            prompt: "wait for shutdown".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send flag-shutdown");
    let (att_sd, ..) = wait_for_attention_required(&mut rx_sd, "flag-shutdown").await;

    tokio::time::timeout(Duration::from_secs(2), sess_sd.shutdown())
        .await
        .expect("shutdown during mock attention wait must complete promptly")
        .expect("shutdown during mock attention wait");

    let (_ev_sd, stop_sd) = collect_until_turn_finished(&mut rx_sd, "flag-shutdown").await;
    assert_eq!(stop_sd, TurnStopReason::Cancelled);
    assert!(matches!(
        sess_sd
            .resolve_attention(&att_sd, AttentionDecision::Approve)
            .await,
        Err(DriverError::InvalidState(_))
    ));
    assert!(matches!(
        sess_sd
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "after-shutdown".to_owned(),
                prompt: "should fail".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::InvalidState(_))
    ));
}

#[tokio::test]
async fn acpのpermission_mode切替が自動承認と自動拒否と人間承認を正しく制御する() {
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("acp-permission-modes");
    let bin = mock_cli_binary().to_string_lossy().into_owned();
    let driver = AcpDriver::new(
        "acp:perm-modes",
        "ACP Perm Modes",
        bin,
        vec!["--mode".to_owned(), "acp".to_owned()],
    );

    let (tx, mut rx) = mpsc::channel(128);
    let mut spec = local_spec("acp:perm-modes", &workdir);
    spec.permission_mode = nexum_contracts::PermissionMode::FullAccess;
    let session = driver
        .start_session(spec, tx)
        .await
        .expect("start acp session");

    // 1. FullAccess: AttentionRequired を出さずに AllowAlways で自動応答
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "pm-full".to_owned(),
            prompt: "[PERMISSION] full access".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::FullAccess,
            attachments: Vec::new(),
        })
        .await
        .expect("send pm-full");
    let (ev_full, stop_full) = collect_until_turn_finished(&mut rx, "pm-full").await;
    assert_eq!(stop_full, TurnStopReason::Completed);
    assert!(
        !ev_full
            .iter()
            .any(|ev| matches!(ev, NormalizedAgentEvent::AttentionRequired { .. })),
        "FullAccess must not emit AttentionRequired"
    );
    assert_eq!(collect_text(&ev_full), "perm:selected:allow_always");

    // 2. Auto: 安全な echo hi は AttentionRequired なしで AllowOnce で自動応答
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "pm-auto".to_owned(),
            prompt: "[PERMISSION] auto safe".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::Auto,
            attachments: Vec::new(),
        })
        .await
        .expect("send pm-auto");
    let (ev_auto, stop_auto) = collect_until_turn_finished(&mut rx, "pm-auto").await;
    assert_eq!(stop_auto, TurnStopReason::Completed);
    assert!(
        !ev_auto
            .iter()
            .any(|ev| matches!(ev, NormalizedAgentEvent::AttentionRequired { .. })),
        "Auto safe command must not emit AttentionRequired"
    );
    assert_eq!(collect_text(&ev_auto), "perm:selected:allow_once");

    // 3. Plan: コマンド実行は AttentionRequired なしで RejectOnce 応答
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "pm-plan".to_owned(),
            prompt: "[PERMISSION] plan reject".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::Plan,
            attachments: Vec::new(),
        })
        .await
        .expect("send pm-plan");
    let (ev_plan, stop_plan) = collect_until_turn_finished(&mut rx, "pm-plan").await;
    assert_eq!(stop_plan, TurnStopReason::Completed);
    assert!(
        !ev_plan
            .iter()
            .any(|ev| matches!(ev, NormalizedAgentEvent::AttentionRequired { .. })),
        "Plan mode must auto-reject without AttentionRequired"
    );
    assert_eq!(collect_text(&ev_plan), "perm:selected:reject_once");

    // 4. AutoEdit: run_shell_command はコマンド実行なので AttentionRequired を送出
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "pm-autoedit".to_owned(),
            prompt: "[PERMISSION] autoedit asks shell".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::AutoEdit,
            attachments: Vec::new(),
        })
        .await
        .expect("send pm-autoedit");
    let (att_id, kind, ..) = wait_for_attention_required(&mut rx, "pm-autoedit").await;
    assert_eq!(kind, Some(AttentionKind::ToolApproval));
    session
        .resolve_attention(&att_id, AttentionDecision::Approve)
        .await
        .expect("resolve pm-autoedit");
    let (ev_ae, stop_ae) = collect_until_turn_finished(&mut rx, "pm-autoedit").await;
    assert_eq!(stop_ae, TurnStopReason::Completed);
    assert_eq!(collect_text(&ev_ae), "perm:selected:allow_once");

    session.shutdown().await.expect("shutdown acp session");
}

#[tokio::test]
async fn claudeドライバーがreasoning_effortをeffort引数へ写像しターン上書きとdefaultリセットを行う()
{
    let _env_read = ENV_LOCK.read().await;
    let workdir = make_temp_workdir("claude-effort");
    let driver = ClaudeCliDriver::new(
        "claude-cli",
        "Mock Claude CLI",
        mock_cli_binary().to_string_lossy().into_owned(),
        vec![
            "--mode".to_owned(),
            "claude".to_owned(),
            "--effort".to_owned(),
            "low".to_owned(),
        ],
    );

    let (tx, mut rx) = mpsc::channel(64);
    let mut spec = local_spec("claude-cli", &workdir);
    spec.reasoning_effort = Some("high".to_owned());
    let session = driver
        .start_session(spec, tx)
        .await
        .expect("start claude session with reasoning_effort");

    // 1. セッション既定値 "high" がプリセット内 "--effort low" を置換して付与される
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "ce-1".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send ce-1");
    let (ev1, stop1) = collect_until_turn_finished(&mut rx, "ce-1").await;
    assert_eq!(stop1, TurnStopReason::Completed);
    let args1 = collect_text(&ev1);
    assert!(args1.contains("--effort high"), "got: {args1}");
    assert!(!args1.contains("--effort low"), "got: {args1}");

    // 2. ターン指定 "extra" が "--effort xhigh" へ写像される
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: Some("extra".to_owned()),
            turn_id: "ce-2".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send ce-2");
    let (ev2, stop2) = collect_until_turn_finished(&mut rx, "ce-2").await;
    assert_eq!(stop2, TurnStopReason::Completed);
    let args2 = collect_text(&ev2);
    assert!(args2.contains("--effort xhigh"), "got: {args2}");

    // 3. ターン指定 "default" でセッション既定値を使わず --effort high を付与しない
    session
        .send_turn(DriverTurnInput {
            reasoning_effort: Some("default".to_owned()),
            turn_id: "ce-3".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send ce-3");
    let (ev3, stop3) = collect_until_turn_finished(&mut rx, "ce-3").await;
    assert_eq!(stop3, TurnStopReason::Completed);
    let args3 = collect_text(&ev3);
    assert!(!args3.contains("--effort high"), "got: {args3}");

    session.shutdown().await.expect("shutdown claude session");
}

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
    AuthLayer, DriverTurnInput, ExecutionTarget, LeaseToken, NormalizedAgentEvent, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, DriverError, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::presets::{DriverProtocol, load_builtin_external_agents};
use nexum_drivers::acp::AcpDriver;
use nexum_drivers::claude::ClaudeCliDriver;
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
        session_id: new_id("sess"),
        driver_id: driver_id.to_owned(),
        target: ExecutionTarget::Local {
            working_dir: workdir.to_string_lossy().into_owned(),
        },
        resume_external_id: None,
        fork_session: false,
        model_override: None,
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
            turn_id: "turn-1".to_owned(),
            prompt: "hello acp".to_owned(),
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
            turn_id: "turn-2".to_owned(),
            prompt: "second turn".to_owned(),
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
            turn_id: "turn-3".to_owned(),
            prompt: "SLOW_CANCEL".to_owned(),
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
            turn_id: "turn-after-shutdown".to_owned(),
            prompt: "should fail".to_owned(),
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
            turn_id: "c-turn-1".to_owned(),
            prompt: "hello claude".to_owned(),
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
            turn_id: "c-turn-2".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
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
            turn_id: "fork-1".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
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
            turn_id: "fork-2".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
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
            turn_id: "err-nonzero".to_owned(),
            prompt: "NONZERO_EXIT".to_owned(),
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
            turn_id: "err-missing".to_owned(),
            prompt: "MISSING_RESULT".to_owned(),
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
            turn_id: "err-result".to_owned(),
            prompt: "RESULT_ERROR".to_owned(),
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
            turn_id: "cancel-turn".to_owned(),
            prompt: "SLOW_CANCEL".to_owned(),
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
            turn_id: "after-cancel".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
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
            turn_id: "acp-env".to_owned(),
            prompt: "ENV_AUDIT".to_owned(),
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
            turn_id: "claude-env".to_owned(),
            prompt: "ENV_AUDIT".to_owned(),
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
        turn_id: "m1".to_owned(),
        prompt: "alpha".to_owned(),
    })
    .await
    .expect("send m1");
    s2.send_turn(DriverTurnInput {
        turn_id: "m2".to_owned(),
        prompt: "beta".to_owned(),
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
        turn_id: "m-err".to_owned(),
        prompt: "[ERROR] trigger".to_owned(),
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
            turn_id: "m-cancel".to_owned(),
            prompt: "slow".to_owned(),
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
                turn_id: "after-stop".to_owned(),
                prompt: "nope".to_owned(),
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
                turn_id: tid.clone(),
                prompt: format!("ping-{i}"),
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
                turn_id: tid.clone(),
                prompt: format!("ping-{i}"),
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
                turn_id: tid.clone(),
                prompt: format!("ping-{i}"),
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
            turn_id: "early-1".to_owned(),
            prompt: "x".repeat(256 * 1024),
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
            turn_id: "args-1".to_owned(),
            prompt: "ARGS_ECHO".to_owned(),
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
            turn_id: "stream-tool-1".to_owned(),
            prompt: "STREAM_TOOL_AND_MULTI_STEP".to_owned(),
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
            turn_id: "missing-is-error".to_owned(),
            prompt: "MISSING_IS_ERROR".to_owned(),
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

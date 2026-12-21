#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput,
    ExecutionTarget, NormalizedAgentEvent, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::unix_time_ms;
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use nexum_worker::{
    IpcListener, PtyHostConfig, SecretSyncEntry, SessionHostConfig, StartPtyParams,
    StartSessionParams, WORKER_METADATA_SCHEMA_VERSION, WORKER_MIN_COMPATIBLE_VERSION,
    WORKER_PROTOCOL_VERSION, WorkerClient, WorkerClientEvent, WorkerKind, WorkerMetadata,
    WorkerOwner, WorkerSessionEvent, WorkerToken, run_pty_host, run_session_host,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::time::{sleep, timeout};

fn make_metadata(
    worker_id: &str,
    kind: WorkerKind,
    owner_id: &str,
    driver_id: Option<&str>,
    transport: nexum_worker::WorkerTransport,
) -> WorkerMetadata {
    WorkerMetadata {
        schema_version: WORKER_METADATA_SCHEMA_VERSION,
        worker_id: worker_id.to_owned(),
        protocol_version: WORKER_PROTOCOL_VERSION,
        min_compatible_version: WORKER_MIN_COMPATIBLE_VERSION,
        worker_semver: "1.2.0".to_owned(),
        runtime_key: "1.2.0-test00000001".to_owned(),
        runtime_binary_path: std::path::PathBuf::from("nexumd"),
        pid: std::process::id(),
        started_at_ms: unix_time_ms(),
        owner: WorkerOwner {
            kind,
            id: owner_id.to_owned(),
            driver_id: driver_id.map(str::to_owned),
        },
        transport,
    }
}

#[test]
fn セッション開始時の推論強度は旧形式で省略され指定時に往復する() {
    use nexum_worker::WorkerCommand;

    let mut frame = json!({
        "command": "start_session", "session_id": "s", "driver_id": "mock",
        "target": ExecutionTarget::Local { working_dir: ".".into() }
    });
    let old: WorkerCommand = serde_json::from_value(frame.clone()).unwrap();
    assert!(matches!(
        old,
        WorkerCommand::StartSession {
            reasoning_effort: None,
            ..
        }
    ));
    assert!(
        serde_json::to_value(old)
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );

    frame["reasoning_effort"] = json!("high");
    let command: WorkerCommand = serde_json::from_value(frame).unwrap();
    assert_eq!(
        serde_json::to_value(command).unwrap()["reasoning_effort"],
        "high"
    );
}

#[tokio::test]
async fn 不正なセッションイベントで切断し後続の連番を配信しない() {
    let listener = IpcListener::bind_loopback_tcp().await.unwrap();
    let token = WorkerToken::generate().unwrap();
    let id = "wrk_decode";
    let meta = make_metadata(
        id,
        WorkerKind::Session,
        "ses_decode",
        None,
        listener.transport(),
    );
    let server = async {
        let mut stream = listener.accept().await.unwrap();
        nexum_worker::perform_server_handshake(
            &mut stream,
            &token,
            id,
            std::process::id(),
            Default::default(),
            |_, _| (None, 1, 2),
        )
        .await
        .unwrap();
        stream
    };
    let (mut stream, client) = tokio::join!(
        server,
        WorkerClient::connect_with_metadata(meta, &token, 0, None)
    );
    let (_client, _, mut events) = client.unwrap();
    for (seq, kind) in [(1, "unknown"), (2, "tracked_pids_updated")] {
        let frame = json!({
            "kind": "session_event",
            "payload": {"worker_seq": seq, "created_at_ms": 0, "event": {"kind": kind, "pids": []}}
        });
        stream
            .write_frame(
                nexum_worker::FrameCodec::JsonControl,
                &serde_json::to_vec(&frame).unwrap(),
            )
            .await
            .unwrap();
    }
    assert!(matches!(
        timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap(),
        Some(WorkerClientEvent::Disconnected)
    ));
}

#[tokio::test]
async fn session_hostはデタッチ不在中のイベントを欠損ゼロでリプレイし未知コマンドを非切断処理する()
{
    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_session_replay";

    let slow_mock: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        driver_id: "slow-mock".to_owned(),
        display_name: "Slow Mock".to_owned(),
        chunks: 4,
        chunk_delay: Duration::from_millis(40),
        emit_thought: true,
        emit_tool_call: false,
        tracked_pids: vec![42424],
        ..MockDriverConfig::default()
    }));

    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![slow_mock]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_replay",
        Some("slow-mock"),
        transport,
    );

    let (client1, _info1, mut events1) =
        WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
            .await
            .expect("connect client1");

    // 未知コマンドは接続を切断せず `unsupported_capability` を返す。
    let unknown_resp = client1
        .send_raw_command("future_v2_command", json!({ "flag": true }))
        .await
        .expect("unknown command response");
    assert!(!unknown_resp.ok);
    assert_eq!(
        unknown_resp.error_code.as_deref(),
        Some("unsupported_capability")
    );

    // SyncSecrets / SyncWorkspaceRoots も認証済み IPC で正常処理される。
    client1
        .sync_secrets(vec![SecretSyncEntry {
            provider_id: "openai".to_owned(),
            secret_value: "sk-test-worker-sync".to_owned(),
        }])
        .await
        .expect("sync secrets");

    let mut roots = BTreeMap::new();
    roots.insert(
        "ses_replay".to_owned(),
        workspace_dir.to_string_lossy().into_owned(),
    );
    client1
        .sync_workspace_roots(roots.clone())
        .await
        .expect("sync workspace roots");

    client1
        .start_session(StartSessionParams {
            reasoning_effort: None,
            session_id: "ses_replay".to_owned(),
            driver_id: "slow-mock".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: workspace_dir.to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            provider_endpoint_overrides: BTreeMap::new(),
            workspace_roots: roots,
            builtin_mcp_tools: Vec::new(),
        })
        .await
        .expect("start session");

    client1
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_detach_1".to_owned(),
            prompt: "hello zero downtime".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn");

    // 最初の数イベントを受信して Ack した直後に PrepareDetach する。
    let mut received_seqs = Vec::new();
    let mut saw_tracked_pids = false;
    let mut last_acked = 0u64;

    for _ in 0..2 {
        let ev = timeout(Duration::from_secs(3), events1.recv())
            .await
            .expect("recv timeout")
            .expect("event stream open");
        if let WorkerClientEvent::SessionEvent(seq_ev) = ev {
            received_seqs.push(seq_ev.worker_seq);
            last_acked = seq_ev.worker_seq;
            if let WorkerSessionEvent::TrackedPidsUpdated { ref pids } = seq_ev.event
                && pids == &vec![42424]
            {
                saw_tracked_pids = true;
            }
        }
    }
    client1.ack(last_acked).await.expect("ack before detach");
    client1.prepare_detach().await.expect("prepare detach");

    // 不在中にターンが完走するまで待つ。
    sleep(Duration::from_millis(350)).await;

    // 新デーモンとして再アタッチし、未 Ack イベントを欠損・重複ゼロで全受信する。
    let (client2, info2, mut events2) =
        WorkerClient::connect_with_metadata(meta, &token, last_acked, None)
            .await
            .expect("reattach client2");
    assert_eq!(info2.replay_from_seq, last_acked + 1);
    assert!(info2.latest_worker_seq > last_acked);
    let attach_snap = info2.session_snapshot().expect("session attach snapshot");
    assert_eq!(attach_snap.session_id.as_deref(), Some("ses_replay"));
    assert_eq!(attach_snap.tracked_pids, vec![42424]);
    assert!(!attach_snap.session_terminated);

    let mut saw_turn_finished = false;
    let mut final_seq = last_acked;
    while !saw_turn_finished {
        let ev = timeout(Duration::from_secs(3), events2.recv())
            .await
            .expect("replay recv timeout")
            .expect("replay stream open");
        if let WorkerClientEvent::SessionEvent(seq_ev) = ev {
            received_seqs.push(seq_ev.worker_seq);
            final_seq = seq_ev.worker_seq;
            match seq_ev.event {
                WorkerSessionEvent::TrackedPidsUpdated { pids } if pids == vec![42424] => {
                    saw_tracked_pids = true;
                }
                WorkerSessionEvent::Normalized {
                    event:
                        NormalizedAgentEvent::TurnFinished {
                            stop_reason: TurnStopReason::Completed,
                            ..
                        },
                } => {
                    saw_turn_finished = true;
                }
                _ => {}
            }
        }
    }

    assert!(saw_tracked_pids);
    assert!(saw_turn_finished);
    // worker_seq は 1, 2, 3, ..., N の完全連番（欠損ゼロ・重複ゼロ）。
    let expected: Vec<u64> = (1..=final_seq).collect();
    assert_eq!(received_seqs, expected);

    client2.ack(final_seq).await.expect("final ack");
    client2.shutdown().await.expect("shutdown worker");

    timeout(Duration::from_secs(3), host_task)
        .await
        .expect("host exit timeout")
        .expect("host join")
        .expect("host ok");
}

#[tokio::test]
async fn session_hostは承認待ちをデタッチ跨ぎで保持し再アタッチ後のresolve_attentionで完走する() {
    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_session_approval";

    let approval_mock: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        driver_id: "approval-mock".to_owned(),
        display_name: "Approval Mock".to_owned(),
        chunks: 2,
        chunk_delay: Duration::from_millis(10),
        emit_thought: false,
        require_approval: true,
        ..MockDriverConfig::default()
    }));

    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![approval_mock]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_approval",
        Some("approval-mock"),
        transport,
    );

    let (client1, _, mut events1) =
        WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
            .await
            .expect("connect");

    client1
        .start_session(StartSessionParams {
            reasoning_effort: None,
            session_id: "ses_approval".to_owned(),
            driver_id: "approval-mock".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: workspace_dir.to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            provider_endpoint_overrides: BTreeMap::new(),
            workspace_roots: BTreeMap::new(),
            builtin_mcp_tools: Vec::new(),
        })
        .await
        .expect("start session");

    client1
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_approval_1".to_owned(),
            prompt: "run tool needing approval".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn");

    // AttentionRequired を受信するまで待機。
    let mut attention_id = None;
    let mut last_acked = 0u64;
    while attention_id.is_none() {
        let ev = timeout(Duration::from_secs(3), events1.recv())
            .await
            .expect("recv timeout")
            .expect("stream open");
        if let WorkerClientEvent::SessionEvent(seq_ev) = ev {
            last_acked = seq_ev.worker_seq;
            if let WorkerSessionEvent::Normalized {
                event:
                    NormalizedAgentEvent::AttentionRequired {
                        attention_id: id, ..
                    },
            } = seq_ev.event
            {
                attention_id = Some(id);
            }
        }
    }
    let attention_id = attention_id.expect("attention_id");
    client1.ack(last_acked).await.expect("ack");

    // 承認待ちのままデタッチ → 再アタッチして承認を解決する。
    client1.prepare_detach().await.expect("detach");

    let (client2, _, mut events2) =
        WorkerClient::connect_with_metadata(meta, &token, last_acked, None)
            .await
            .expect("reattach");

    client2
        .resolve_attention(attention_id, AttentionDecision::Approve)
        .await
        .expect("resolve attention");

    let mut finished = false;
    while !finished {
        let ev = timeout(Duration::from_secs(3), events2.recv())
            .await
            .expect("wait finish")
            .expect("stream open");
        if let WorkerClientEvent::SessionEvent(seq_ev) = ev
            && matches!(
                seq_ev.event,
                WorkerSessionEvent::Normalized {
                    event: NormalizedAgentEvent::TurnFinished {
                        stop_reason: TurnStopReason::Completed,
                        ..
                    }
                }
            )
        {
            finished = true;
            client2.ack(seq_ev.worker_seq).await.expect("ack final");
        }
    }

    client2.shutdown().await.expect("shutdown");
    timeout(Duration::from_secs(3), host_task)
        .await
        .expect("host exit")
        .expect("join")
        .expect("ok");
}

#[tokio::test]
async fn pty_hostは実シェル起動からデタッチ中の出力を64kibスクロールバックへ蓄積し再アタッチで復元する()
 {
    let tmp = TempDir::new().expect("tempdir");
    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_pty_reattach";

    let host_config = PtyHostConfig::new(worker_id);
    let host_token = token.clone();
    let host_task =
        tokio::spawn(async move { run_pty_host(listener, host_token, host_config).await });

    let meta = make_metadata(worker_id, WorkerKind::Pty, "pty_1", None, transport);

    let (client1, _, mut events1) =
        WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
            .await
            .expect("connect pty client1");

    let shell = if cfg!(windows) {
        Some("cmd".to_owned())
    } else {
        Some("sh".to_owned())
    };
    let started = client1
        .start_pty(StartPtyParams {
            pty_id: "pty_1".to_owned(),
            workspace_id: "ws_1".to_owned(),
            shell,
            cwd: tmp.path().to_string_lossy().into_owned(),
            cols: 160,
            rows: 30,
        })
        .await
        .expect("start pty");
    assert!(started.info.alive);
    assert_eq!(started.info.pty_id, "pty_1");

    // シェル初期化を短時間待機してから入力を送る。
    sleep(Duration::from_millis(200)).await;

    // 1. デタッチ前の出力確認（入力エコーバック文字列と異なる計算結果で実実行を検証する）。
    let nl = if cfg!(windows) { "\r" } else { "\n" };
    let before_cmd = if cfg!(windows) {
        format!("set /a 40000+2424{nl}")
    } else {
        format!("expr 40000 + 2424{nl}")
    };
    let before_marker = "42424";
    client1
        .write_pty_input(before_cmd.as_bytes())
        .await
        .expect("write before detach");

    let mut before_buf = Vec::new();
    let mut sent_dsr = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !String::from_utf8_lossy(&before_buf).contains(before_marker) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for pre-detach PTY output; got: {:?}",
            String::from_utf8_lossy(&before_buf)
        );
        if let Ok(Some(WorkerClientEvent::PtyChunk { data, .. })) =
            timeout(remaining, events1.recv()).await
        {
            before_buf.extend_from_slice(&data);
            // Windows 11 ConPTY が初期カーソル位置照会 (ESC[6n) を送出した場合は xterm.js 同様に応答する。
            if !sent_dsr && before_buf.windows(4).any(|w| w == b"\x1b[6n") {
                sent_dsr = true;
                let _ = client1.write_pty_input(b"\x1b[1;1R").await;
                let _ = client1.write_pty_input(before_cmd.as_bytes()).await;
            }
        }
    }

    // 2. デタッチ直前にコマンドを投入し、デタッチ中に出力をスクロールバックへ蓄積させる。
    let during_cmd = if cfg!(windows) {
        format!("set /a 70000+7777{nl}")
    } else {
        format!("sleep 0.1; expr 70000 + 7777{nl}")
    };
    let during_marker = "77777";
    client1
        .write_pty_input(during_cmd.as_bytes())
        .await
        .expect("write during detach");
    client1.prepare_detach().await.expect("prepare detach pty");

    // 3. 期限付き再アタッチポーリングで 64 KiB スクロールバックから両計算結果が復元されることを決定論的に検証。
    let reattach_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let client2 = loop {
        let (candidate, info, _events) =
            WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
                .await
                .expect("reattach pty client");
        let snapshot = info.pty_snapshot().expect("pty attach snapshot");
        assert!(snapshot.info.alive);
        assert!(!snapshot.exited);
        let scrollback_text = String::from_utf8_lossy(&snapshot.scrollback);
        if scrollback_text.contains(before_marker) && scrollback_text.contains(during_marker) {
            break candidate;
        }
        assert!(
            tokio::time::Instant::now() < reattach_deadline,
            "timed out waiting for detached PTY scrollback markers; got: {scrollback_text:?}"
        );
        candidate.prepare_detach().await.expect("detach retry");
        sleep(Duration::from_millis(50)).await;
    };

    client2.resize_pty(100, 30).await.expect("resize pty");
    client2.shutdown().await.expect("shutdown pty");

    timeout(Duration::from_secs(5), host_task)
        .await
        .expect("pty host exit timeout")
        .expect("pty host join")
        .expect("pty host ok");
}

fn test_driver_capabilities() -> DriverCapabilities {
    DriverCapabilities {
        supports_streaming: true,
        supports_native_resume: false,
        supports_fork_session: false,
        supports_cancel: true,
        supports_remote_target: false,
        auth_layer: AuthLayer::Mock,
        supports_mid_turn_steer: false,
    }
}

fn test_driver_availability() -> DriverAvailability {
    DriverAvailability {
        available: true,
        resolved_command: Some("builtin:test-mock".to_owned()),
        reason: None,
    }
}

struct TerminatingDriver {
    release_close: Arc<Notify>,
}

struct TerminatingLiveSession {
    event_tx: Arc<Mutex<Option<mpsc::Sender<NormalizedAgentEvent>>>>,
    release_close: Arc<Notify>,
}

impl AgentDriver for TerminatingDriver {
    fn driver_id(&self) -> &str {
        "terminating-mock"
    }

    fn display_name(&self) -> &str {
        "Terminating Mock"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session(
        &self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>> {
        assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
        let release_close = Arc::clone(&self.release_close);
        Box::pin(async move {
            let live: Arc<dyn LiveSession> = Arc::new(TerminatingLiveSession {
                event_tx: Arc::new(Mutex::new(Some(event_tx))),
                release_close,
            });
            Ok(live)
        })
    }
}

impl LiveSession for TerminatingLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn(&self, input: DriverTurnInput) -> BoxFuture<'_, Result<(), DriverError>> {
        assert_eq!(input.reasoning_effort.as_deref(), Some("low"));
        let event_tx = Arc::clone(&self.event_tx);
        let release_close = Arc::clone(&self.release_close);
        Box::pin(async move {
            tokio::spawn(async move {
                release_close.notified().await;
                let tx = event_tx.lock().await.take();
                if let Some(tx) = tx {
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id,
                            delta: "final-before-close".to_owned(),
                        })
                        .await;
                    // tx をドロップしてドライバーストリーム終了（SessionTerminated）を発火させる。
                }
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve_attention(
        &self,
        _attention_id: &str,
        _decision: AttentionDecision,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        let event_tx = Arc::clone(&self.event_tx);
        Box::pin(async move {
            let _ = event_tx.lock().await.take();
            Ok(())
        })
    }
}

#[tokio::test]
async fn session_hostはlingering_unacked中に終了しても再アタッチと最終ack後にクリーン終了する() {
    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_lingering_unacked";

    let release_close = Arc::new(Notify::new());
    let driver: Arc<dyn AgentDriver> = Arc::new(TerminatingDriver {
        release_close: Arc::clone(&release_close),
    });

    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![driver]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_lingering",
        Some("terminating-mock"),
        transport,
    );

    let (client1, _, _events1) = WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
        .await
        .expect("connect1");

    client1
        .start_session(StartSessionParams {
            reasoning_effort: Some("high".into()),
            session_id: "ses_lingering".to_owned(),
            driver_id: "terminating-mock".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: workspace_dir.to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            provider_endpoint_overrides: BTreeMap::new(),
            workspace_roots: BTreeMap::new(),
            builtin_mcp_tools: Vec::new(),
        })
        .await
        .expect("start session");

    client1
        .send_turn(DriverTurnInput {
            reasoning_effort: Some("low".into()),
            turn_id: "turn_linger".to_owned(),
            prompt: "finish while detached".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn");

    // デタッチ後にドライバーを終了させ、LingeringUnacked 状態へ遷移させる。
    client1.prepare_detach().await.expect("prepare detach");
    release_close.notify_one();

    // 再アタッチして SessionTerminated を回収する（未終了ならポーリングで待機）。
    let (client2, mut events2) = loop {
        let (c, info, evs) = WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
            .await
            .expect("reattach");
        if info
            .session_snapshot()
            .is_some_and(|s| s.session_terminated)
        {
            break (c, evs);
        }
        c.prepare_detach().await.expect("detach retry");
        sleep(Duration::from_millis(20)).await;
    };

    let mut saw_delta = false;
    let final_seq = loop {
        let ev = timeout(Duration::from_secs(3), events2.recv())
            .await
            .expect("recv lingering event")
            .expect("stream open");
        if let WorkerClientEvent::SessionEvent(seq_ev) = ev {
            match seq_ev.event {
                WorkerSessionEvent::Normalized {
                    event: NormalizedAgentEvent::TextDelta { delta, .. },
                } if delta == "final-before-close" => {
                    saw_delta = true;
                }
                WorkerSessionEvent::SessionTerminated { .. } => {
                    break seq_ev.worker_seq;
                }
                _ => {}
            }
        }
    };
    assert!(saw_delta);
    assert!(final_seq >= 2);

    // shutdown() を呼ばず最終 Ack のみ送信すればワーカーホストが自発的にクリーン終了する。
    client2.ack(final_seq).await.expect("final ack");
    timeout(Duration::from_secs(3), host_task)
        .await
        .expect("lingering host exit timeout")
        .expect("host join")
        .expect("host ok");
}

struct BurstDriver {
    burst_count: usize,
    start_burst: Arc<Notify>,
    burst_done: Arc<Notify>,
}

struct BurstLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    burst_count: usize,
    start_burst: Arc<Notify>,
    burst_done: Arc<Notify>,
}

impl AgentDriver for BurstDriver {
    fn driver_id(&self) -> &str {
        "burst-mock"
    }

    fn display_name(&self) -> &str {
        "Burst Mock"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session(
        &self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>> {
        let burst_count = self.burst_count;
        let start_burst = Arc::clone(&self.start_burst);
        let burst_done = Arc::clone(&self.burst_done);
        Box::pin(async move {
            let live: Arc<dyn LiveSession> = Arc::new(BurstLiveSession {
                event_tx,
                burst_count,
                start_burst,
                burst_done,
            });
            Ok(live)
        })
    }
}

impl LiveSession for BurstLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn(&self, input: DriverTurnInput) -> BoxFuture<'_, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let burst_count = self.burst_count;
        let start_burst = Arc::clone(&self.start_burst);
        let burst_done = Arc::clone(&self.burst_done);
        Box::pin(async move {
            tokio::spawn(async move {
                start_burst.notified().await;
                for idx in 0..burst_count {
                    if tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id.clone(),
                            delta: format!("chunk-{idx}"),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id: input.turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
                burst_done.notify_one();
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve_attention(
        &self,
        _attention_id: &str,
        _decision: AttentionDecision,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn session_hostは600件超の未ackリプレイ中にsync_secretsを先行送信してもデッドロックせず全件無欠損回収する()
 {
    const BURST_CHUNKS: usize = 650;
    const EXPECTED_TOTAL: u64 = (BURST_CHUNKS + 1) as u64;

    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_burst_replay";

    let start_burst = Arc::new(Notify::new());
    let burst_done = Arc::new(Notify::new());
    let driver: Arc<dyn AgentDriver> = Arc::new(BurstDriver {
        burst_count: BURST_CHUNKS,
        start_burst: Arc::clone(&start_burst),
        burst_done: Arc::clone(&burst_done),
    });

    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![driver]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_burst",
        Some("burst-mock"),
        transport,
    );

    let (client1, _, _events1) = WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
        .await
        .expect("connect1");

    client1
        .start_session(StartSessionParams {
            reasoning_effort: None,
            session_id: "ses_burst".to_owned(),
            driver_id: "burst-mock".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: workspace_dir.to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            provider_endpoint_overrides: BTreeMap::new(),
            workspace_roots: BTreeMap::new(),
            builtin_mcp_tools: Vec::new(),
        })
        .await
        .expect("start session");

    client1
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_burst".to_owned(),
            prompt: "emit 650 chunks while detached".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn");

    // デタッチ後に 650+ 件の未 Ack イベントをリングバッファへ蓄積させる。
    client1.prepare_detach().await.expect("prepare detach");
    start_burst.notify_one();
    timeout(Duration::from_secs(5), burst_done.notified())
        .await
        .expect("burst generation timeout");

    // 再アタッチ直後、event_rx を 1 件もドレインする前に sync_secrets を先行送信してもデッドロックしないこと。
    let (client2, _info2, mut events2) = WorkerClient::connect_with_metadata(meta, &token, 0, None)
        .await
        .expect("reattach client2");

    timeout(
        Duration::from_secs(5),
        client2.sync_secrets(vec![SecretSyncEntry {
            provider_id: "openai".to_owned(),
            secret_value: "sk-reattach-nonblocking-test".to_owned(),
        }]),
    )
    .await
    .expect("sync_secrets during large replay must not deadlock")
    .expect("sync_secrets ok");

    // その後 event_rx をドレインし、651 件すべてを欠損・重複ゼロの完全連番で回収できること。
    let mut received_seqs = Vec::with_capacity(EXPECTED_TOTAL as usize);
    let mut saw_turn_finished = false;
    while !saw_turn_finished {
        let ev = timeout(Duration::from_secs(5), events2.recv())
            .await
            .expect("drain replay timeout")
            .expect("replay stream open");
        if let WorkerClientEvent::SessionEvent(seq_ev) = ev {
            received_seqs.push(seq_ev.worker_seq);
            if matches!(
                seq_ev.event,
                WorkerSessionEvent::Normalized {
                    event: NormalizedAgentEvent::TurnFinished {
                        stop_reason: TurnStopReason::Completed,
                        ..
                    }
                }
            ) {
                saw_turn_finished = true;
            }
        }
    }

    let expected: Vec<u64> = (1..=EXPECTED_TOTAL).collect();
    assert_eq!(received_seqs, expected);

    client2.ack(EXPECTED_TOTAL).await.expect("final ack");
    client2.shutdown().await.expect("shutdown");
    timeout(Duration::from_secs(3), host_task)
        .await
        .expect("host exit timeout")
        .expect("host join")
        .expect("host ok");
}

#[tokio::test]
async fn pty_hostはsession_idを保持しデタッチ再アタッチ後も維持する() {
    let tmp = TempDir::new().expect("tempdir");
    let cwd = tmp.path().join("ws_pty_session");
    std::fs::create_dir_all(&cwd).expect("create cwd");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_pty_session_id";

    let host_cfg = PtyHostConfig::new(worker_id);
    let host_token = token.clone();
    let host_task = tokio::spawn(async move { run_pty_host(listener, host_token, host_cfg).await });

    let meta = make_metadata(worker_id, WorkerKind::Pty, "pty_ses_1", None, transport);
    let (client1, _, _events1) = WorkerClient::connect_with_metadata(meta.clone(), &token, 0, None)
        .await
        .expect("connect1");

    let resp = client1
        .send_raw_command(
            "start_pty",
            serde_json::json!({
                "pty_id": "pty_ses_1",
                "workspace_id": "ws_1",
                "session_id": "ses_bound_42",
                "shell": null,
                "cwd": cwd.to_string_lossy(),
                "cols": 80,
                "rows": 24,
            }),
        )
        .await
        .expect("start_pty raw");
    assert!(resp.ok, "start_pty failed: {:?}", resp.message);
    let initial_snap: nexum_worker::PtyAttachSnapshot =
        serde_json::from_value(resp.payload.expect("payload")).expect("decode snapshot");
    assert_eq!(
        initial_snap.info.session_id.as_deref(),
        Some("ses_bound_42")
    );

    // デタッチ後に再アタッチしても PtyAttachSnapshot.info.session_id が維持されていること
    client1.prepare_detach().await.expect("prepare detach");

    let (client2, attach_info, _events2) =
        WorkerClient::connect_with_metadata(meta, &token, 0, None)
            .await
            .expect("reattach client2");
    let reattached_snap = attach_info.pty_snapshot().expect("reattached pty snapshot");
    assert_eq!(
        reattached_snap.info.session_id.as_deref(),
        Some("ses_bound_42")
    );

    client2.shutdown().await.expect("shutdown pty worker");
    timeout(Duration::from_secs(5), host_task)
        .await
        .expect("pty host exit timeout")
        .expect("pty host join")
        .expect("pty host ok");
}

#[derive(Default)]
struct WorkerPermissionRecorder {
    start_modes: Vec<nexum_contracts::PermissionMode>,
    turn_modes: Vec<(String, nexum_contracts::PermissionMode)>,
}

struct WorkerPermissionDriver {
    recorder: Arc<std::sync::Mutex<WorkerPermissionRecorder>>,
}

struct WorkerPermissionLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    recorder: Arc<std::sync::Mutex<WorkerPermissionRecorder>>,
}

impl AgentDriver for WorkerPermissionDriver {
    fn driver_id(&self) -> &str {
        "worker-perm-mock"
    }

    fn display_name(&self) -> &str {
        "Worker Permission Mock"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session(
        &self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>> {
        let recorder = Arc::clone(&self.recorder);
        Box::pin(async move {
            recorder
                .lock()
                .unwrap()
                .start_modes
                .push(spec.permission_mode);
            Ok(Arc::new(WorkerPermissionLiveSession { event_tx, recorder })
                as Arc<dyn LiveSession>)
        })
    }
}

impl LiveSession for WorkerPermissionLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn(&self, input: DriverTurnInput) -> BoxFuture<'_, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let recorder = Arc::clone(&self.recorder);
        Box::pin(async move {
            recorder
                .lock()
                .unwrap()
                .turn_modes
                .push((input.turn_id.clone(), input.permission_mode));
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id: input.turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve_attention(
        &self,
        _attention_id: &str,
        _decision: AttentionDecision,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn session_hostはstart_sessionとsend_turnのpermission_mode切替をドライバへ伝搬する() {
    use nexum_contracts::PermissionMode;

    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws_perm");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_session_perm";

    let recorder = Arc::new(std::sync::Mutex::new(WorkerPermissionRecorder::default()));
    let driver: Arc<dyn AgentDriver> = Arc::new(WorkerPermissionDriver {
        recorder: Arc::clone(&recorder),
    });

    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![driver]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_perm",
        Some("worker-perm-mock"),
        transport,
    );

    let (client, _, mut events) = WorkerClient::connect_with_metadata(meta, &token, 0, None)
        .await
        .expect("connect");

    let start_resp = client
        .send_raw_command(
            "start_session",
            json!({
                "session_id": "ses_perm",
                "driver_id": "worker-perm-mock",
                "target": {
                    "kind": "local",
                    "working_dir": workspace_dir.to_string_lossy(),
                },
                "resume_external_id": null,
                "fork_session": false,
                "model_override": null,
                "harness_name": null,
                "harness_role": null,
                "provider_endpoint_overrides": {},
                "workspace_roots": {},
                "builtin_mcp_tools": [],
                "permission_mode": "auto_edit",
            }),
        )
        .await
        .expect("start_session raw");
    assert!(
        start_resp.ok,
        "start_session failed: {:?}",
        start_resp.message
    );

    for (turn_id, mode) in [
        ("turn_p1", PermissionMode::AutoEdit),
        ("turn_p2", PermissionMode::Plan),
        ("turn_p3", PermissionMode::FullAccess),
    ] {
        client
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: turn_id.to_owned(),
                prompt: format!("prompt for {turn_id}"),
                permission_mode: mode,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn");

        loop {
            let ev = timeout(Duration::from_secs(3), events.recv())
                .await
                .expect("wait turn finished timeout")
                .expect("event stream open");
            if let WorkerClientEvent::SessionEvent(seq_ev) = ev
                && matches!(
                    seq_ev.event,
                    WorkerSessionEvent::Normalized {
                        event: NormalizedAgentEvent::TurnFinished {
                            turn_id: ref tid,
                            stop_reason: TurnStopReason::Completed,
                        }
                    } if tid == turn_id
                )
            {
                client.ack(seq_ev.worker_seq).await.expect("ack turn");
                break;
            }
        }
    }

    {
        let guard = recorder.lock().unwrap();
        assert_eq!(guard.start_modes, vec![PermissionMode::AutoEdit]);
        assert_eq!(
            guard.turn_modes,
            vec![
                ("turn_p1".to_owned(), PermissionMode::AutoEdit),
                ("turn_p2".to_owned(), PermissionMode::Plan),
                ("turn_p3".to_owned(), PermissionMode::FullAccess),
            ]
        );
    }

    client.shutdown().await.expect("shutdown worker");
    timeout(Duration::from_secs(3), host_task)
        .await
        .expect("host exit timeout")
        .expect("host join")
        .expect("host ok");
}

struct BurstStressDriver {
    delta_count: usize,
}

impl AgentDriver for BurstStressDriver {
    fn driver_id(&self) -> &str {
        "burst-stress-mock"
    }

    fn display_name(&self) -> &str {
        "Burst Stress Mock"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session(
        &self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>> {
        let delta_count = self.delta_count;
        Box::pin(async move {
            Ok(Arc::new(BurstStressSession {
                event_tx,
                delta_count,
            }) as Arc<dyn LiveSession>)
        })
    }
}

struct BurstStressSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    delta_count: usize,
}

impl LiveSession for BurstStressSession {
    fn external_session_id(&self) -> Option<String> {
        Some("ext_burst_stress".to_owned())
    }

    fn send_turn(&self, input: DriverTurnInput) -> BoxFuture<'_, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let delta_count = self.delta_count;
        Box::pin(async move {
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                for i in 0..delta_count {
                    if tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id.clone(),
                            delta: format!("chunk-{i:04}-payload-0123456789abcdef\n"),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id: input.turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve_attention(
        &self,
        _attention_id: &str,
        _decision: AttentionDecision,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn session_hostは高頻度イベントバーストと同時ackおよびping双方向送信でフレーム破損しない() {
    const DELTA_COUNT: usize = 3_000;
    const PING_COUNT: usize = 200;

    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws_burst");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_session_burst_stress";

    let driver: Arc<dyn AgentDriver> = Arc::new(BurstStressDriver {
        delta_count: DELTA_COUNT,
    });
    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![driver]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_burst",
        Some("burst-stress-mock"),
        transport,
    );

    let (client, _, mut events) = WorkerClient::connect_with_metadata(meta, &token, 0, None)
        .await
        .expect("connect");
    let client = Arc::new(client);

    client
        .start_session(StartSessionParams {
            reasoning_effort: None,
            session_id: "ses_burst".to_owned(),
            driver_id: "burst-stress-mock".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: workspace_dir.to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            provider_endpoint_overrides: BTreeMap::new(),
            workspace_roots: BTreeMap::new(),
            builtin_mcp_tools: Vec::new(),
        })
        .await
        .expect("start session");

    client
        .send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_burst_1".to_owned(),
            prompt: "burst stress".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send turn");

    // 同時にクライアント側から高頻度 Ping を連射し、select! 競合を強制的に発生させる。
    let ping_client = Arc::clone(&client);
    let ping_task = tokio::spawn(async move {
        for i in 0..PING_COUNT {
            let resp = ping_client
                .send_raw_command("ping", json!({ "seq": i }))
                .await
                .expect("ping command must not fail with protocol error");
            assert!(!resp.ok);
            assert_eq!(resp.error_code.as_deref(), Some("unsupported_capability"));
        }
    });

    let mut expected_seq: u64 = 1;
    let mut received_deltas: usize = 0;
    let mut turn_finished = false;

    while !turn_finished {
        let ev = timeout(Duration::from_secs(15), events.recv())
            .await
            .expect("wait burst event timeout")
            .expect("event channel unexpectedly closed");
        match ev {
            WorkerClientEvent::SessionEvent(seq_ev) => {
                assert_eq!(
                    seq_ev.worker_seq, expected_seq,
                    "worker_seq gap or disorder detected"
                );
                expected_seq += 1;

                // イベント受信ごとに高頻度で Ack を返送する。
                client
                    .ack(seq_ev.worker_seq)
                    .await
                    .expect("ack must succeed during burst");

                match seq_ev.event {
                    WorkerSessionEvent::Normalized {
                        event: NormalizedAgentEvent::TextDelta { delta, .. },
                    } => {
                        let expected_prefix = format!("chunk-{received_deltas:04}-");
                        assert!(
                            delta.starts_with(&expected_prefix),
                            "unexpected delta order: got {delta:?}, expected prefix {expected_prefix:?}"
                        );
                        received_deltas += 1;
                    }
                    WorkerSessionEvent::Normalized {
                        event:
                            NormalizedAgentEvent::TurnFinished {
                                stop_reason: TurnStopReason::Completed,
                                ..
                            },
                    } => {
                        turn_finished = true;
                    }
                    _ => {}
                }
            }
            WorkerClientEvent::Disconnected => {
                panic!("worker disconnected unexpectedly at seq {expected_seq}");
            }
            _ => {}
        }
    }

    assert_eq!(received_deltas, DELTA_COUNT);
    timeout(Duration::from_secs(10), ping_task)
        .await
        .expect("ping task timeout")
        .expect("ping task join");

    client.shutdown().await.expect("shutdown worker");
    timeout(Duration::from_secs(5), host_task)
        .await
        .expect("host exit timeout")
        .expect("host join")
        .expect("host ok");
}

#[tokio::test]
async fn worker_client_steer_turnがsession_hostと往復し成功_unsupported_invalid_stateを返す() {
    enum SteerBehavior {
        Ok,
        Unsupported,
        InvalidState,
    }

    struct SteerTestDriver {
        behavior: Arc<std::sync::Mutex<SteerBehavior>>,
        steered_inputs: Arc<std::sync::Mutex<Vec<DriverTurnInput>>>,
    }

    struct SteerTestSession {
        behavior: Arc<std::sync::Mutex<SteerBehavior>>,
        steered_inputs: Arc<std::sync::Mutex<Vec<DriverTurnInput>>>,
    }

    impl AgentDriver for SteerTestDriver {
        fn driver_id(&self) -> &str {
            "steer-test"
        }

        fn display_name(&self) -> &str {
            "Steer Test"
        }

        fn capabilities(&self) -> DriverCapabilities {
            test_driver_capabilities()
        }

        fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
            Box::pin(async { test_driver_availability() })
        }

        fn start_session<'a>(
            &'a self,
            _spec: SessionStartSpec,
            _event_tx: mpsc::Sender<NormalizedAgentEvent>,
        ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
            let behavior = Arc::clone(&self.behavior);
            let steered_inputs = Arc::clone(&self.steered_inputs);
            Box::pin(async move {
                Ok(Arc::new(SteerTestSession {
                    behavior,
                    steered_inputs,
                }) as Arc<dyn LiveSession>)
            })
        }
    }

    impl LiveSession for SteerTestSession {
        fn external_session_id(&self) -> Option<String> {
            None
        }

        fn send_turn<'a>(
            &'a self,
            _input: DriverTurnInput,
        ) -> BoxFuture<'a, Result<(), DriverError>> {
            Box::pin(async { Ok(()) })
        }

        fn steer_turn<'a>(
            &'a self,
            input: DriverTurnInput,
        ) -> BoxFuture<'a, Result<(), DriverError>> {
            let behavior = Arc::clone(&self.behavior);
            let steered_inputs = Arc::clone(&self.steered_inputs);
            Box::pin(async move {
                let mode = {
                    let guard = behavior.lock().unwrap();
                    match *guard {
                        SteerBehavior::Ok => 0,
                        SteerBehavior::Unsupported => 1,
                        SteerBehavior::InvalidState => 2,
                    }
                };
                match mode {
                    0 => {
                        steered_inputs.lock().unwrap().push(input);
                        Ok(())
                    }
                    1 => Err(DriverError::Unsupported(
                        "mid-turn steering is not supported".to_owned(),
                    )),
                    _ => Err(DriverError::InvalidState(
                        "no active turn to steer".to_owned(),
                    )),
                }
            })
        }

        fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
            Box::pin(async { Ok(()) })
        }

        fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let tmp = TempDir::new().expect("tempdir");
    let workspace_dir = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).expect("create ws");

    let listener = IpcListener::bind_loopback_tcp().await.expect("bind");
    let transport = listener.transport();
    let token = WorkerToken::generate().expect("token");
    let worker_id = "wrk_steer_roundtrip";

    let behavior = Arc::new(std::sync::Mutex::new(SteerBehavior::Ok));
    let steered_inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn AgentDriver> = Arc::new(SteerTestDriver {
        behavior: Arc::clone(&behavior),
        steered_inputs: Arc::clone(&steered_inputs),
    });

    let host_config = SessionHostConfig::new(worker_id, tmp.path().to_path_buf());
    let host_token = token.clone();
    let host_task = tokio::spawn(async move {
        run_session_host(listener, host_token, host_config, vec![driver]).await
    });

    let meta = make_metadata(
        worker_id,
        WorkerKind::Session,
        "ses_steer_rt",
        Some("steer-test"),
        transport,
    );

    let (client, info, _events) = WorkerClient::connect_with_metadata(meta, &token, 0, None)
        .await
        .expect("connect");
    assert!(info.capabilities.contains("steer.v1"));

    // セッション開始前は InvalidState (conflict)
    let before_start = client
        .steer_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_0".to_owned(),
            prompt: "before start".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect_err("steer before start_session must fail");
    match before_start {
        nexum_worker::WorkerError::CommandFailed { code, .. } => {
            assert_eq!(code, "conflict");
        }
        other => panic!("unexpected error before start: {other:?}"),
    }

    client
        .start_session(StartSessionParams {
            reasoning_effort: None,
            session_id: "ses_steer_rt".to_owned(),
            driver_id: "steer-test".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: workspace_dir.to_string_lossy().into_owned(),
            },
            resume_external_id: None,
            fork_session: false,
            model_override: None,
            harness_name: None,
            harness_role: None,
            provider_endpoint_overrides: BTreeMap::new(),
            builtin_mcp_tools: Vec::new(),
            workspace_roots: BTreeMap::new(),
        })
        .await
        .expect("start session");

    // 1. 成功往復
    let ok_input = DriverTurnInput {
        reasoning_effort: None,
        turn_id: "turn_1".to_owned(),
        prompt: "steer ok".to_owned(),
        permission_mode: nexum_contracts::PermissionMode::AutoEdit,
        attachments: Vec::new(),
    };
    client.steer_turn(ok_input.clone()).await.expect("steer ok");
    assert_eq!(steered_inputs.lock().unwrap().as_slice(), &[ok_input]);

    // 2. Unsupported 往復 -> unsupported_capability
    *behavior.lock().unwrap() = SteerBehavior::Unsupported;
    let unsupported_err = client
        .steer_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_2".to_owned(),
            prompt: "steer unsupported".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect_err("steer unsupported must fail");
    match unsupported_err {
        nexum_worker::WorkerError::CommandFailed { code, message } => {
            assert_eq!(code, "unsupported_capability");
            assert!(message.contains("not supported"));
        }
        other => panic!("unexpected unsupported error: {other:?}"),
    }

    // 3. InvalidState 往復 -> conflict
    *behavior.lock().unwrap() = SteerBehavior::InvalidState;
    let invalid_state_err = client
        .steer_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_3".to_owned(),
            prompt: "steer invalid state".to_owned(),
            permission_mode: nexum_contracts::PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect_err("steer invalid state must fail");
    match invalid_state_err {
        nexum_worker::WorkerError::CommandFailed { code, message } => {
            assert_eq!(code, "conflict");
            assert!(message.contains("no active turn"));
        }
        other => panic!("unexpected invalid_state error: {other:?}"),
    }

    client.shutdown().await.expect("shutdown worker");
    timeout(Duration::from_secs(5), host_task)
        .await
        .expect("host exit timeout")
        .expect("host join")
        .expect("host ok");
}

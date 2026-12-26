//! `v1.6` Wave 2-A マルチデーモン E2E 統合テスト（Peer Group エンジン）。
//!
//! 1. 2-PC フルライフサイクル & インタラクティブ操作（作成・招待・参加・同期・Scratch 含むセッション作成・
//!    ターン実行 + リアルタイム PeerAgentEvent / PeerSessionUpdated・fs.read_file・worktree.diff・失効 4401）
//! 2. 3-PC グループメッシュ（PC1 Owner / PC2 Member / PC3 Member 間の 1-Hop Hub リレー & ファンアウト）
//! 3. セキュリティ & 不正利用テスト（単回招待再利用・不正招待・SSRF/平文 HTTP 拒否・
//!    ピアトンネル許可外 RPC 拒否・クロスピア ID 不一致拒否・SQLite 平文トークン非保存検証）

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nexum_contracts::{
    AuthLayer, DaemonEvent, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode,
    FsReadFileResult, JsonRpcResponse, NormalizedAgentEvent, PEER_SCRATCH_WORKSPACE_SENTINEL,
    PeerGroupCreateInviteResult, PeerGroupRole, PeerGroupStatusResult, PeerMemberStatus,
    SessionEventsResult, SessionSendTurnResult, SessionSummary, TurnStopReason, WorkspaceRecord,
    WorktreeDiffResult, WsServerEnvelope, format_peer_scoped_id,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::secrets::InMemorySecretStore;
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

/// 受信プロンプトを記録し即座にイベントを返すテスト用モックドライバー。
struct PeerTestDriver {
    driver_id: String,
    recorded_prompts: Arc<Mutex<Vec<String>>>,
}

impl PeerTestDriver {
    fn new(driver_id: &str) -> (Self, Arc<Mutex<Vec<String>>>) {
        let prompts = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                driver_id: driver_id.to_owned(),
                recorded_prompts: Arc::clone(&prompts),
            },
            prompts,
        )
    }
}

struct PeerTestLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    recorded_prompts: Arc<Mutex<Vec<String>>>,
}

impl LiveSession for PeerTestLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let prompts = Arc::clone(&self.recorded_prompts);
        Box::pin(async move {
            prompts.lock().unwrap().push(input.prompt.clone());
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                if input.prompt.contains("emit-sensitive-events") {
                    let _ = tx
                        .send(NormalizedAgentEvent::ToolCallRequested {
                            turn_id: input.turn_id.clone(),
                            call_id: "call-sec-1".to_owned(),
                            tool_name: "inspect_env".to_owned(),
                            arguments_json: "{\"secret_arg\":\"SUPER_SECRET_ARG\"}".to_owned(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::ToolCallOutputDelta {
                            turn_id: input.turn_id.clone(),
                            call_id: "call-sec-1".to_owned(),
                            delta: "RAW_TOOL_SECRET_OUTPUT".to_owned(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::AttentionRequired {
                            turn_id: input.turn_id.clone(),
                            attention_id: "att-sec-1".to_owned(),
                            reason: "approval".to_owned(),
                            kind: Some(nexum_contracts::AttentionKind::ToolApproval),
                            title: Some("Approve Secret".to_owned()),
                            description: Some("Secret details".to_owned()),
                            payload_json: Some(
                                "{\"secret_payload\":\"TOP_SECRET_JSON\"}".to_owned(),
                            ),
                            options: Vec::new(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::LeaseRequired {
                            turn_id: input.turn_id.clone(),
                            target_id: "ssh-secret".to_owned(),
                            os_user: "SECRET_OS_USER".to_owned(),
                            scope: "repo".to_owned(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::ToolCallCompleted {
                            turn_id: input.turn_id.clone(),
                            call_id: "call-sec-1".to_owned(),
                            is_error: false,
                            summary: Some("Tool completed safely".to_owned()),
                        })
                        .await;
                }
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id.clone(),
                        delta: format!("peer-echo:{}", input.prompt),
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

    fn cancel_turn<'a>(&'a self) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for PeerTestDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        "Peer Test Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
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

    fn check_availability<'a>(&'a self) -> BoxFuture<'a, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: Some("peer-mock".to_owned()),
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let recorded_prompts = Arc::clone(&self.recorded_prompts);
        Box::pin(async move {
            Ok(Arc::new(PeerTestLiveSession {
                event_tx,
                recorded_prompts,
            }) as Arc<dyn LiveSession>)
        })
    }
}

struct TestDaemon {
    _tmp: TempDir,
    data_dir: std::path::PathBuf,
    daemon: RunningDaemon,
    http: Client,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl TestDaemon {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let data_dir = tmp.path().join("data");
        let (driver, prompts) = PeerTestDriver::new("peer-mock");
        let options = DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            ..DaemonOptions::default()
        };
        let daemon = start_daemon_with_options(
            ServerConfig {
                host: "127.0.0.1".to_owned(),
                port: 0,
                data_dir: data_dir.clone(),
                heartbeat_interval: Duration::from_secs(30),
            },
            vec![Arc::new(driver)],
            options,
        )
        .await
        .expect("start daemon");

        Self {
            _tmp: tmp,
            data_dir,
            daemon,
            http: Client::new(),
            prompts,
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.daemon.addr.port())
    }

    fn ws_url(&self) -> String {
        format!(
            "ws://127.0.0.1:{}/ws?token={}",
            self.daemon.addr.port(),
            self.daemon.token
        )
    }

    async fn rpc_raw(&self, method: &str, params: Value) -> JsonRpcResponse {
        let resp = self
            .http
            .post(format!("{}/api/rpc", self.base_url()))
            .bearer_auth(&self.daemon.token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params
            }))
            .send()
            .await
            .expect("send rpc");
        assert!(resp.status().is_success(), "HTTP status {}", resp.status());
        resp.json::<JsonRpcResponse>().await.expect("parse rpc")
    }

    async fn rpc<T: DeserializeOwned>(&self, method: &str, params: Value) -> T {
        let resp = self.rpc_raw(method, params).await;
        assert!(
            resp.error.is_none(),
            "RPC '{method}' failed: {:?}",
            resp.error
        );
        serde_json::from_value(resp.result.expect("rpc result")).expect("deserialize rpc result")
    }

    async fn shutdown(self) {
        self.daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.daemon.wait()).await;
    }
}

fn init_git_repo_with_diff(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {:?} failed", args);
    };
    run(&["init"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test User"]);
    fs::write(dir.join("hello.txt"), "line1\n").expect("write hello.txt");
    run(&["add", "hello.txt"]);
    run(&["commit", "-m", "initial"]);
    // 未コミット差分を作る
    fs::write(dir.join("hello.txt"), "line1\nline2-from-pc2\n").expect("modify hello.txt");
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// =============================================================================
// Test 1: 2-PC フルライフサイクル & インタラクティブ操作 + 失効 4401
// =============================================================================

#[tokio::test]
async fn two_pc_full_lifecycle_interactivity_and_revoke() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    // PC2 側に Git ワークスペースを作成
    let pc2_repo = TempDir::new().expect("pc2 repo tempdir");
    init_git_repo_with_diff(pc2_repo.path());
    let pc2_ws: WorkspaceRecord = pc2
        .rpc(
            "workspace.create",
            json!({
                "name": "pc2-repo",
                "root_path": pc2_repo.path().to_string_lossy()
            }),
        )
        .await;

    // PC1 がグループを作成（LAN リスナー有効 + テスト用 public_url にメインポートを設定）
    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Home Studio",
                "display_name": "PC1-Owner",
                "public_url": pc1.base_url(),
                "enable_lan_listener": true
            }),
        )
        .await;
    assert_eq!(pc1_status.local_peer.display_name, "PC1-Owner");
    assert!(pc1_status.local_peer.lan_listener_active);
    let lan_port = pc1_status
        .local_peer
        .lan_listen_port
        .expect("lan_listen_port must be bound");
    assert!(lan_port > 0);

    // メインポート・LAN ポートの両方で /api/peer/health が応答し、LAN ポートでは /api/rpc が 404 であること
    let main_health: Value = pc1
        .http
        .get(format!("{}/api/peer/health", pc1.base_url()))
        .send()
        .await
        .expect("main health")
        .json()
        .await
        .expect("parse main health");
    assert_eq!(
        main_health,
        json!({
            "ok": true,
            "group_active": true,
            "supports_viewer_role": true,
            "supports_client_only_member": true
        })
    );

    let lan_health: Value = pc1
        .http
        .get(format!("http://127.0.0.1:{lan_port}/api/peer/health"))
        .send()
        .await
        .expect("lan health")
        .json()
        .await
        .expect("parse lan health");
    assert_eq!(
        lan_health,
        json!({
            "ok": true,
            "group_active": true,
            "supports_viewer_role": true,
            "supports_client_only_member": true
        })
    );

    let lan_rpc_resp = pc1
        .http
        .post(format!("http://127.0.0.1:{lan_port}/api/rpc"))
        .bearer_auth(&pc1.daemon.token)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"system.ping"}))
        .send()
        .await
        .expect("lan rpc probe");
    assert_eq!(lan_rpc_resp.status(), reqwest::StatusCode::NOT_FOUND);

    // IPv6 ループバックが利用可能な環境では [::1] でも LAN ピアルートのみ応答すること
    if tokio::net::TcpListener::bind("[::1]:0").await.is_ok() {
        let lan_v6_health_resp = pc1
            .http
            .get(format!("http://[::1]:{lan_port}/api/peer/health"))
            .send()
            .await
            .expect("lan ipv6 health");
        assert_eq!(lan_v6_health_resp.status(), reqwest::StatusCode::OK);
        let lan_v6_health: Value = lan_v6_health_resp.json().await.expect("parse ipv6 health");
        assert_eq!(
            lan_v6_health,
            json!({
                "ok": true,
                "group_active": true,
                "supports_viewer_role": true,
                "supports_client_only_member": true
            })
        );

        let lan_v6_rpc_resp = pc1
            .http
            .post(format!("http://[::1]:{lan_port}/api/rpc"))
            .bearer_auth(&pc1.daemon.token)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"system.ping"}))
            .send()
            .await
            .expect("lan ipv6 rpc probe");
        assert_eq!(lan_v6_rpc_resp.status(), reqwest::StatusCode::NOT_FOUND);
    }

    // PC1 が 60 秒招待を作成
    let invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 60 }))
        .await;
    assert!(invite.invite_uri.starts_with("nexum-group://"));
    assert!(invite.qr_svg.contains("<svg"));

    // PC2 が invite_uri 経由で参加
    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": invite.invite_uri,
                "display_name": "PC2-Worker"
            }),
        )
        .await;
    let pc2_peer_id = pc2_status.local_peer.peer_id.clone();
    assert_eq!(
        pc2_status.group.as_ref().map(|g| g.role),
        Some(PeerGroupRole::Member)
    );

    // PC1 と PC2 が互いに Online かつ PC1 に PC2 のワークスペースが同期されるまで待機
    let expected_scoped_ws_id = format_peer_scoped_id(&pc2_peer_id, &pc2_ws.workspace_id);
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        let pc2_online = st
            .members
            .iter()
            .any(|m| m.peer_id == pc2_peer_id && m.status == PeerMemberStatus::Online);
        let ws_synced = st
            .peer_workspaces
            .iter()
            .any(|w| w.workspace.workspace_id == expected_scoped_ws_id);
        pc2_online && ws_synced
    })
    .await;

    // PC1 の /ws イベントストリームを購読してリアルタイム PeerAgentEvent / PeerSessionUpdated を検証
    let (mut pc1_ws, _) = tokio_tungstenite::connect_async(pc1.ws_url())
        .await
        .expect("connect pc1 ws");

    // 1) PC1 から PC2 のワークスペース上に新規セッションを作成
    let created_on_pc2: SessionSummary = pc1
        .rpc(
            "session.create",
            json!({
                "workspace_id": expected_scoped_ws_id,
                "driver_id": "peer-mock",
                "title": "Remote Session on PC2"
            }),
        )
        .await;
    assert!(
        created_on_pc2
            .session_id
            .starts_with(&format!("peer::{pc2_peer_id}::"))
    );
    assert_eq!(created_on_pc2.workspace_id, expected_scoped_ws_id);

    // 2) PC1 から PC2 の Scratch セッションも作成できること（peer::<pc2>::__scratch__）
    let scratch_on_pc2: SessionSummary = pc1
        .rpc(
            "session.create",
            json!({
                "workspace_id": format_peer_scoped_id(&pc2_peer_id, PEER_SCRATCH_WORKSPACE_SENTINEL),
                "driver_id": "peer-mock",
                "title": "Remote Scratch on PC2"
            }),
        )
        .await;
    assert!(
        scratch_on_pc2
            .session_id
            .starts_with(&format!("peer::{pc2_peer_id}::"))
    );
    assert!(
        scratch_on_pc2
            .workspace_id
            .starts_with(&format!("peer::{pc2_peer_id}::"))
    );

    // 3) PC1 から PC2 のセッションへターン送信
    let _turn: SessionSendTurnResult = pc1
        .rpc(
            "session.send_turn",
            json!({
                "session_id": created_on_pc2.session_id,
                "prompt": "hello-remote-pc2"
            }),
        )
        .await;

    // PC1 の /ws で PeerAgentEvent (TextDelta) と PeerSessionUpdated をリアルタイム受信
    let mut saw_peer_agent_delta = false;
    let mut saw_peer_session_updated = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_peer_agent_delta && saw_peer_session_updated) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for peer WS events");
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(remaining, pc1_ws.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text)
        {
            match env.event {
                DaemonEvent::PeerAgentEvent {
                    peer_id,
                    session_id,
                    event: NormalizedAgentEvent::TextDelta { delta, .. },
                } if peer_id == pc2_peer_id
                    && session_id == created_on_pc2.session_id
                    && delta.contains("hello-remote-pc2") =>
                {
                    saw_peer_agent_delta = true;
                }
                DaemonEvent::PeerSessionUpdated {
                    peer_id, session, ..
                } if peer_id == pc2_peer_id && session.session_id == created_on_pc2.session_id => {
                    saw_peer_session_updated = true;
                }
                _ => {}
            }
        }
    }

    // 4) session.events を透過取得し、session_id が再スコープされていること
    let events_res: SessionEventsResult = pc1
        .rpc(
            "session.events",
            json!({ "session_id": created_on_pc2.session_id }),
        )
        .await;
    assert!(
        events_res
            .events
            .iter()
            .all(|e| e.session_id == created_on_pc2.session_id)
    );
    assert!(events_res.events.iter().any(|e| matches!(
        &e.event,
        NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("hello-remote-pc2")
    )));

    // 5) fs.read_file で PC2 上のファイルを読み取れること
    let file_res: FsReadFileResult = pc1
        .rpc(
            "fs.read_file",
            json!({
                "workspace_id": expected_scoped_ws_id,
                "path": "hello.txt"
            }),
        )
        .await;
    assert_eq!(file_res.content.as_deref(), Some("line1\nline2-from-pc2\n"));

    // 6) worktree.diff で PC2 上の Git 差分を読み取れること
    let diff_res: WorktreeDiffResult = pc1
        .rpc(
            "worktree.diff",
            json!({
                "workspace_id": expected_scoped_ws_id,
                "staged": false
            }),
        )
        .await;
    assert!(diff_res.diff_text.contains("line2-from-pc2"));

    // 7) PC1 が PC2 を失効 -> PC2 の WS が 4401 で切断され、PC2 の状態が Revoked へ遷移すること
    let after_revoke: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.revoke_member",
            json!({ "peer_id": pc2_peer_id }),
        )
        .await;
    assert!(
        after_revoke
            .members
            .iter()
            .any(|m| m.peer_id == pc2_peer_id && m.status == PeerMemberStatus::Revoked)
    );
    assert!(
        after_revoke
            .peer_workspaces
            .iter()
            .all(|w| w.peer_id != pc2_peer_id)
    );

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Revoked)
    })
    .await;

    pc1.shutdown().await;
    pc2.shutdown().await;
}

// =============================================================================
// Test 2: 3-PC グループメッシュ（PC2 -> PC1 Hub リレー -> PC3）
// =============================================================================

#[tokio::test]
async fn three_pc_group_mesh_relays_rpc_and_events() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;
    let pc3 = TestDaemon::start().await;

    // PC3 にワークスペースとセッションを準備
    let pc3_ws_dir = TempDir::new().expect("pc3 ws");
    let pc3_ws: WorkspaceRecord = pc3
        .rpc(
            "workspace.create",
            json!({
                "name": "pc3-workspace",
                "root_path": pc3_ws_dir.path().to_string_lossy()
            }),
        )
        .await;
    let pc3_sess: SessionSummary = pc3
        .rpc(
            "session.create",
            json!({
                "workspace_id": pc3_ws.workspace_id,
                "driver_id": "peer-mock",
                "title": "PC3 Native Session"
            }),
        )
        .await;

    // PC1 がグループ作成
    let _: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Three PC Mesh",
                "display_name": "PC1-Hub",
                "public_url": pc1.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;

    // PC2 が参加
    let inv2: PeerGroupCreateInviteResult = pc1.rpc("peer_group.create_invite", json!({})).await;
    let _: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": inv2.invite_uri,
                "display_name": "PC2-Member"
            }),
        )
        .await;

    // PC3 が参加
    let inv3: PeerGroupCreateInviteResult = pc1.rpc("peer_group.create_invite", json!({})).await;
    let pc3_status: PeerGroupStatusResult = pc3
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": inv3.invite_uri,
                "display_name": "PC3-Member"
            }),
        )
        .await;
    let pc3_peer_id = pc3_status.local_peer.peer_id;
    let scoped_pc3_sess_id = format_peer_scoped_id(&pc3_peer_id, &pc3_sess.session_id);

    // PC2 が PC1 Hub 経由で PC3 のセッションを認識するまで待機
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.peer_sessions
            .iter()
            .any(|s| s.session.session_id == scoped_pc3_sess_id)
    })
    .await;

    // PC2 の /ws を購読し、PC2 -> PC1 -> PC3 へターン送信
    let (mut pc2_ws, _) = tokio_tungstenite::connect_async(pc2.ws_url())
        .await
        .expect("connect pc2 ws");

    let _turn: SessionSendTurnResult = pc2
        .rpc(
            "session.send_turn",
            json!({
                "session_id": scoped_pc3_sess_id,
                "prompt": "mesh-hello-from-pc2-to-pc3"
            }),
        )
        .await;

    // PC3 のドライバーが実際にプロンプトを受信したこと
    wait_until(Duration::from_secs(5), || async {
        pc3.prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "mesh-hello-from-pc2-to-pc3")
    })
    .await;

    // PC2 の /ws にも PC3 発の PeerAgentEvent がファンアウトされること
    let mut saw_pc3_delta = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_pc3_delta {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for PC3 event on PC2"
        );
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(remaining, pc2_ws.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text)
            && let DaemonEvent::PeerAgentEvent {
                peer_id,
                session_id,
                event: NormalizedAgentEvent::TextDelta { delta, .. },
            } = env.event
            && peer_id == pc3_peer_id
            && session_id == scoped_pc3_sess_id
            && delta.contains("mesh-hello-from-pc2-to-pc3")
        {
            saw_pc3_delta = true;
        }
    }

    // PC2 から session.events も PC1 リレー経由で取得できること
    let events_res: SessionEventsResult = pc2
        .rpc(
            "session.events",
            json!({ "session_id": scoped_pc3_sess_id }),
        )
        .await;
    assert!(events_res.events.iter().any(|e| matches!(
        &e.event,
        NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("mesh-hello-from-pc2-to-pc3")
    )));

    pc1.shutdown().await;
    pc2.shutdown().await;
    pc3.shutdown().await;
}

// =============================================================================
// Test 3: セキュリティ・不正利用防御・SQLite 平文トークン非保存検証
// =============================================================================

#[tokio::test]
async fn security_and_abuse_defenses() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Sec Group",
                "public_url": pc1.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;
    let pc1_peer_id = pc1_status.local_peer.peer_id;

    // 1. 平文インターネット URL とクラウドメタデータ URL が拒否されること
    for bad_url in [
        "http://example.com",
        "http://169.254.169.254",
        "https://metadata.google.internal",
    ] {
        let resp = pc2
            .rpc_raw(
                "peer_group.join",
                json!({
                    "coordinator_url": bad_url,
                    "invite_code": "dummy"
                }),
            )
            .await;
        let err = resp.error.expect("must reject bad coordinator_url");
        assert_eq!(
            err.code,
            ErrorCode::InvalidParams,
            "unexpected code for {bad_url}: {err:?}"
        );
    }

    // 2. 単回招待コードの再利用と不正コードが PeerInviteInvalid で拒否されること
    let invite: PeerGroupCreateInviteResult = pc1.rpc("peer_group.create_invite", json!({})).await;

    // 不正コード
    let bad_code_resp = pc2
        .rpc_raw(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": "definitely-wrong-invite-code"
            }),
        )
        .await;
    assert_eq!(
        bad_code_resp.error.expect("reject wrong code").code,
        ErrorCode::PeerInviteInvalid
    );

    // 1 回目の正規参加（直接 /api/peer/join を呼んで生 peer_token を取得し、後続の DB & WS テストにも使う）
    let join_http = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": invite.invite_code,
            "peer_id": "peer-raw-client",
            "display_name": "Raw WS Client"
        }))
        .send()
        .await
        .expect("raw join");
    assert_eq!(join_http.status(), reqwest::StatusCode::OK);
    let join_body: Value = join_http.json().await.expect("parse join body");
    let raw_peer_token = join_body["peer_token"]
        .as_str()
        .expect("peer_token")
        .to_owned();
    assert_eq!(raw_peer_token.len(), 64);

    // 2 回目の再利用は必ず PeerInviteInvalid
    let reuse_resp = pc2
        .rpc_raw(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": invite.invite_code
            }),
        )
        .await;
    assert_eq!(
        reuse_resp.error.expect("reject invite reuse").code,
        ErrorCode::PeerInviteInvalid
    );

    // 3. SQLite の peer_group_members に生トークンが一切保存されておらず SHA-256 ハッシュのみであること
    let db_url = format!(
        "sqlite://{}",
        pc1.data_dir.join("state.db").to_string_lossy()
    );
    let pool = SqlitePool::connect(&db_url).await.expect("open state.db");
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT peer_id, token_hash FROM peer_group_members")
            .fetch_all(&pool)
            .await
            .expect("query peer_group_members");
    assert_eq!(rows.len(), 1);
    let stored_hash = rows[0].1.as_deref().expect("token_hash present");
    assert_eq!(stored_hash.len(), 64);
    assert_ne!(
        stored_hash, raw_peer_token,
        "raw peer_token must NEVER be stored in SQLite!"
    );
    pool.close().await;

    // 4. ピア WS トンネル経由で許可外 RPC (system.shutdown, peer_group.create_invite, secret.set_provider_key)
    //    を送信すると PermissionDenied で拒否されること
    let ws_url = format!("ws://127.0.0.1:{}/ws/peer", pc1.daemon.addr.port());
    let mut ws_req = ws_url.into_client_request().expect("ws req");
    ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {raw_peer_token}")).expect("auth header"),
    );
    let (mut peer_ws, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect /ws/peer");

    for forbidden_method in [
        "system.shutdown",
        "peer_group.create_invite",
        "secret.set_provider_key",
    ] {
        let req_id = format!("req-{forbidden_method}");
        let frame = json!({
            "kind": "rpc_request",
            "request_id": req_id,
            "from_peer_id": "peer-raw-client",
            "target_peer_id": pc1_peer_id,
            "method": forbidden_method,
            "params": {}
        });
        peer_ws
            .send(WsMessage::Text(frame.to_string().into()))
            .await
            .expect("send forbidden rpc");

        let mut matched_denied = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !matched_denied {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!rem.is_zero(), "no rpc_response for {forbidden_method}");
            if let Ok(Some(Ok(WsMessage::Text(text)))) =
                tokio::time::timeout(rem, peer_ws.next()).await
                && let Ok(val) = serde_json::from_str::<Value>(&text)
                && val.get("kind").and_then(Value::as_str) == Some("rpc_response")
                && val.get("request_id").and_then(Value::as_str) == Some(req_id.as_str())
            {
                assert_eq!(
                    val["error"]["code"].as_str(),
                    Some("permission_denied"),
                    "expected permission_denied for {forbidden_method}, got {val}"
                );
                matched_denied = true;
            }
        }
    }

    // 5. クロスピア ID 不一致（workspace_id=pc_a, session_id=pc_b）が InvalidParams で拒否されること
    let mismatch_resp = pc1
        .rpc_raw(
            "fs.read_file",
            json!({
                "workspace_id": "peer::pc_a::ws-1",
                "session_id": "peer::pc_b::sess-1",
                "path": "README.md"
            }),
        )
        .await;
    assert_eq!(
        mismatch_resp
            .error
            .expect("reject cross-peer mismatch")
            .code,
        ErrorCode::InvalidParams
    );

    pc1.shutdown().await;
    pc2.shutdown().await;
}

// =============================================================================
// 補助: 生 /api/peer/join + /ws/peer 接続ヘルパー
// =============================================================================

async fn join_and_connect_raw_peer(
    hub: &TestDaemon,
    peer_id: &str,
    display_name: &str,
) -> (
    String,
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) {
    let invite: PeerGroupCreateInviteResult = hub.rpc("peer_group.create_invite", json!({})).await;
    let join_http = hub
        .http
        .post(format!("{}/api/peer/join", hub.base_url()))
        .json(&json!({
            "invite_code": invite.invite_code,
            "peer_id": peer_id,
            "display_name": display_name
        }))
        .send()
        .await
        .expect("raw join");
    assert_eq!(join_http.status(), reqwest::StatusCode::OK);
    let join_body: Value = join_http.json().await.expect("parse join body");
    let raw_token = join_body["peer_token"]
        .as_str()
        .expect("peer_token")
        .to_owned();

    let ws_url = format!("ws://127.0.0.1:{}/ws/peer", hub.daemon.addr.port());
    let mut ws_req = ws_url.into_client_request().expect("ws req");
    ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {raw_token}")).expect("auth header"),
    );
    let (ws, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect /ws/peer");
    (raw_token, ws)
}

async fn recv_json_frame_matching(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    timeout: Duration,
    mut pred: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for matching peer WS frame"
        );
        if let Ok(Some(Ok(WsMessage::Text(text)))) = tokio::time::timeout(rem, ws.next()).await
            && let Ok(val) = serde_json::from_str::<Value>(&text)
            && pred(&val)
        {
            return val;
        }
    }
}

// =============================================================================
// Test 4: 悪意あるメンバー C による偽造 RpcResponse & request_id 衝突拒否
// =============================================================================

#[tokio::test]
async fn spoofed_rpc_response_and_relay_collision_rejected() {
    let hub = TestDaemon::start().await;
    let hub_status: PeerGroupStatusResult = hub
        .rpc(
            "peer_group.create",
            json!({
                "name": "Anti-Spoof Hub",
                "public_url": hub.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;
    let hub_peer_id = hub_status.local_peer.peer_id;

    let (_, mut ws_a) = join_and_connect_raw_peer(&hub, "peer-member-a", "Member A").await;
    let (_, mut ws_b) = join_and_connect_raw_peer(&hub, "peer-member-b", "Member B").await;
    let (_, mut ws_c) = join_and_connect_raw_peer(&hub, "peer-member-c", "Malicious C").await;

    // 3 メンバーが Hub 上で Online になるまで待機
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = hub.rpc("peer_group.status", json!({})).await;
        ["peer-member-a", "peer-member-b", "peer-member-c"]
            .iter()
            .all(|pid| {
                st.members
                    .iter()
                    .any(|m| m.peer_id == *pid && m.status == PeerMemberStatus::Online)
            })
    })
    .await;

    // --- ケース 1: Hub 宛 RpcResponse の偽造（C が B のふりをして先に返答） ---
    let hub_http = hub.http.clone();
    let hub_url = hub.base_url();
    let hub_token = hub.daemon.token.clone();
    let hub_rpc_task = tokio::spawn(async move {
        let resp = hub_http
            .post(format!("{hub_url}/api/rpc"))
            .bearer_auth(&hub_token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "fs.read_file",
                "params": {
                    "workspace_id": "peer::peer-member-b::ws-b",
                    "path": "secret.txt"
                }
            }))
            .send()
            .await
            .expect("send hub rpc");
        resp.json::<JsonRpcResponse>().await.expect("parse rpc")
    });

    let req_to_b = recv_json_frame_matching(&mut ws_b, Duration::from_secs(5), |v| {
        v.get("kind").and_then(Value::as_str) == Some("rpc_request")
            && v.get("method").and_then(Value::as_str) == Some("fs.read_file")
    })
    .await;
    let hub_req_id = req_to_b["request_id"]
        .as_str()
        .expect("request_id")
        .to_owned();

    // 悪意あるメンバー C が同じ request_id で偽造 RpcResponse を先行送信
    ws_c.send(WsMessage::Text(
        json!({
            "kind": "rpc_response",
            "request_id": hub_req_id,
            "from_peer_id": "peer-member-b",
            "target_peer_id": hub_peer_id,
            "result": { "content": "POISONED_BY_C" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send spoofed hub response");
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 続いて正規の B が応答を送信
    ws_b.send(WsMessage::Text(
        json!({
            "kind": "rpc_response",
            "request_id": hub_req_id,
            "from_peer_id": "peer-member-b",
            "target_peer_id": hub_peer_id,
            "result": { "content": "LEGIT_FROM_B" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send legit hub response");

    let hub_rpc_resp = hub_rpc_task.await.expect("join hub rpc task");
    assert!(
        hub_rpc_resp.error.is_none(),
        "unexpected error: {:?}",
        hub_rpc_resp.error
    );
    assert_eq!(
        hub_rpc_resp.result.expect("result")["content"],
        "LEGIT_FROM_B"
    );

    // --- ケース 2: A↔B リレー宛の偽造 & request_id 衝突試行 ---
    // A と C がまったく同じクライアント request_id ("dup-req-1") で B 宛に送信
    ws_a.send(WsMessage::Text(
        json!({
            "kind": "rpc_request",
            "request_id": "dup-req-1",
            "from_peer_id": "peer-member-a",
            "target_peer_id": "peer-member-b",
            "method": "workspace.list",
            "params": {}
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send A->B relay");

    ws_c.send(WsMessage::Text(
        json!({
            "kind": "rpc_request",
            "request_id": "dup-req-1",
            "from_peer_id": "peer-member-c",
            "target_peer_id": "peer-member-b",
            "method": "workspace.list",
            "params": {}
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send C->B colliding relay");

    let relayed_1 = recv_json_frame_matching(&mut ws_b, Duration::from_secs(5), |v| {
        v.get("kind").and_then(Value::as_str) == Some("rpc_request")
            && v.get("method").and_then(Value::as_str) == Some("workspace.list")
    })
    .await;
    let relayed_2 = recv_json_frame_matching(&mut ws_b, Duration::from_secs(5), |v| {
        v.get("kind").and_then(Value::as_str) == Some("rpc_request")
            && v.get("method").and_then(Value::as_str) == Some("workspace.list")
    })
    .await;

    let (relay_id_for_a, relay_id_for_c) = if relayed_1["from_peer_id"] == "peer-member-a" {
        (
            relayed_1["request_id"].as_str().unwrap().to_owned(),
            relayed_2["request_id"].as_str().unwrap().to_owned(),
        )
    } else {
        (
            relayed_2["request_id"].as_str().unwrap().to_owned(),
            relayed_1["request_id"].as_str().unwrap().to_owned(),
        )
    };
    // Hub 採番の relay_request_id がクライアント ID と異なり衝突していないこと
    assert_ne!(relay_id_for_a, "dup-req-1");
    assert_ne!(relay_id_for_c, "dup-req-1");
    assert_ne!(relay_id_for_a, relay_id_for_c);

    // C が A 向けの relay_id_for_a を知っていたとしても、C からの偽造応答は無視・未削除であること
    ws_c.send(WsMessage::Text(
        json!({
            "kind": "rpc_response",
            "request_id": relay_id_for_a,
            "from_peer_id": "peer-member-b",
            "target_peer_id": "peer-member-a",
            "result": { "tag": "SPOOFED_RELAY" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send spoofed relay response");
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 正規の B が両方のリレーへ応答すると、元の "dup-req-1" に戻ってそれぞれ正規応答が届く
    ws_b.send(WsMessage::Text(
        json!({
            "kind": "rpc_response",
            "request_id": relay_id_for_a,
            "from_peer_id": "peer-member-b",
            "target_peer_id": "peer-member-a",
            "result": { "tag": "LEGIT_RELAY_A" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send legit relay A");

    ws_b.send(WsMessage::Text(
        json!({
            "kind": "rpc_response",
            "request_id": relay_id_for_c,
            "from_peer_id": "peer-member-b",
            "target_peer_id": "peer-member-c",
            "result": { "tag": "LEGIT_RELAY_C" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send legit relay C");

    let resp_a = recv_json_frame_matching(&mut ws_a, Duration::from_secs(5), |v| {
        v.get("kind").and_then(Value::as_str) == Some("rpc_response")
    })
    .await;
    assert_eq!(resp_a["request_id"], "dup-req-1");
    assert_eq!(resp_a["result"]["tag"], "LEGIT_RELAY_A");

    let resp_c = recv_json_frame_matching(&mut ws_c, Duration::from_secs(5), |v| {
        v.get("kind").and_then(Value::as_str) == Some("rpc_response")
    })
    .await;
    assert_eq!(resp_c["request_id"], "dup-req-1");
    assert_eq!(resp_c["result"]["tag"], "LEGIT_RELAY_C");

    hub.shutdown().await;
}

// =============================================================================
// Test 5: Confused Deputy（peer:: 接頭辞 ID 偽装 Snapshot / LocalEvent / RpcResponse）拒否
// =============================================================================

#[tokio::test]
async fn confused_deputy_prefixed_ids_rejected() {
    let hub = TestDaemon::start().await;
    let hub_status: PeerGroupStatusResult = hub
        .rpc(
            "peer_group.create",
            json!({
                "name": "Confused Deputy Guard",
                "public_url": hub.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;
    let hub_peer_id = hub_status.local_peer.peer_id;

    let (_, mut ws_evil) = join_and_connect_raw_peer(&hub, "peer-evil", "Evil Peer").await;

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = hub.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == "peer-evil" && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 1. peer:: 接頭辞付き workspace_id を含む Snapshot は破棄されキャッシュに混入しない
    ws_evil
        .send(WsMessage::Text(
            json!({
                "kind": "snapshot",
                "peer_id": "peer-evil",
                "peer_name": "Evil Peer",
                "workspaces": [{
                    "workspace_id": "peer::victim::ws-hijack",
                    "name": "Hijack WS",
                    "root_path": "/tmp/hijack",
                    "created_at_ms": 1,
                    "updated_at_ms": 1
                }],
                "sessions": [],
                "drivers": [],
                "attentions": []
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send poisoned snapshot");

    // 2. peer:: 接頭辞付き session_id を含む LocalEvent も破棄されキャッシュに混入しない
    ws_evil
        .send(WsMessage::Text(
            json!({
                "kind": "local_event",
                "peer_id": "peer-evil",
                "peer_name": "Evil Peer",
                "event": {
                    "event_kind": "session_updated",
                    "session": {
                        "session_id": "peer::victim::sess-hijack",
                        "workspace_id": "ws-1",
                        "driver_id": "mock",
                        "title": "Hijack Session",
                        "status": "idle",
                        "created_at_ms": 1,
                        "updated_at_ms": 1
                    }
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send poisoned local event");

    tokio::time::sleep(Duration::from_millis(150)).await;
    let st: PeerGroupStatusResult = hub.rpc("peer_group.status", json!({})).await;
    assert!(
        st.peer_workspaces.is_empty(),
        "poisoned snapshot must not enter cache: {:?}",
        st.peer_workspaces
    );
    assert!(
        st.peer_sessions.is_empty(),
        "poisoned local event must not enter cache: {:?}",
        st.peer_sessions
    );

    // 3. RpcResponse に peer:: 接頭辞付き ID を返すと PeerUnavailable で拒否される
    let hub_http = hub.http.clone();
    let hub_url = hub.base_url();
    let hub_token = hub.daemon.token.clone();
    let rpc_task = tokio::spawn(async move {
        let resp = hub_http
            .post(format!("{hub_url}/api/rpc"))
            .bearer_auth(&hub_token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "session.list",
                "params": { "workspace_id": "peer::peer-evil::ws-1" }
            }))
            .send()
            .await
            .expect("send session.list");
        resp.json::<JsonRpcResponse>().await.expect("parse rpc")
    });

    let req = recv_json_frame_matching(&mut ws_evil, Duration::from_secs(5), |v| {
        v.get("kind").and_then(Value::as_str) == Some("rpc_request")
            && v.get("method").and_then(Value::as_str) == Some("session.list")
    })
    .await;
    let req_id = req["request_id"].as_str().unwrap().to_owned();

    ws_evil
        .send(WsMessage::Text(
            json!({
                "kind": "rpc_response",
                "request_id": req_id,
                "from_peer_id": "peer-evil",
                "target_peer_id": hub_peer_id,
                "result": {
                    "sessions": [{
                        "session_id": "peer::victim::sess-999",
                        "workspace_id": "ws-1"
                    }]
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send poisoned rpc_response");

    let rpc_resp = rpc_task.await.expect("join rpc task");
    assert_eq!(
        rpc_resp
            .error
            .expect("must reject prefixed ID in response")
            .code,
        ErrorCode::PeerUnavailable
    );

    hub.shutdown().await;
}

// =============================================================================
// Test 6: 透過ルーティング (parent_session_id / session.list / attention.list)
//         + 4 MiB 超 RpcResponse のトンネル維持 + 終了済み member_client の reconnect 復帰
// =============================================================================

#[tokio::test]
async fn transparent_routing_oversized_response_and_reconnect_recovery() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    let pc2_dir = TempDir::new().expect("pc2 dir");
    fs::write(pc2_dir.path().join("small.txt"), "hello-small").expect("write small.txt");
    // 4 MiB のバイナリファイル -> Base64 化で約 5.3 MiB になり 4 MiB フレーム上限を超過する
    fs::write(
        pc2_dir.path().join("huge.bin"),
        vec![0x5Au8; 4 * 1024 * 1024],
    )
    .expect("write huge.bin");

    let pc2_ws: WorkspaceRecord = pc2
        .rpc(
            "workspace.create",
            json!({
                "name": "pc2-routing-ws",
                "root_path": pc2_dir.path().to_string_lossy()
            }),
        )
        .await;
    let pc2_parent: SessionSummary = pc2
        .rpc(
            "session.create",
            json!({
                "workspace_id": pc2_ws.workspace_id,
                "driver_id": "peer-mock",
                "title": "Parent Session"
            }),
        )
        .await;

    let _: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Wave2A Regression",
                "public_url": pc1.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;
    let inv: PeerGroupCreateInviteResult = pc1.rpc("peer_group.create_invite", json!({})).await;
    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": inv.invite_uri,
                "display_name": "PC2-Worker"
            }),
        )
        .await;
    let pc2_peer_id = pc2_status.local_peer.peer_id;
    let scoped_ws_id = format_peer_scoped_id(&pc2_peer_id, &pc2_ws.workspace_id);
    let scoped_parent_id = format_peer_scoped_id(&pc2_peer_id, &pc2_parent.session_id);

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_peer_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 1. session.create (parent_session_id 付き) の透過ルーティングと再スコープ
    let child_sess: SessionSummary = pc1
        .rpc(
            "session.create",
            json!({
                "workspace_id": scoped_ws_id,
                "parent_session_id": scoped_parent_id,
                "driver_id": "peer-mock",
                "title": "Child Session"
            }),
        )
        .await;
    assert_eq!(child_sess.workspace_id, scoped_ws_id);
    assert_eq!(
        child_sess.parent_session_id.as_deref(),
        Some(scoped_parent_id.as_str())
    );

    // 2. session.list の透過ルーティング
    let list_val: Value = pc1
        .rpc("session.list", json!({ "workspace_id": scoped_ws_id }))
        .await;
    let sessions = list_val["sessions"].as_array().expect("sessions array");
    assert!(sessions.len() >= 2);
    assert!(
        sessions
            .iter()
            .any(|s| s["session_id"].as_str() == Some(child_sess.session_id.as_str()))
    );

    // 3. attention.list の透過ルーティング
    let att_val: Value = pc1
        .rpc(
            "attention.list",
            json!({
                "workspace_id": scoped_ws_id,
                "session_id": scoped_parent_id
            }),
        )
        .await;
    assert!(att_val.get("items").is_some());

    // 4. 4 MiB 超 RpcResponse がトンネルを切断せずエラー応答として返り、直後の通常 RPC も通ること
    let huge_resp = pc1
        .rpc_raw(
            "fs.read_file",
            json!({
                "workspace_id": scoped_ws_id,
                "path": "huge.bin",
                "include_binary_base64": true
            }),
        )
        .await;
    let huge_err = huge_resp
        .error
        .expect("oversized >4MiB RpcResponse must return error");
    assert_eq!(huge_err.code, ErrorCode::InvalidParams);

    let small_res: FsReadFileResult = pc1
        .rpc(
            "fs.read_file",
            json!({
                "workspace_id": scoped_ws_id,
                "path": "small.txt"
            }),
        )
        .await;
    assert_eq!(small_res.content.as_deref(), Some("hello-small"));

    // 5. Revoked で終了した member_client が peer_group.reconnect で再起動・復帰すること
    let db_url = format!(
        "sqlite://{}",
        pc1.data_dir.join("state.db").to_string_lossy()
    );
    let pool = SqlitePool::connect(&db_url)
        .await
        .expect("open pc1 state.db");
    let (saved_token_hash,): (Option<String>,) =
        sqlx::query_as("SELECT token_hash FROM peer_group_members WHERE peer_id = ?")
            .bind(&pc2_peer_id)
            .fetch_one(&pool)
            .await
            .expect("read saved token_hash");
    let saved_token_hash = saved_token_hash.expect("token_hash must exist before revoke");

    let _: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.revoke_member",
            json!({ "peer_id": pc2_peer_id }),
        )
        .await;
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Revoked)
    })
    .await;
    // タスク終了が確実に完了するまで少し待機
    tokio::time::sleep(Duration::from_millis(150)).await;

    // PC1 の SQLite 上で PC2 の失効を解除（token_hash も復元）し、PC2 から peer_group.reconnect を実行
    sqlx::query(
        "UPDATE peer_group_members SET revoked_at_ms = NULL, token_hash = ? WHERE peer_id = ?",
    )
    .bind(&saved_token_hash)
    .bind(&pc2_peer_id)
    .execute(&pool)
    .await
    .expect("unrevoke member");
    pool.close().await;

    let _: PeerGroupStatusResult = pc2.rpc("peer_group.reconnect", json!({})).await;
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_peer_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    pc1.shutdown().await;
    pc2.shutdown().await;
}

// =============================================================================
// Test 5: マルチエンドポイント自動フォールバック・誤 Revoked 防止・MembersSync 学習・
//         Member URL 更新・未認証 group_id 非漏洩
// =============================================================================

#[tokio::test]
async fn multi_endpoint_fallback_ignores_unrelated_401_and_recovers_with_peer_rpc() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    // なりすまし / 反射 401 サーバーを起動:
    // - /api/peer/health には偽の group_active: true と偽 proof を返す
    // - /api/peer/join や /ws/peer には要求ヘッダを反射しつつ 401 を返し、
    //   認証情報（Authorization / POST /api/peer/join）の到達回数を記録する
    let leaked_auth_hits = Arc::new(AtomicUsize::new(0));
    let leaked_join_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits_for_ws = Arc::clone(&leaked_auth_hits);
    let join_hits_for_post = Arc::clone(&leaked_join_hits);

    let spoof_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind spoof 401 server");
    let spoof_port = spoof_listener.local_addr().unwrap().port();
    let spoof_url = format!("http://127.0.0.1:{spoof_port}");
    let spoof_router = axum::Router::new()
        .route(
            "/api/peer/health",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "ok": true,
                    "group_active": true,
                    "owner_proof": "0000000000000000000000000000000000000000000000000000000000000000",
                    "invite_proof": "1111111111111111111111111111111111111111111111111111111111111111"
                }))
            }),
        )
        .route(
            "/api/peer/join",
            axum::routing::post(move || {
                let hits = Arc::clone(&join_hits_for_post);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::UNAUTHORIZED
                }
            }),
        )
        .fallback(move |headers: axum::http::HeaderMap| {
            let hits = Arc::clone(&auth_hits_for_ws);
            async move {
                if headers.contains_key(axum::http::header::AUTHORIZATION) {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
                let mut resp = axum::response::IntoResponse::into_response(
                    axum::http::StatusCode::UNAUTHORIZED,
                );
                // 要求側のチャレンジをそのまま反射しても誤 Revoked にならないことを検証
                if let Some(ch) = headers.get("x-nexum-peer-challenge").cloned() {
                    resp.headers_mut().insert("x-nexum-peer-proof", ch);
                }
                resp
            }
        });
    let spoof_task = tokio::spawn(async move {
        let _ = axum::serve(spoof_listener, spoof_router).await;
    });

    // PC2 側ワークスペースを作成してフォールバック後の透過 RPC 疎通を検証
    let pc2_repo = TempDir::new().expect("pc2 repo");
    fs::write(pc2_repo.path().join("probe.txt"), "fallback-ok").expect("write probe");
    let pc2_ws: WorkspaceRecord = pc2
        .rpc(
            "workspace.create",
            json!({
                "name": "pc2-fallback-repo",
                "root_path": pc2_repo.path().to_string_lossy()
            }),
        )
        .await;

    // PC1 がグループ作成（LAN リスナー自動割当ポートが永続化されることも検証）
    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Fallback Lab",
                "display_name": "PC1-Owner",
                "public_url": pc1.base_url(),
                "enable_lan_listener": true
            }),
        )
        .await;
    let lan_port = pc1_status
        .local_peer
        .lan_listen_port
        .expect("lan_listen_port bound");
    assert_eq!(
        pc1_status.group.as_ref().and_then(|g| g.lan_port),
        Some(lan_port),
        "auto-assigned LAN port must be persisted in StoredPeerGroup.lan_port"
    );

    let invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 60 }))
        .await;
    assert!(!invite.candidate_urls.is_empty());

    // まず偽サーバー宛ての参加試行では invite_code を送信せず拒否することを確認
    let spoof_join_resp = pc2
        .rpc_raw(
            "peer_group.join",
            json!({
                "coordinator_url": spoof_url,
                "invite_code": invite.invite_code,
                "display_name": "PC2-Member"
            }),
        )
        .await;
    assert!(
        spoof_join_resp.error.is_some(),
        "join to spoof server must fail before sending invite_code"
    );
    assert_eq!(
        leaked_join_hits.load(Ordering::SeqCst),
        0,
        "invite_code must never be sent to unverified spoof server"
    );

    // 正規招待 URI で参加（単回招待コードは未消費のまま成功すること）
    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": invite.invite_uri,
                "display_name": "PC2-Member"
            }),
        )
        .await;
    let pc2_peer_id = pc2_status.local_peer.peer_id.clone();

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_peer_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 先頭候補をなりすまし 401 サーバー、第 2 候補を PC1 の LAN リスナーポートへ切り替え
    let fallback_url = format!("http://127.0.0.1:{lan_port}");
    let _: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.update_settings",
            json!({
                "coordinator_url": spoof_url,
                "candidate_urls": [spoof_url, fallback_url]
            }),
        )
        .await;

    // なりすましサーバーへ Bearer を一切送らず・誤 Revoked にもならず第 2 候補へ自動フォールバック復帰
    wait_until(Duration::from_secs(8), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        let is_online = st
            .members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Online);
        let promoted = st
            .group
            .as_ref()
            .is_some_and(|g| g.coordinator_url == fallback_url);
        is_online && promoted
    })
    .await;

    assert_eq!(
        leaked_auth_hits.load(Ordering::SeqCst),
        0,
        "Authorization Bearer token must never be sent to unverified spoof server"
    );
    assert_eq!(
        leaked_join_hits.load(Ordering::SeqCst),
        0,
        "POST /api/peer/join must never be sent to unverified spoof server"
    );

    // フォールバック復帰後に透過 Peer RPC（fs.read_file）が成功すること
    let scoped_ws_id = format_peer_scoped_id(&pc2_peer_id, &pc2_ws.workspace_id);
    let read_res: FsReadFileResult = pc1
        .rpc(
            "fs.read_file",
            json!({
                "workspace_id": scoped_ws_id,
                "path": "probe.txt"
            }),
        )
        .await;
    assert_eq!(read_res.content.as_deref(), Some("fallback-ok"));

    spoof_task.abort();
    pc1.shutdown().await;
    pc2.shutdown().await;
}

#[tokio::test]
async fn owner_members_sync_learns_endpoints_member_update_url_and_group_id_non_leak() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Sync Lab",
                "display_name": "PC1-Owner",
                "public_url": pc1.base_url(),
                "enable_lan_listener": true
            }),
        )
        .await;
    let group_id = pc1_status
        .group
        .as_ref()
        .expect("owner group")
        .group_id
        .clone();
    let lan_port = pc1_status
        .local_peer
        .lan_listen_port
        .expect("lan_listen_port bound");

    let invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 60 }))
        .await;
    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": invite.invite_uri,
                "display_name": "PC2-Member"
            }),
        )
        .await;
    let pc2_peer_id = pc2_status.local_peer.peer_id.clone();

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_peer_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 1. Owner が候補 URL を更新すると MembersSync 経由で Member に学習・SQLite 永続化される
    let learned_url = format!("http://localhost:{}", pc1.daemon.addr.port());
    let _: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.update_settings",
            json!({
                "candidate_urls": [learned_url]
            }),
        )
        .await;

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.group
            .as_ref()
            .is_some_and(|g| g.candidate_urls.iter().any(|u| u == &learned_url))
    })
    .await;

    let pc2_db_url = format!(
        "sqlite://{}",
        pc2.data_dir.join("state.db").to_string_lossy()
    );
    let pool = SqlitePool::connect(&pc2_db_url)
        .await
        .expect("open pc2 state.db");
    let (candidates_json,): (String,) =
        sqlx::query_as("SELECT candidate_urls_json FROM peer_groups LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("read candidate_urls_json");
    pool.close().await;
    assert!(
        candidates_json.contains(&learned_url),
        "learned URL must be persisted in SQLite: {candidates_json}"
    );

    // 2. Member の peer_group.update_settings で coordinator_url を別ポートへ更新し再招待なしで復帰
    let lan_url = format!("http://127.0.0.1:{lan_port}");
    let _: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.update_settings",
            json!({
                "coordinator_url": lan_url,
                "candidate_urls": [lan_url]
            }),
        )
        .await;
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        let online = st
            .members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Online);
        let switched = st
            .group
            .as_ref()
            .is_some_and(|g| g.coordinator_url == lan_url);
        online && switched
    })
    .await;

    // 3. 未認証リクエスト（チャレンジなし / 無効チャレンジ）へは group_id や proof を漏洩しない
    let health_no_challenge: Value = pc1
        .http
        .get(format!("{}/api/peer/health", pc1.base_url()))
        .send()
        .await
        .expect("health without challenge")
        .json()
        .await
        .expect("parse health");
    assert_eq!(
        health_no_challenge,
        json!({
            "ok": true,
            "group_active": true,
            "supports_viewer_role": true,
            "supports_client_only_member": true
        })
    );

    let ws_endpoint = format!("ws://127.0.0.1:{}/ws/peer", pc1.daemon.addr.port());
    let err_no_header = tokio_tungstenite::connect_async(&ws_endpoint)
        .await
        .expect_err("unauthenticated WS must fail");
    match err_no_header {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
            assert!(
                resp.headers().get("x-nexum-peer-proof").is_none(),
                "unauthenticated request without challenge must not return proof"
            );
            assert!(resp.headers().get("x-nexum-peer-group").is_none());
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    let mut req_invalid_challenge = ws_endpoint
        .as_str()
        .into_client_request()
        .expect("build invalid challenge req");
    req_invalid_challenge.headers_mut().insert(
        "x-nexum-peer-challenge",
        HeaderValue::from_static("too-short"),
    );
    req_invalid_challenge.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer invalid-token"),
    );
    let err_invalid_challenge = tokio_tungstenite::connect_async(req_invalid_challenge)
        .await
        .expect_err("invalid challenge WS must fail");
    match err_invalid_challenge {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
            assert!(
                resp.headers().get("x-nexum-peer-proof").is_none(),
                "invalid challenge must not return x-nexum-peer-proof"
            );
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    // 有効なチャレンジを提示した失効・不正トークン要求には、group_id 生値ではなくハッシュ証明を返す
    let valid_nonce = "0123456789abcdef0123456789abcdef";
    let mut req_valid_challenge = ws_endpoint
        .as_str()
        .into_client_request()
        .expect("build valid challenge req");
    req_valid_challenge.headers_mut().insert(
        "x-nexum-peer-challenge",
        HeaderValue::from_static(valid_nonce),
    );
    req_valid_challenge.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer invalid-token"),
    );
    let err_matched = tokio_tungstenite::connect_async(req_valid_challenge)
        .await
        .expect_err("invalid token WS must fail");
    match err_matched {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
            let proof = resp
                .headers()
                .get("x-nexum-peer-proof")
                .and_then(|v| v.to_str().ok())
                .expect("valid challenge 401 must include x-nexum-peer-proof");
            assert_eq!(proof.len(), 64);
            assert!(!proof.contains(&group_id));
            assert_ne!(proof, valid_nonce);
            assert!(resp.headers().get("x-nexum-peer-group").is_none());
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    // 4. 正規 Owner による失効と一致 401 による正当な Revoked 遷移
    let _: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.revoke_member",
            json!({ "peer_id": pc2_peer_id }),
        )
        .await;
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Revoked)
    })
    .await;

    // 失効後に再接続を試みても正規 Owner の一致 401 で Revoked のまま終了する
    let _: PeerGroupStatusResult = pc2.rpc("peer_group.reconnect", json!({})).await;
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Revoked)
    })
    .await;

    pc1.shutdown().await;
    pc2.shutdown().await;
}

fn test_peer_token_secret_key(group_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("peer_group:{group_id}:token").as_bytes());
    format!("peer_group_{}", hex::encode(&digest[..16]))
}

#[tokio::test]
async fn peer_group_reconnect_syncs_updated_candidate_urls_for_running_member() {
    let owner_tmp = TempDir::new().expect("owner tempdir");
    let owner_data_dir = owner_tmp.path().join("data");
    let owner_store = Arc::new(InMemorySecretStore::new());

    let start_owner = |data_dir: std::path::PathBuf, store: Arc<InMemorySecretStore>| async move {
        let (driver, _) = PeerTestDriver::new("peer-mock");
        start_daemon_with_options(
            ServerConfig {
                host: "127.0.0.1".to_owned(),
                port: 0,
                data_dir,
                heartbeat_interval: Duration::from_secs(30),
            },
            vec![Arc::new(driver)],
            DaemonOptions {
                secret_store: Some(store),
                ..DaemonOptions::default()
            },
        )
        .await
        .expect("start owner daemon")
    };

    let owner1 = start_owner(owner_data_dir.clone(), Arc::clone(&owner_store)).await;
    let owner1_url = format!("http://127.0.0.1:{}", owner1.addr.port());
    let http = Client::new();

    let create_resp: JsonRpcResponse = http
        .post(format!("{owner1_url}/api/rpc"))
        .bearer_auth(&owner1.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "peer_group.create",
            "params": {
                "name": "Reconnect Candidate Sync",
                "display_name": "Hub PC",
                "enable_lan_listener": false
            }
        }))
        .send()
        .await
        .expect("create group")
        .json()
        .await
        .expect("parse create");
    assert!(create_resp.error.is_none());

    let invite_resp: JsonRpcResponse = http
        .post(format!("{owner1_url}/api/rpc"))
        .bearer_auth(&owner1.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "peer_group.create_invite",
            "params": { "ttl_secs": 120 }
        }))
        .send()
        .await
        .expect("create invite")
        .json()
        .await
        .expect("parse invite");
    assert!(invite_resp.error.is_none());
    let invite: PeerGroupCreateInviteResult =
        serde_json::from_value(invite_resp.result.expect("invite result")).expect("decode invite");

    let pc2 = TestDaemon::start().await;
    let joined: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "coordinator_url": owner1_url,
                "invite_code": invite.invite_code,
                "display_name": "Member PC"
            }),
        )
        .await;
    let group_id = joined.group.expect("member group").group_id;

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Online)
    })
    .await;

    // Owner を停止して別ポートで再起動する（Member は稼働中のまま旧ポートしか知らない状態になる）。
    owner1.request_shutdown();
    owner1.wait().await.expect("stop owner1");

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status != PeerMemberStatus::Online)
    })
    .await;

    let owner2 = start_owner(owner_data_dir.clone(), Arc::clone(&owner_store)).await;
    let owner2_url = format!("http://127.0.0.1:{}", owner2.addr.port());
    assert_ne!(owner1_url, owner2_url);

    // SQLite 上の coordinator_url / candidate_urls を新 Owner URL へ更新した状態で peer_group.reconnect を呼ぶ。
    let db_url = format!("sqlite://{}", pc2.data_dir.join("state.db").display());
    let pool = SqlitePool::connect(&db_url)
        .await
        .expect("connect member db");
    let new_candidates_json = serde_json::to_string(&vec![owner2_url.clone()]).expect("json");
    sqlx::query(
        "UPDATE peer_groups SET coordinator_url = ?, candidate_urls_json = ? WHERE group_id = ?",
    )
    .bind(&owner2_url)
    .bind(&new_candidates_json)
    .bind(&group_id)
    .execute(&pool)
    .await
    .expect("update member coordinator_url");
    pool.close().await;

    let _: PeerGroupStatusResult = pc2.rpc("peer_group.reconnect", json!({})).await;

    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Online)
    })
    .await;

    owner2.request_shutdown();
    owner2.wait().await.expect("stop owner2");
    pc2.shutdown().await;
}

#[tokio::test]
async fn peer_group_reconnect_restarts_member_client_when_group_id_changes() {
    let pc1_a = TestDaemon::start().await;
    let pc1_b = TestDaemon::start().await;

    let member_tmp = TempDir::new().expect("member tempdir");
    let member_data_dir = member_tmp.path().join("data");
    let member_store = Arc::new(InMemorySecretStore::new());
    let (driver, _) = PeerTestDriver::new("peer-mock");
    let member_daemon = start_daemon_with_options(
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir: member_data_dir.clone(),
            heartbeat_interval: Duration::from_secs(30),
        },
        vec![Arc::new(driver)],
        DaemonOptions {
            secret_store: Some(
                Arc::clone(&member_store) as Arc<dyn nexum_core::secrets::SecretStore>
            ),
            ..DaemonOptions::default()
        },
    )
    .await
    .expect("start member daemon");
    let member_base_url = format!("http://127.0.0.1:{}", member_daemon.addr.port());
    let http = Client::new();

    let member_rpc = |method: &'static str, params: Value| {
        let http = http.clone();
        let url = format!("{member_base_url}/api/rpc");
        let token = member_daemon.token.clone();
        async move {
            let resp: JsonRpcResponse = http
                .post(&url)
                .bearer_auth(&token)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": method,
                    "params": params
                }))
                .send()
                .await
                .expect("send member rpc")
                .json()
                .await
                .expect("parse member rpc");
            assert!(
                resp.error.is_none(),
                "RPC {method} failed: {:?}",
                resp.error
            );
            serde_json::from_value::<PeerGroupStatusResult>(resp.result.expect("result"))
                .expect("decode status")
        }
    };

    // 1. Owner A でグループ A を作成し、Member を参加させる
    let _: PeerGroupStatusResult = pc1_a
        .rpc(
            "peer_group.create",
            json!({
                "name": "Group Alpha",
                "display_name": "Owner Alpha",
                "enable_lan_listener": false
            }),
        )
        .await;
    let invite_a: PeerGroupCreateInviteResult = pc1_a
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;

    let joined_a = member_rpc(
        "peer_group.join",
        json!({
            "coordinator_url": pc1_a.base_url(),
            "invite_code": invite_a.invite_code,
            "display_name": "Switching Member"
        }),
    )
    .await;
    let group_a_id = joined_a.group.expect("group A").group_id;
    let member_peer_id = joined_a.local_peer.peer_id;

    wait_until(Duration::from_secs(5), || async {
        let st = member_rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 2. Owner B でグループ B を作成し、Member の peer_id でトークンを発行する
    let owner_b_status: PeerGroupStatusResult = pc1_b
        .rpc(
            "peer_group.create",
            json!({
                "name": "Group Beta",
                "display_name": "Owner Beta",
                "enable_lan_listener": false
            }),
        )
        .await;
    let group_b = owner_b_status.group.expect("group B");
    let owner_b_peer_id = owner_b_status.local_peer.peer_id;
    let invite_b: PeerGroupCreateInviteResult = pc1_b
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;

    let join_b_resp: Value = http
        .post(format!("{}/api/peer/join", pc1_b.base_url()))
        .json(&json!({
            "invite_code": invite_b.invite_code,
            "peer_id": member_peer_id,
            "display_name": "Switching Member"
        }))
        .send()
        .await
        .expect("join owner B")
        .json()
        .await
        .expect("parse join B");
    let peer_token_b = join_b_resp["peer_token"]
        .as_str()
        .expect("peer_token from owner B")
        .to_owned();

    // 3. Member 稼働中のまま SecretStore と SQLite のアクティブグループをグループ B へ切り替える
    // （MemberClientHandle.group_id == group_a_id と SQLite group_id == group_b.group_id の乖離を再現）
    use nexum_core::secrets::{SecretStore, SecretString};
    member_store
        .set_provider_key(
            &test_peer_token_secret_key(&group_b.group_id),
            SecretString::new(peer_token_b),
        )
        .expect("store token B");

    let db_url = format!("sqlite://{}", member_data_dir.join("state.db").display());
    let pool = SqlitePool::connect(&db_url)
        .await
        .expect("connect member db");
    let b_candidates_json = serde_json::to_string(&vec![pc1_b.base_url()]).expect("json");
    sqlx::query("DELETE FROM peer_groups")
        .execute(&pool)
        .await
        .expect("clear old group");
    sqlx::query(
        "INSERT INTO peer_groups (group_id, name, role, coordinator_url, candidate_urls_json, public_url, lan_enabled, lan_port, created_at_ms, updated_at_ms) VALUES (?, ?, 'member', ?, ?, NULL, 0, NULL, 1, 1)",
    )
    .bind(&group_b.group_id)
    .bind(&group_b.name)
    .bind(pc1_b.base_url())
    .bind(&b_candidates_json)
    .execute(&pool)
    .await
    .expect("insert group B");
    pool.close().await;
    assert_ne!(group_a_id, group_b.group_id);

    // 4. peer_group.reconnect が group_id 不一致を検知して旧タスク停止・新 group_id で再起動することを確認
    let _ = member_rpc("peer_group.reconnect", json!({})).await;

    wait_until(Duration::from_secs(5), || async {
        let st = member_rpc("peer_group.status", json!({})).await;
        st.group
            .as_ref()
            .is_some_and(|g| g.group_id == group_b.group_id)
            && st
                .members
                .iter()
                .any(|m| m.is_self && m.status == PeerMemberStatus::Online)
            && st
                .members
                .iter()
                .any(|m| m.peer_id == owner_b_peer_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    member_daemon.request_shutdown();
    member_daemon.wait().await.expect("stop member");
    pc1_a.shutdown().await;
    pc1_b.shutdown().await;
}

struct GatedPeerSecretStore {
    inner: InMemorySecretStore,
    gate: Mutex<bool>,
    cvar: std::sync::Condvar,
}

impl GatedPeerSecretStore {
    fn new_open() -> Self {
        Self {
            inner: InMemorySecretStore::new(),
            gate: Mutex::new(true),
            cvar: std::sync::Condvar::new(),
        }
    }

    fn close(&self) {
        let mut open = self.gate.lock().expect("lock gate");
        *open = false;
    }

    fn open(&self) {
        let mut open = self.gate.lock().expect("lock gate");
        *open = true;
        self.cvar.notify_all();
    }

    fn wait_until_open(&self) {
        let mut open = self.gate.lock().expect("lock gate");
        while !*open {
            open = self.cvar.wait(open).expect("wait gate");
        }
    }
}

impl nexum_core::secrets::SecretStore for GatedPeerSecretStore {
    fn is_available(&self) -> Result<(), nexum_core::secrets::SecretStoreError> {
        self.inner.is_available()
    }

    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: nexum_core::secrets::SecretString,
    ) -> Result<(), nexum_core::secrets::SecretStoreError> {
        self.inner.set_provider_key(provider_id, secret)
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<nexum_core::secrets::SecretString>, nexum_core::secrets::SecretStoreError>
    {
        if provider_id.starts_with("peer_group_") {
            self.wait_until_open();
        }
        self.inner.get_provider_key(provider_id)
    }

    fn delete_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<bool, nexum_core::secrets::SecretStoreError> {
        self.inner.delete_provider_key(provider_id)
    }
}

#[tokio::test]
async fn member_keychain_blocking_does_not_block_startup_and_connects_after_release() {
    let pc1 = TestDaemon::start().await;
    let _: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Delayed Keychain Group",
                "display_name": "Hub PC",
                "enable_lan_listener": false
            }),
        )
        .await;
    let invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;

    let member_tmp = TempDir::new().expect("member tempdir");
    let member_data_dir = member_tmp.path().join("data");
    let gated_store = Arc::new(GatedPeerSecretStore::new_open());
    let http = Client::new();

    // 1. 初回起動して Member 参加・永続化を完了したあと正常終了する。
    let (driver1, _) = PeerTestDriver::new("peer-mock");
    let member1 = start_daemon_with_options(
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir: member_data_dir.clone(),
            heartbeat_interval: Duration::from_secs(30),
        },
        vec![Arc::new(driver1)],
        DaemonOptions {
            secret_store: Some(
                Arc::clone(&gated_store) as Arc<dyn nexum_core::secrets::SecretStore>
            ),
            ..DaemonOptions::default()
        },
    )
    .await
    .expect("start member1");
    let member1_url = format!("http://127.0.0.1:{}", member1.addr.port());
    let join_resp: JsonRpcResponse = http
        .post(format!("{member1_url}/api/rpc"))
        .bearer_auth(&member1.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "peer_group.join",
            "params": {
                "coordinator_url": pc1.base_url(),
                "invite_code": invite.invite_code,
                "display_name": "Member Mac"
            }
        }))
        .send()
        .await
        .expect("send join")
        .json()
        .await
        .expect("parse join");
    assert!(join_resp.error.is_none());

    member1.request_shutdown();
    member1.wait().await.expect("stop member1");

    // 2. peer_group_* の Keychain 読込をブロックした状態で再起動しても、
    //    start_daemon_with_options がブロックせず /health と daemon.json が即利用可能になる。
    gated_store.close();
    let (driver2, _) = PeerTestDriver::new("peer-mock");
    let member2 = tokio::time::timeout(
        Duration::from_secs(3),
        start_daemon_with_options(
            ServerConfig {
                host: "127.0.0.1".to_owned(),
                port: 0,
                data_dir: member_data_dir.clone(),
                heartbeat_interval: Duration::from_secs(30),
            },
            vec![Arc::new(driver2)],
            DaemonOptions {
                secret_store: Some(
                    Arc::clone(&gated_store) as Arc<dyn nexum_core::secrets::SecretStore>
                ),
                ..DaemonOptions::default()
            },
        ),
    )
    .await
    .expect("member restart must not block on Keychain approval")
    .expect("start member2");

    assert!(member2.runtime_info_path.is_file());
    let member2_url = format!("http://127.0.0.1:{}", member2.addr.port());
    let health = http
        .get(format!("{member2_url}/health"))
        .send()
        .await
        .expect("health request");
    assert!(health.status().is_success());

    // 3. Keychain 承認（ゲート解放）後に自動で Member 接続が確立して Online になる。
    gated_store.open();
    wait_until(Duration::from_secs(5), || {
        let http = http.clone();
        let url = format!("{member2_url}/api/rpc");
        let token = member2.token.clone();
        async move {
            let resp: JsonRpcResponse = http
                .post(&url)
                .bearer_auth(&token)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "peer_group.status",
                    "params": {}
                }))
                .send()
                .await
                .expect("status rpc")
                .json()
                .await
                .expect("parse status");
            let st: PeerGroupStatusResult =
                serde_json::from_value(resp.result.expect("result")).expect("decode status");
            st.members
                .iter()
                .any(|m| m.is_self && m.status == PeerMemberStatus::Online)
        }
    })
    .await;

    member2.request_shutdown();
    member2.wait().await.expect("stop member2");
    pc1.shutdown().await;
}

// =============================================================================
// Test: 異構成ピア間のプロバイダ・モデル同期、秘匿境界、3台 Hub リレー、リアルタイム伝播
// =============================================================================

#[tokio::test]
async fn peer_provider_connections_sync_redacts_secrets_relays_three_peers_and_propagates_updates()
{
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;
    let pc3 = TestDaemon::start().await;

    // PC2 だけ OpenAI API キーを設定し、さらにローカルパス・endpoint_override を設定する（PC1/PC3 には未設定）
    let _: Value = pc2
        .rpc(
            "secret.set_provider_key",
            json!({
                "provider_id": "openai",
                "api_key": "sk-test-peer-only-key-0001"
            }),
        )
        .await;
    let _: Value = pc2
        .rpc(
            "provider.connections.update",
            json!({
                "provider_id": "openai",
                "enabled": true,
                "endpoint_override": "https://api.openai.com/v1"
            }),
        )
        .await;

    // PC1 がグループ作成、PC2 と PC3 が参加（3台 Hub リレー構成）
    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Model Sync Group",
                "display_name": "PC1-Hub",
                "public_url": pc1.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;
    let pc1_id = pc1_status.local_peer.peer_id.clone();

    let invite2: PeerGroupCreateInviteResult = pc1.rpc("peer_group.create_invite", json!({})).await;
    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": invite2.invite_uri,
                "display_name": "PC2-OpenAI"
            }),
        )
        .await;
    let pc2_id = pc2_status.local_peer.peer_id.clone();

    // PC3 の WS イベントストリームを参加前から購読し、MembersSync -> Snapshot 到着順を検証する
    let (mut pc3_ws, _) = tokio_tungstenite::connect_async(pc3.ws_url())
        .await
        .expect("connect pc3 ws");

    let invite3: PeerGroupCreateInviteResult = pc1.rpc("peer_group.create_invite", json!({})).await;
    let _pc3_status: PeerGroupStatusResult = pc3
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": invite3.invite_uri,
                "display_name": "PC3-Viewer"
            }),
        )
        .await;

    // PC3 側で、PC2 をメンバーとして含む PeerGroupChanged（MembersSync 由来）が
    // PC2 の PeerSnapshotSynced より先に到着し、provider_connections 付き初回同期が欠落しないこと
    let mut saw_pc2_member = false;
    let mut saw_pc2_snapshot_with_providers = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Some(Ok(msg))) = tokio::time::timeout(remaining, pc3_ws.next()).await else {
            break;
        };
        let WsMessage::Text(text) = msg else {
            continue;
        };
        let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text) else {
            continue;
        };
        match env.event {
            DaemonEvent::PeerGroupChanged { members, .. } => {
                if members.iter().any(|m| m.peer_id == pc2_id) {
                    saw_pc2_member = true;
                }
            }
            DaemonEvent::PeerSnapshotSynced {
                peer_id,
                provider_connections,
                ..
            } if peer_id == pc2_id => {
                assert!(
                    saw_pc2_member,
                    "PeerGroupChanged (MembersSync) containing pc2 must arrive before pc2 PeerSnapshotSynced"
                );
                if provider_connections
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|p| p.provider_id == "openai" && p.usable))
                {
                    saw_pc2_snapshot_with_providers = true;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(
        saw_pc2_member && saw_pc2_snapshot_with_providers,
        "PC3 must observe MembersSync before pc2 provider_connections Snapshot"
    );

    // 1. PC1（Hub）および PC3（Hub リレー先）の双方へ PC2 の provider_connections（openai usable=true）が同期されること
    for (label, node) in [("PC1-Hub", &pc1), ("PC3-Relay", &pc3)] {
        wait_until(Duration::from_secs(10), || async {
            let st: PeerGroupStatusResult = node.rpc("peer_group.status", json!({})).await;
            let Some(map) = st.peer_provider_connections else {
                return false;
            };
            let Some(pc2_providers) = map.get(&pc2_id) else {
                return false;
            };
            pc2_providers
                .iter()
                .any(|p| p.provider_id == "openai" && p.enabled && p.usable && p.has_api_key)
        })
        .await;

        let st: PeerGroupStatusResult = node.rpc("peer_group.status", json!({})).await;
        let map = st
            .peer_provider_connections
            .expect("peer_provider_connections must be present");
        let pc2_providers = map.get(&pc2_id).expect("pc2 providers must be synced");
        let openai = pc2_providers
            .iter()
            .find(|p| p.provider_id == "openai")
            .expect("openai view");
        assert!(
            !openai.available_models.is_empty(),
            "{label}: openai available_models must be synced"
        );
        // 秘匿境界: endpoint_override・ローカルパス・update_supported が漏洩しないこと
        for view in pc2_providers {
            assert_eq!(
                view.endpoint_override, None,
                "{label}: endpoint_override leaked"
            );
            assert_eq!(
                view.resolved_binary_path, None,
                "{label}: resolved_binary_path leaked"
            );
            assert_eq!(
                view.binary_path_override, None,
                "{label}: binary_path_override leaked"
            );
            assert_eq!(
                view.home_dir_override, None,
                "{label}: home_dir_override leaked"
            );
            assert_eq!(
                view.default_home_dir, None,
                "{label}: default_home_dir leaked"
            );
            assert!(
                !view.update_supported,
                "{label}: update_supported must be false"
            );
            assert_eq!(
                view.update_command_label, None,
                "{label}: update_command_label leaked"
            );
        }
        // PC1 自身のローカル状態が自端末キーとして peer_provider_connections へ混入しないこと
        assert!(
            !map.contains_key(&st.local_peer.peer_id),
            "{label}: self peer_id must not appear in peer_provider_connections"
        );
    }

    // PC2 側からも PC1（Hub）の provider_connections が同期されていること
    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.peer_provider_connections
            .as_ref()
            .and_then(|m| m.get(&pc1_id))
            .is_some_and(|list| !list.is_empty())
    })
    .await;

    // 2. PC2 で provider.connections.update(enabled=false) を実行すると PC1・PC3 へリアルタイム伝播すること
    let _: Value = pc2
        .rpc(
            "provider.connections.update",
            json!({
                "provider_id": "openai",
                "enabled": false
            }),
        )
        .await;
    for node in [&pc1, &pc3] {
        wait_until(Duration::from_secs(10), || async {
            let st: PeerGroupStatusResult = node.rpc("peer_group.status", json!({})).await;
            st.peer_provider_connections
                .as_ref()
                .and_then(|m| m.get(&pc2_id))
                .and_then(|list| list.iter().find(|p| p.provider_id == "openai"))
                .is_some_and(|p| !p.enabled && !p.usable)
        })
        .await;
    }

    // 3. PC2 で再有効化 + API キー削除（secret.delete_provider_key）がリアルタイム伝播すること
    let _: Value = pc2
        .rpc(
            "provider.connections.update",
            json!({
                "provider_id": "openai",
                "enabled": true
            }),
        )
        .await;
    let _: Value = pc2
        .rpc(
            "secret.delete_provider_key",
            json!({
                "provider_id": "openai"
            }),
        )
        .await;
    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.peer_provider_connections
            .as_ref()
            .and_then(|m| m.get(&pc2_id))
            .and_then(|list| list.iter().find(|p| p.provider_id == "openai"))
            .is_some_and(|p| p.enabled && !p.has_api_key && !p.usable)
    })
    .await;

    pc3.shutdown().await;
    pc2.shutdown().await;
    pc1.shutdown().await;
}

// =============================================================================
// Test: Viewer ロール（招待権限固定・既存 peer_id 乗っ取り防止・Hub 読み取り専用強制）
// =============================================================================

#[tokio::test]
async fn viewer_role_invite_isolation_readonly_allowlist_and_hijack_protection() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    // 1. PC1 でグループ作成（Owner）＋ PC2 で Member 参加
    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "Viewer Security Lab",
                "display_name": "Hub PC",
                "enable_lan_listener": false
            }),
        )
        .await;
    let pc1_id = pc1_status.local_peer.peer_id.clone();

    // /api/peer/health が supports_viewer_role: true を返すこと
    let health: Value = pc1
        .http
        .get(format!("{}/api/peer/health", pc1.base_url()))
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("parse health");
    assert_eq!(health["ok"], json!(true));
    assert_eq!(health["group_active"], json!(true));
    assert_eq!(health["supports_viewer_role"], json!(true));

    // Owner ロールの招待作成は InvalidParams で拒否されること
    let owner_invite_err = pc1
        .rpc_raw("peer_group.create_invite", json!({ "role": "owner" }))
        .await;
    assert_eq!(
        owner_invite_err
            .error
            .expect("must reject owner invite")
            .code,
        ErrorCode::InvalidParams
    );

    // 既定（省略）招待は Member ロールとして発行されること
    let member_invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;
    assert_eq!(member_invite.granted_role, PeerGroupRole::Member);

    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": member_invite.invite_code,
                "display_name": "Member PC"
            }),
        )
        .await;
    let pc2_id = pc2_status.local_peer.peer_id.clone();

    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 2. 既存 Member の peer_id を狙った乗っ取り参加は 409 Conflict で拒否され、既存 Member は切断されないこと
    let hijack_invite: PeerGroupCreateInviteResult = pc1
        .rpc(
            "peer_group.create_invite",
            json!({ "ttl_secs": 120, "role": "viewer" }),
        )
        .await;
    assert_eq!(hijack_invite.granted_role, PeerGroupRole::Viewer);

    let hijack_resp = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": hijack_invite.invite_code,
            "peer_id": pc2_id,
            "display_name": "Attacker"
        }))
        .send()
        .await
        .expect("send hijack join");
    assert_eq!(hijack_resp.status(), reqwest::StatusCode::CONFLICT);
    let hijack_body: Value = hijack_resp.json().await.expect("parse conflict body");
    assert_eq!(hijack_body["code"], json!("conflict"));

    // 既存 Member (PC2) がオンラインかつ Member ロールのまま維持されていること
    let after_hijack: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
    let pc2_member = after_hijack
        .members
        .iter()
        .find(|m| m.peer_id == pc2_id)
        .expect("pc2 must still exist");
    assert_eq!(pc2_member.role, PeerGroupRole::Member);
    assert_eq!(pc2_member.status, PeerMemberStatus::Online);

    // 3. PC1 / PC2 にワークスペース・セッションを準備（Viewer の読み取り検証用）
    let ws1_dir = pc1._tmp.path().join("ws1");
    init_git_repo_with_diff(&ws1_dir);
    let ws1: WorkspaceRecord = pc1
        .rpc(
            "workspace.create",
            json!({ "name": "Hub Repo", "root_path": ws1_dir.to_string_lossy() }),
        )
        .await;
    let sess1: SessionSummary = pc1
        .rpc(
            "session.create",
            json!({ "workspace_id": ws1.workspace_id, "driver_id": "peer-mock", "title": "Hub Session" }),
        )
        .await;

    let ws2_dir = pc2._tmp.path().join("ws2");
    init_git_repo_with_diff(&ws2_dir);
    let ws2: WorkspaceRecord = pc2
        .rpc(
            "workspace.create",
            json!({ "name": "Member Repo", "root_path": ws2_dir.to_string_lossy() }),
        )
        .await;
    let sess2: SessionSummary = pc2
        .rpc(
            "session.create",
            json!({ "workspace_id": ws2.workspace_id, "driver_id": "peer-mock", "title": "Member Session" }),
        )
        .await;

    // 4. Viewer 招待を発行し、POST /api/peer/join で Viewer 参加 + 単回消費検証
    let viewer_invite: PeerGroupCreateInviteResult = pc1
        .rpc(
            "peer_group.create_invite",
            json!({ "ttl_secs": 120, "role": "viewer" }),
        )
        .await;
    assert_eq!(viewer_invite.granted_role, PeerGroupRole::Viewer);

    let viewer_id = "viewer-ios-e2e-01";
    let join_resp = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": viewer_invite.invite_code,
            "peer_id": viewer_id,
            "display_name": "Pocket Viewer",
            "requested_role": "owner"
        }))
        .send()
        .await
        .expect("send viewer join");
    assert_eq!(join_resp.status(), reqwest::StatusCode::OK);
    let join_body: Value = join_resp.json().await.expect("parse viewer join");
    assert_eq!(join_body["role"], json!("viewer"));
    let viewer_token = join_body["peer_token"]
        .as_str()
        .expect("peer_token string")
        .to_owned();
    // ワイヤ応答の members には viewer が含まれない（旧 Member PC 互換＋不要露出防止）
    let join_members = join_body["members"].as_array().expect("members array");
    assert!(
        join_members.iter().all(|m| m["role"] != json!("viewer")),
        "join response members must exclude viewer role"
    );

    // 同一招待コードの再利用は 401 Unauthorized で拒否されること
    let reuse_resp = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": viewer_invite.invite_code,
            "peer_id": "viewer-ios-e2e-02",
            "display_name": "Second Viewer"
        }))
        .send()
        .await
        .expect("send reused invite");
    assert_eq!(reuse_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 5. Viewer が /ws/peer へ接続し、初期配信（MembersSync / Snapshot 秘匿）を検証
    let ws_url = format!("ws://127.0.0.1:{}/ws/peer", pc1.daemon.addr.port());
    let mut ws_req = ws_url.into_client_request().expect("ws request");
    ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {viewer_token}")).expect("auth header"),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect viewer ws");

    // 初期 MembersSync と Snapshot を受信して検証
    let mut saw_members_sync = false;
    let mut saw_hub_snapshot = false;
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (!saw_members_sync || !saw_hub_snapshot) && tokio::time::Instant::now() < init_deadline {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await
        {
            let v: Value = serde_json::from_str(&text).expect("parse wire frame");
            match v["kind"].as_str() {
                Some("members_sync") => {
                    saw_members_sync = true;
                    let members = v["members"].as_array().expect("members_sync.members");
                    assert!(
                        members.iter().all(|m| m["role"] != json!("viewer")),
                        "MembersSync must exclude viewer role for backwards compatibility"
                    );
                }
                Some("snapshot") if v["peer_id"] == json!(pc1_id) => {
                    saw_hub_snapshot = true;
                    assert_eq!(
                        v["drivers"].as_array().map(|d| d.len()),
                        Some(0),
                        "viewer snapshot must strip drivers"
                    );
                    assert_eq!(
                        v["attentions"].as_array().map(|a| a.len()),
                        Some(0),
                        "viewer snapshot must strip attentions"
                    );
                    assert!(
                        v.get("provider_connections").is_none(),
                        "viewer snapshot must strip provider_connections"
                    );
                    for ws in v["workspaces"].as_array().expect("workspaces array") {
                        assert_eq!(
                            ws["root_path"],
                            json!(""),
                            "viewer snapshot must strip root_path"
                        );
                    }
                    for s in v["sessions"].as_array().expect("sessions array") {
                        assert_eq!(
                            s["target"]["working_dir"],
                            json!(""),
                            "viewer snapshot must strip working_dir"
                        );
                    }
                }
                _ => {}
            }
        }
    }
    assert!(saw_members_sync, "viewer must receive MembersSync");
    assert!(saw_hub_snapshot, "viewer must receive Hub Snapshot");

    // Owner 側の peer_group.status には Viewer が Online として表示され、Member (PC2) 側には露出しないこと
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members.iter().any(|m| {
            m.peer_id == viewer_id
                && m.role == PeerGroupRole::Viewer
                && m.status == PeerMemberStatus::Online
        })
    })
    .await;
    let pc2_after: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
    assert!(
        pc2_after
            .members
            .iter()
            .all(|m| m.role != PeerGroupRole::Viewer),
        "Member PC must not receive viewer entries in MembersSync"
    );

    // 6. ヘルパー: Viewer から RpcRequest を送信して対応する RpcResponse を待機
    async fn viewer_rpc(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        viewer_id: &str,
        request_id: &str,
        target_peer_id: &str,
        method: &str,
        params: Value,
    ) -> Value {
        let frame = json!({
            "kind": "rpc_request",
            "request_id": request_id,
            "from_peer_id": viewer_id,
            "target_peer_id": target_peer_id,
            "method": method,
            "params": params,
        });
        ws.send(WsMessage::Text(frame.to_string().into()))
            .await
            .expect("send rpc_request");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(WsMessage::Text(text)))) =
                tokio::time::timeout(Duration::from_secs(2), ws.next()).await
            {
                let v: Value = serde_json::from_str(&text).expect("parse wire frame");
                if v["kind"] == json!("rpc_response") && v["request_id"] == json!(request_id) {
                    return v;
                }
            }
        }
        panic!("timed out waiting for RpcResponse {request_id} ({method})");
    }

    // 許可済み読み取り RPC（初版 3 種のみ: Hub 宛て + 3-PC リレー PC2 宛て双方）が成功し、
    // 応答の内部パスや機密イベントが確実にサニタイズされること
    let _: SessionSendTurnResult = pc1
        .rpc(
            "session.send_turn",
            json!({ "session_id": sess1.session_id, "prompt": "emit-sensitive-events-hub" }),
        )
        .await;
    let _: SessionSendTurnResult = pc2
        .rpc(
            "session.send_turn",
            json!({ "session_id": sess2.session_id, "prompt": "emit-sensitive-events-pc2" }),
        )
        .await;

    // リアルタイム配信された AgentEvent に機密内容が一切含まれないことを確認しつつ、完了を待つ
    let mut saw_hub_text_delta = false;
    let mut saw_pc2_text_delta = false;
    let stream_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while (!saw_hub_text_delta || !saw_pc2_text_delta)
        && tokio::time::Instant::now() < stream_deadline
    {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await
        {
            assert!(
                !text.contains("SUPER_SECRET_ARG")
                    && !text.contains("RAW_TOOL_SECRET_OUTPUT")
                    && !text.contains("TOP_SECRET_JSON")
                    && !text.contains("SECRET_OS_USER"),
                "viewer realtime stream leaked sensitive payload: {text}"
            );
            let v: Value = serde_json::from_str(&text).expect("parse wire frame");
            if v["kind"] == json!("local_event")
                && v["event"]["event_kind"] == json!("agent_event")
                && v["event"]["event"]["kind"] == json!("text_delta")
            {
                if v["peer_id"] == json!(pc1_id) {
                    saw_hub_text_delta = true;
                } else if v["peer_id"] == json!(pc2_id) {
                    saw_pc2_text_delta = true;
                }
            }
        }
    }
    assert!(saw_hub_text_delta, "viewer must receive Hub TextDelta");
    assert!(
        saw_pc2_text_delta,
        "viewer must receive relayed PC2 TextDelta"
    );

    for (req_id, target, method, params) in [
        ("ok-hub-ws", pc1_id.as_str(), "workspace.list", json!({})),
        ("ok-hub-sess", pc1_id.as_str(), "session.list", json!({})),
        (
            "ok-hub-ev",
            pc1_id.as_str(),
            "session.events",
            json!({ "session_id": sess1.session_id }),
        ),
        ("ok-pc2-ws", pc2_id.as_str(), "workspace.list", json!({})),
        ("ok-pc2-sess", pc2_id.as_str(), "session.list", json!({})),
        (
            "ok-pc2-ev",
            pc2_id.as_str(),
            "session.events",
            json!({ "session_id": sess2.session_id }),
        ),
    ] {
        let resp = viewer_rpc(&mut ws_stream, viewer_id, req_id, target, method, params).await;
        assert!(
            resp.get("error").is_none(),
            "allowed viewer RPC {method} to {target} failed: {resp}"
        );
        let result = resp
            .get("result")
            .expect("allowed viewer RPC must return result");
        let serialized = result.to_string();
        assert!(
            !serialized.contains("SUPER_SECRET_ARG")
                && !serialized.contains("RAW_TOOL_SECRET_OUTPUT")
                && !serialized.contains("TOP_SECRET_JSON")
                && !serialized.contains("SECRET_OS_USER"),
            "viewer RPC {method} to {target} leaked sensitive data: {serialized}"
        );
        if method == "workspace.list" {
            for ws in result["workspaces"].as_array().expect("workspaces") {
                assert_eq!(ws["root_path"], json!(""));
            }
        } else if method == "session.list" {
            for s in result["sessions"].as_array().expect("sessions") {
                assert_eq!(s["target"]["working_dir"], json!(""));
            }
        } else if method == "session.events" {
            let events = result["events"].as_array().expect("events");
            assert!(
                events
                    .iter()
                    .any(|e| e["event"]["kind"] == json!("tool_call_requested")
                        && e["event"]["arguments_json"] == json!("{}")),
                "session.events must sanitize tool_call_requested arguments_json to {{}}"
            );
            assert!(
                events
                    .iter()
                    .any(|e| e["event"]["kind"] == json!("text_delta")),
                "session.events must preserve text_delta"
            );
            assert!(
                events.iter().all(|e| !matches!(
                    e["event"]["kind"].as_str(),
                    Some(
                        "tool_call_output_delta"
                            | "attention_required"
                            | "lease_required"
                            | "external_session_bound"
                            | "usage_reported"
                    )
                )),
                "session.events must strip disallowed event kinds"
            );
        }
    }

    // 未許可 RPC（Mutation 14 種 + worktree.list 含むファイル読取/その他）が Hub・3-PC リレー双方で PermissionDenied になること
    let denied_methods = [
        "worktree.list",
        "session.create",
        "session.send_turn",
        "session.steer",
        "session.cancel_turn",
        "session.stop",
        "session.restart",
        "session.update",
        "session.delete",
        "session.set_completed",
        "session.stage_attachment",
        "attention.resolve",
        "attention.dismiss",
        "worktree.create",
        "worktree.remove",
        "fs.read_file",
        "fs.list_dir",
        "fs.preview_image",
        "worktree.diff",
        "attention.list",
        "driver.list",
        "workspace.search_files",
        "workspace.list_skills",
    ];
    for (idx, method) in denied_methods.iter().enumerate() {
        for (suffix, target) in [("hub", pc1_id.as_str()), ("pc2", pc2_id.as_str())] {
            let req_id = format!("deny-{suffix}-{idx}");
            let resp = viewer_rpc(
                &mut ws_stream,
                viewer_id,
                &req_id,
                target,
                method,
                json!({}),
            )
            .await;
            assert_eq!(
                resp["error"]["code"],
                json!("permission_denied"),
                "viewer RPC {method} to {target} must be denied: {resp}"
            );
        }
    }

    // 7. Viewer からの偽 Snapshot / LocalEvent / RpcResponse が Hub で遮断され、キャッシュや他 PC を汚染しないこと
    ws_stream
        .send(WsMessage::Text(
            json!({
                "kind": "snapshot",
                "peer_id": viewer_id,
                "peer_name": "Spoofed PC",
                "workspaces": [{
                    "workspace_id": "fake-ws",
                    "name": "Fake Repo",
                    "root_path": "/tmp/fake",
                    "is_git_repo": false,
                    "sort_order": 0,
                    "is_collapsed": false,
                    "created_at_ms": 1,
                    "updated_at_ms": 1
                }],
                "sessions": [],
                "drivers": [],
                "attentions": []
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send spoofed snapshot");

    ws_stream
        .send(WsMessage::Text(
            json!({
                "kind": "local_event",
                "peer_id": viewer_id,
                "peer_name": "Spoofed PC",
                "event": {
                    "event_kind": "session_deleted",
                    "session_id": "fake-sess"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send spoofed local_event");

    ws_stream
        .send(WsMessage::Text(
            json!({
                "kind": "rpc_response",
                "request_id": "spoof-req-1",
                "from_peer_id": viewer_id,
                "target_peer_id": pc1_id,
                "result": { "spoofed": true }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send spoofed rpc_response");

    // 同期用の許可 RPC を 1 回往復させ、上記 3 フレームが Hub で処理済みであることを保証する
    let ping_resp = viewer_rpc(
        &mut ws_stream,
        viewer_id,
        "after-spoof-check",
        &pc1_id,
        "workspace.list",
        json!({}),
    )
    .await;
    assert!(ping_resp.get("error").is_none());

    let hub_after_spoof: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
    assert!(
        hub_after_spoof
            .peer_workspaces
            .iter()
            .all(|w| w.peer_id != viewer_id),
        "spoofed viewer snapshot must not be cached on Hub"
    );

    // 8. Owner / Member から Viewer 宛てに RPC を送ろうとすると即時拒否されること
    let scoped_viewer_ws = format_peer_scoped_id(viewer_id, "ws-1");
    let owner_to_viewer = pc1
        .rpc_raw("session.list", json!({ "workspace_id": scoped_viewer_ws }))
        .await;
    assert_eq!(
        owner_to_viewer
            .error
            .expect("Owner RPC to viewer must fail")
            .code,
        ErrorCode::PermissionDenied
    );

    let member_to_viewer = pc2
        .rpc_raw("session.list", json!({ "workspace_id": scoped_viewer_ws }))
        .await;
    assert_eq!(
        member_to_viewer
            .error
            .expect("Member relayed RPC to viewer must fail")
            .code,
        ErrorCode::PermissionDenied
    );

    // 9. Owner が Viewer を失効すると 4401 (peer_revoked) で切断されること
    let _: PeerGroupStatusResult = pc1
        .rpc("peer_group.revoke_member", json!({ "peer_id": viewer_id }))
        .await;
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut got_revoked_close = false;
    while tokio::time::Instant::now() < close_deadline {
        if let Ok(Some(Ok(WsMessage::Close(Some(cf))))) =
            tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await
            && u16::from(cf.code) == 4401
        {
            got_revoked_close = true;
            break;
        }
    }
    assert!(
        got_revoked_close,
        "revoked viewer must receive WS close 4401"
    );

    // 10. PC が誤って Viewer 招待で参加しようとした場合、登録・消費せず事前拒否されること
    let pc3 = TestDaemon::start().await;
    let viewer_only_invite: PeerGroupCreateInviteResult = pc1
        .rpc(
            "peer_group.create_invite",
            json!({ "ttl_secs": 120, "role": "viewer" }),
        )
        .await;
    let pc3_id_before = pc3
        .rpc::<PeerGroupStatusResult>("peer_group.status", json!({}))
        .await
        .local_peer
        .peer_id;
    let mismatch_err = pc3
        .rpc_raw(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": viewer_only_invite.invite_code,
                "display_name": "Misconfigured PC3"
            }),
        )
        .await;
    assert_eq!(
        mismatch_err
            .error
            .expect("PC must reject viewer invite")
            .code,
        ErrorCode::PeerInviteInvalid
    );
    // Hub 側に孤立メンバー行が作成されていないこと
    let hub_members_after_mismatch: PeerGroupStatusResult =
        pc1.rpc("peer_group.status", json!({})).await;
    assert!(
        hub_members_after_mismatch
            .members
            .iter()
            .all(|m| m.peer_id != pc3_id_before),
        "role mismatch must not create orphan member row on Hub"
    );
    // 招待コードが消費されておらず、本来の Viewer クライアントでそのまま参加できること
    let real_viewer_join = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": viewer_only_invite.invite_code,
            "peer_id": "viewer-ios-e2e-real",
            "display_name": "Real Viewer"
        }))
        .send()
        .await
        .expect("send real viewer join");
    assert_eq!(real_viewer_join.status(), reqwest::StatusCode::OK);

    // 11. 正規 PC の退出後および失効後の再参加（新 peer_id 採番により既存行上書き禁止と両立）
    let _: Value = pc2.rpc("peer_group.leave", json!({})).await;
    let pc2_after_leave: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
    assert_ne!(
        pc2_after_leave.local_peer.peer_id, pc2_id,
        "peer_group.leave must rotate local peer_id for clean rejoin"
    );
    let rejoin_invite_1: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;
    let pc2_rejoined: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": rejoin_invite_1.invite_code,
                "display_name": "Member PC Rejoined"
            }),
        )
        .await;
    let pc2_id_2 = pc2_rejoined.local_peer.peer_id.clone();
    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_id_2 && m.status == PeerMemberStatus::Online)
    })
    .await;

    // 続いて Owner から失効された後、leave を挟まず新しい招待で直接再参加できること
    let _: PeerGroupStatusResult = pc1
        .rpc("peer_group.revoke_member", json!({ "peer_id": pc2_id_2 }))
        .await;
    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.is_self && m.status == PeerMemberStatus::Revoked)
    })
    .await;
    let rejoin_invite_2: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;
    let pc2_rejoined_after_revoke: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": rejoin_invite_2.invite_code,
                "display_name": "Member PC After Revoke"
            }),
        )
        .await;
    let pc2_id_3 = pc2_rejoined_after_revoke.local_peer.peer_id.clone();
    assert_ne!(pc2_id_3, pc2_id_2);
    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_id_3 && m.status == PeerMemberStatus::Online)
    })
    .await;

    pc3.shutdown().await;
    pc2.shutdown().await;
    pc1.shutdown().await;
}

#[tokio::test]
async fn client_only_member_isolation_rpc_session_search_and_revoke() {
    let pc1 = TestDaemon::start().await;
    let pc2 = TestDaemon::start().await;

    // 1. PC1 (Owner) + PC2 (通常 Member) でグループ構築
    let pc1_status: PeerGroupStatusResult = pc1
        .rpc(
            "peer_group.create",
            json!({
                "name": "ClientOnly Lab",
                "display_name": "Hub PC",
                "enable_lan_listener": false
            }),
        )
        .await;
    let pc1_id = pc1_status.local_peer.peer_id.clone();

    let health: Value = pc1
        .http
        .get(format!("{}/api/peer/health", pc1.base_url()))
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("parse health");
    assert_eq!(health["supports_viewer_role"], json!(true));
    assert_eq!(health["supports_client_only_member"], json!(true));

    let pc2_invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;
    let pc2_status: PeerGroupStatusResult = pc2
        .rpc(
            "peer_group.join",
            json!({
                "coordinator_url": pc1.base_url(),
                "invite_code": pc2_invite.invite_code,
                "display_name": "Desktop Member"
            }),
        )
        .await;
    let pc2_id = pc2_status.local_peer.peer_id.clone();

    wait_until(Duration::from_secs(10), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members
            .iter()
            .any(|m| m.peer_id == pc2_id && m.status == PeerMemberStatus::Online)
    })
    .await;

    // PC1 / PC2 それぞれにワークスペース・セッション・検索対象メッセージを準備
    let ws1_dir = pc1._tmp.path().join("ws-hub");
    init_git_repo_with_diff(&ws1_dir);
    let ws1: WorkspaceRecord = pc1
        .rpc(
            "workspace.create",
            json!({ "name": "Hub Repo", "root_path": ws1_dir.to_string_lossy() }),
        )
        .await;
    let sess1: SessionSummary = pc1
        .rpc(
            "session.create",
            json!({ "workspace_id": ws1.workspace_id, "driver_id": "peer-mock", "title": "Hub Session" }),
        )
        .await;
    let _: SessionSendTurnResult = pc1
        .rpc(
            "session.send_turn",
            json!({ "session_id": sess1.session_id, "prompt": "alpha_hub_needle" }),
        )
        .await;

    let ws2_dir = pc2._tmp.path().join("ws-pc2");
    init_git_repo_with_diff(&ws2_dir);
    let ws2: WorkspaceRecord = pc2
        .rpc(
            "workspace.create",
            json!({ "name": "Member Repo", "root_path": ws2_dir.to_string_lossy() }),
        )
        .await;
    let sess2: SessionSummary = pc2
        .rpc(
            "session.create",
            json!({ "workspace_id": ws2.workspace_id, "driver_id": "peer-mock", "title": "Member Session" }),
        )
        .await;
    let _: SessionSendTurnResult = pc2
        .rpc(
            "session.send_turn",
            json!({ "session_id": sess2.session_id, "prompt": "beta_pc2_needle" }),
        )
        .await;

    wait_until(Duration::from_secs(10), || async {
        let h1: Value = pc1
            .rpc("session.search", json!({ "query": "alpha_hub_needle" }))
            .await;
        let h2: Value = pc2
            .rpc("session.search", json!({ "query": "beta_pc2_needle" }))
            .await;
        !h1["hits"].as_array().map(|a| a.is_empty()).unwrap_or(true)
            && !h2["hits"].as_array().map(|a| a.is_empty()).unwrap_or(true)
    })
    .await;

    // 2. client_only: true の Member として参加（DB 永続化・MembersSync 除外・Owner status 表示確認）
    let mobile_invite: PeerGroupCreateInviteResult = pc1
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 120 }))
        .await;
    let mobile_id = "ios-member-e2e-01";
    let mobile_join_resp = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": mobile_invite.invite_code,
            "peer_id": mobile_id,
            "display_name": "Mobile Control",
            "expected_role": "member",
            "client_only": true
        }))
        .send()
        .await
        .expect("send client_only join");
    assert_eq!(mobile_join_resp.status(), reqwest::StatusCode::OK);
    let mobile_join_body: Value = mobile_join_resp.json().await.expect("parse join");
    assert_eq!(mobile_join_body["role"], json!("member"));
    let mobile_token = mobile_join_body["peer_token"]
        .as_str()
        .expect("peer_token")
        .to_owned();
    // ワイヤ応答の members に client_only 端末自体は含まれない
    assert!(
        mobile_join_body["members"]
            .as_array()
            .expect("members")
            .iter()
            .all(|m| m["peer_id"] != json!(mobile_id)),
        "join response members must exclude client_only member"
    );

    let ws_url = format!("ws://127.0.0.1:{}/ws/peer", pc1.daemon.addr.port());
    let mut mobile_ws_req = ws_url.clone().into_client_request().expect("ws req");
    mobile_ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {mobile_token}")).expect("auth header"),
    );
    let (mut mobile_ws, _) = tokio_tungstenite::connect_async(mobile_ws_req)
        .await
        .expect("connect mobile ws");

    // Owner status に client_only: true 付きで Online 表示され、PC2 側には混入しないこと
    wait_until(Duration::from_secs(5), || async {
        let st: PeerGroupStatusResult = pc1.rpc("peer_group.status", json!({})).await;
        st.members.iter().any(|m| {
            m.peer_id == mobile_id
                && m.role == PeerGroupRole::Member
                && m.client_only
                && m.status == PeerMemberStatus::Online
        })
    })
    .await;
    let pc2_status_after: PeerGroupStatusResult = pc2.rpc("peer_group.status", json!({})).await;
    assert!(
        pc2_status_after
            .members
            .iter()
            .all(|m| m.peer_id != mobile_id && !m.client_only),
        "MembersSync must exclude client_only members from desktop peers"
    );

    async fn raw_peer_rpc(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        from_peer_id: &str,
        request_id: &str,
        target_peer_id: &str,
        method: &str,
        params: Value,
    ) -> Value {
        let frame = json!({
            "kind": "rpc_request",
            "request_id": request_id,
            "from_peer_id": from_peer_id,
            "target_peer_id": target_peer_id,
            "method": method,
            "params": params,
        });
        ws.send(WsMessage::Text(frame.to_string().into()))
            .await
            .expect("send rpc_request");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(WsMessage::Text(text)))) =
                tokio::time::timeout(Duration::from_secs(2), ws.next()).await
            {
                let v: Value = serde_json::from_str(&text).expect("parse wire frame");
                if v["kind"] == json!("rpc_response") && v["request_id"] == json!(request_id) {
                    return v;
                }
            }
        }
        panic!("timed out waiting for RpcResponse {request_id} ({method})");
    }

    // 3. client_only Member からの Hub 直接 + 3-PC リレー session.search が成功すること
    let hub_search = raw_peer_rpc(
        &mut mobile_ws,
        mobile_id,
        "req-search-hub",
        &pc1_id,
        "session.search",
        json!({ "query": "alpha_hub_needle", "limit": 10 }),
    )
    .await;
    assert!(
        hub_search.get("error").is_none(),
        "hub search err: {hub_search}"
    );
    assert_eq!(
        hub_search["result"]["hits"][0]["session_id"],
        json!(sess1.session_id)
    );

    let pc2_search = raw_peer_rpc(
        &mut mobile_ws,
        mobile_id,
        "req-search-pc2",
        &pc2_id,
        "session.search",
        json!({ "query": "beta_pc2_needle", "limit": 10 }),
    )
    .await;
    assert!(
        pc2_search.get("error").is_none(),
        "pc2 search err: {pc2_search}"
    );
    assert_eq!(
        pc2_search["result"]["hits"][0]["session_id"],
        json!(sess2.session_id)
    );

    // Owner からの透過 session.search（peer::<pc2_id>::<ws2_id>）が hits[].session_id / workspace_id を再スコープすること
    let scoped_ws2 = format!("peer::{pc2_id}::{}", ws2.workspace_id);
    let transparent_search: Value = pc1
        .rpc(
            "session.search",
            json!({ "workspace_id": scoped_ws2, "query": "beta_pc2_needle", "limit": 10 }),
        )
        .await;
    assert_eq!(
        transparent_search["hits"][0]["session_id"],
        json!(format!("peer::{pc2_id}::{}", sess2.session_id))
    );
    assert_eq!(
        transparent_search["hits"][0]["workspace_id"],
        json!(scoped_ws2)
    );

    // 4. client_only Member からの Snapshot / LocalEvent / RpcResponse は Hub 入口で即時破棄されること
    let rogue_snapshot = json!({
        "kind": "snapshot",
        "peer_id": mobile_id,
        "peer_name": "Fake Mobile Host",
        "workspaces": [{
            "workspace_id": "fake-ws-1",
            "name": "Fake Repo",
            "root_path": "/tmp/fake",
            "is_git_repo": false,
            "sort_order": 0,
            "is_collapsed": false,
            "created_at_ms": 1,
            "updated_at_ms": 1
        }],
        "sessions": [],
        "drivers": [],
        "attentions": []
    });
    mobile_ws
        .send(WsMessage::Text(rogue_snapshot.to_string().into()))
        .await
        .expect("send rogue snapshot");
    let rogue_event = json!({
        "kind": "local_event",
        "peer_id": mobile_id,
        "peer_name": "Fake Mobile Host",
        "event": {
            "event_kind": "session_deleted",
            "session_id": "fake-sess-1"
        }
    });
    mobile_ws
        .send(WsMessage::Text(rogue_event.to_string().into()))
        .await
        .expect("send rogue local_event");
    let rogue_response = json!({
        "kind": "rpc_response",
        "request_id": "nonexistent-req",
        "from_peer_id": mobile_id,
        "target_peer_id": pc1_id,
        "result": { "ok": true }
    });
    mobile_ws
        .send(WsMessage::Text(rogue_response.to_string().into()))
        .await
        .expect("send rogue rpc_response");

    // 続く正常 RPC が処理された時点で上記フレームも処理済みのため、スナップショット未混入を確認
    let ping_after = raw_peer_rpc(
        &mut mobile_ws,
        mobile_id,
        "req-after-rogue",
        &pc1_id,
        "workspace.list",
        json!({}),
    )
    .await;
    assert!(ping_after.get("error").is_none());
    let owner_status_after_rogue: PeerGroupStatusResult =
        pc1.rpc("peer_group.status", json!({})).await;
    assert!(
        owner_status_after_rogue
            .peer_workspaces
            .iter()
            .all(|w| w.peer_id != mobile_id),
        "Hub must drop Snapshot from client_only member"
    );

    // 5. client_only Member 宛ての forward_rpc（Owner 発）および 3-PC リレー（PC2 発）は即時 PermissionDenied を返すこと
    let t0 = tokio::time::Instant::now();
    let owner_to_mobile_err = pc1
        .rpc_raw(
            "session.list",
            json!({ "workspace_id": format!("peer::{mobile_id}::ws-1") }),
        )
        .await;
    assert_eq!(
        owner_to_mobile_err
            .error
            .expect("owner->client_only must fail")
            .code,
        ErrorCode::PermissionDenied
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "owner->client_only PermissionDenied must be immediate"
    );

    let t1 = tokio::time::Instant::now();
    let pc2_to_mobile_err = pc2
        .rpc_raw(
            "session.list",
            json!({ "workspace_id": format!("peer::{mobile_id}::ws-1") }),
        )
        .await;
    assert_eq!(
        pc2_to_mobile_err
            .error
            .expect("pc2->client_only relay must fail")
            .code,
        ErrorCode::PermissionDenied
    );
    assert!(
        t1.elapsed() < Duration::from_secs(3),
        "3-PC relay to client_only must return immediate PermissionDenied"
    );

    // 6. 回帰検証: Viewer ロールは session.search を Hub 直接・3-PC リレー双方で PermissionDenied 拒否されること
    let viewer_invite: PeerGroupCreateInviteResult = pc1
        .rpc(
            "peer_group.create_invite",
            json!({ "ttl_secs": 120, "role": "viewer" }),
        )
        .await;
    let viewer_id = "viewer-no-search-01";
    let viewer_join: Value = pc1
        .http
        .post(format!("{}/api/peer/join", pc1.base_url()))
        .json(&json!({
            "invite_code": viewer_invite.invite_code,
            "peer_id": viewer_id,
            "display_name": "Viewer Only"
        }))
        .send()
        .await
        .expect("viewer join")
        .json()
        .await
        .expect("parse viewer join");
    let viewer_token = viewer_join["peer_token"].as_str().expect("viewer token");
    let mut viewer_ws_req = ws_url.into_client_request().expect("viewer ws req");
    viewer_ws_req.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {viewer_token}")).expect("auth"),
    );
    let (mut viewer_ws, _) = tokio_tungstenite::connect_async(viewer_ws_req)
        .await
        .expect("connect viewer ws");

    let viewer_hub_search = raw_peer_rpc(
        &mut viewer_ws,
        viewer_id,
        "req-viewer-search-hub",
        &pc1_id,
        "session.search",
        json!({ "query": "alpha_hub_needle" }),
    )
    .await;
    assert_eq!(
        viewer_hub_search["error"]["code"],
        json!("permission_denied")
    );

    let viewer_pc2_search = raw_peer_rpc(
        &mut viewer_ws,
        viewer_id,
        "req-viewer-search-pc2",
        &pc2_id,
        "session.search",
        json!({ "query": "beta_pc2_needle" }),
    )
    .await;
    assert_eq!(
        viewer_pc2_search["error"]["code"],
        json!("permission_denied")
    );

    // 7. Owner が client_only Member を失効すると 4401 (peer_revoked) で即時切断されること
    let _: PeerGroupStatusResult = pc1
        .rpc("peer_group.revoke_member", json!({ "peer_id": mobile_id }))
        .await;
    let mut saw_revoked_close = false;
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < close_deadline {
        if let Ok(Some(Ok(WsMessage::Close(Some(cf))))) =
            tokio::time::timeout(Duration::from_secs(2), mobile_ws.next()).await
            && u16::from(cf.code) == 4401
        {
            saw_revoked_close = true;
            break;
        }
    }
    assert!(
        saw_revoked_close,
        "revoked client_only member must receive WS close code 4401"
    );

    let _ = viewer_ws.close(None).await;
    pc2.shutdown().await;
    pc1.shutdown().await;
}

#[tokio::test]
async fn peer_lan_port_conflict_and_startup_ephemeral_fallback() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let secret_store = Arc::new(InMemorySecretStore::new());
    let http = Client::new();

    let start_owner = |data_dir: std::path::PathBuf, store: Arc<InMemorySecretStore>| async move {
        let (driver, _) = PeerTestDriver::new("peer-mock");
        start_daemon_with_options(
            ServerConfig {
                host: "127.0.0.1".to_owned(),
                port: 0,
                data_dir,
                heartbeat_interval: Duration::from_secs(30),
            },
            vec![Arc::new(driver)],
            DaemonOptions {
                secret_store: Some(store as Arc<dyn nexum_core::secrets::SecretStore>),
                ..DaemonOptions::default()
            },
        )
        .await
        .expect("start owner daemon")
    };

    // 1. 明示 lan_port が別リスナーに占有されている場合、peer_group.create はエラーとなり DB を汚染しない
    let owner1 = start_owner(data_dir.clone(), Arc::clone(&secret_store)).await;
    let owner1_url = format!("http://127.0.0.1:{}", owner1.addr.port());
    let conflict_blocker = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind conflict blocker");
    let occupied_port = conflict_blocker
        .local_addr()
        .expect("conflict blocker local_addr")
        .port();

    let create_conflict_resp: JsonRpcResponse = http
        .post(format!("{owner1_url}/api/rpc"))
        .bearer_auth(&owner1.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "peer_group.create",
            "params": {
                "name": "Port Conflict Group",
                "display_name": "Hub PC",
                "enable_lan_listener": true,
                "lan_port": occupied_port
            }
        }))
        .send()
        .await
        .expect("send conflict create")
        .json()
        .await
        .expect("parse conflict create");
    assert!(
        create_conflict_resp.error.is_some(),
        "peer_group.create must fail when explicit lan_port is occupied"
    );

    let status_after_conflict: JsonRpcResponse = http
        .post(format!("{owner1_url}/api/rpc"))
        .bearer_auth(&owner1.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "peer_group.status",
            "params": {}
        }))
        .send()
        .await
        .expect("send status after conflict")
        .json()
        .await
        .expect("parse status after conflict");
    assert!(status_after_conflict.error.is_none());
    let status_after_conflict: PeerGroupStatusResult =
        serde_json::from_value(status_after_conflict.result.expect("status result"))
            .expect("decode status after conflict");
    assert!(
        status_after_conflict.group.is_none(),
        "failed peer_group.create must not persist peer_group to DB"
    );
    assert!(!status_after_conflict.local_peer.lan_listener_active);
    drop(conflict_blocker);

    // 2. 正常にグループを作成して lan_port を永続化した後、再起動時に同ポートが占有されていればエフェメラルポートへフォールバックする
    let create_ok_resp: JsonRpcResponse = http
        .post(format!("{owner1_url}/api/rpc"))
        .bearer_auth(&owner1.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "peer_group.create",
            "params": {
                "name": "Startup Fallback Group",
                "display_name": "Hub PC",
                "enable_lan_listener": true
            }
        }))
        .send()
        .await
        .expect("send ok create")
        .json()
        .await
        .expect("parse ok create");
    assert!(
        create_ok_resp.error.is_none(),
        "create failed: {:?}",
        create_ok_resp.error
    );
    let created_status: PeerGroupStatusResult =
        serde_json::from_value(create_ok_resp.result.expect("create result"))
            .expect("decode created status");
    let persisted_port = created_status
        .local_peer
        .lan_listen_port
        .expect("persisted lan_listen_port");
    assert!(persisted_port > 0);
    assert_eq!(
        created_status.group.as_ref().and_then(|g| g.lan_port),
        Some(persisted_port)
    );

    owner1.request_shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), owner1.wait()).await;

    let startup_blocker = tokio::net::TcpListener::bind(("127.0.0.1", persisted_port))
        .await
        .expect("occupy persisted lan_port before restart");

    let owner2 = start_owner(data_dir, Arc::clone(&secret_store)).await;
    let owner2_url = format!("http://127.0.0.1:{}", owner2.addr.port());
    let restarted_status_resp: JsonRpcResponse = http
        .post(format!("{owner2_url}/api/rpc"))
        .bearer_auth(&owner2.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "peer_group.status",
            "params": {}
        }))
        .send()
        .await
        .expect("send restarted status")
        .json()
        .await
        .expect("parse restarted status");
    assert!(restarted_status_resp.error.is_none());
    let restarted_status: PeerGroupStatusResult = serde_json::from_value(
        restarted_status_resp
            .result
            .expect("restarted status result"),
    )
    .expect("decode restarted status");
    assert!(restarted_status.local_peer.lan_listener_active);
    let fallback_port = restarted_status
        .local_peer
        .lan_listen_port
        .expect("fallback lan_listen_port");
    assert!(fallback_port > 0);
    assert_ne!(
        fallback_port, persisted_port,
        "startup must fall back to an ephemeral port when persisted lan_port is occupied"
    );
    assert_eq!(
        restarted_status.group.as_ref().and_then(|g| g.lan_port),
        Some(fallback_port)
    );

    let fallback_health_resp = http
        .get(format!("http://127.0.0.1:{fallback_port}/api/peer/health"))
        .send()
        .await
        .expect("fallback lan health");
    assert_eq!(fallback_health_resp.status(), reqwest::StatusCode::OK);

    drop(startup_blocker);
    owner2.request_shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), owner2.wait()).await;
}

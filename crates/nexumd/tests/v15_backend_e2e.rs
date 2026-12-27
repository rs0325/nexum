//! `v1.5` (M11-2) バックエンド E2E 統合テスト:
//! プロジェクト安全削除・セッション削除/並べ替え/完了/稼働時刻・`workspace.search_files`/`list_skills`・
//! 添付ステージング＆境界拒否・`pty.delete`・`github.summary` フォールバック・`usage.summary` 予算ゲージ。

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode,
    GithubAvailabilityStatus, GithubSummaryResult, HarnessGetResult, JsonRpcResponse,
    NormalizedAgentEvent, ProjectDeleteResult, ProjectListResult, ProjectRecord,
    ProjectReorderResult, PromptAttachmentInput, PromptAttachmentKind, PtyDeleteResult, PtyInfo,
    SessionDeleteResult, SessionEventsResult, SessionListResult, SessionReorderResult,
    SessionReorderScope, SessionSearchResult, SessionSendTurnResult, SessionSetCompletedResult,
    SessionStatus, SessionSteerDelivery, SessionSteerResult, SessionSummary, StagedAttachment,
    TurnStopReason, UsageSummaryResult, WorkspaceListSkillsResult, WorkspaceRecord,
    WorkspaceReorderResult, WorkspaceSearchFilesResult, rpc_methods,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::unix_time_ms;
use nexum_core::secrets::InMemorySecretStore;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::llm::{LlmDeltaStream, LlmTransport};
use nexum_harness::ports::{HarnessError, LlmChatRequest, LlmStreamDelta, LlmTokenUsage};
use nexumd::{DaemonOptions, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

/// 受信プロンプトを記録し、任意でターン実行を待機させられるテスト用ドライバー。
struct RecordingTestDriver {
    driver_id: String,
    recorded_prompts: Arc<Mutex<Vec<String>>>,
    hold_turn: Arc<Notify>,
    should_hold: bool,
}

impl RecordingTestDriver {
    fn instant(driver_id: &str) -> (Self, Arc<Mutex<Vec<String>>>) {
        let prompts = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                driver_id: driver_id.to_owned(),
                recorded_prompts: Arc::clone(&prompts),
                hold_turn: Arc::new(Notify::new()),
                should_hold: false,
            },
            prompts,
        )
    }

    fn blocking(driver_id: &str) -> (Self, Arc<Notify>) {
        let hold = Arc::new(Notify::new());
        (
            Self {
                driver_id: driver_id.to_owned(),
                recorded_prompts: Arc::new(Mutex::new(Vec::new())),
                hold_turn: Arc::clone(&hold),
                should_hold: true,
            },
            hold,
        )
    }
}

struct RecordingLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    recorded_prompts: Arc<Mutex<Vec<String>>>,
    hold_turn: Arc<Notify>,
    should_hold: bool,
}

impl LiveSession for RecordingLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let prompts = Arc::clone(&self.recorded_prompts);
        let hold = Arc::clone(&self.hold_turn);
        let should_hold = self.should_hold;
        Box::pin(async move {
            prompts.lock().unwrap().push(input.prompt.clone());
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                if should_hold {
                    hold.notified().await;
                }
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id.clone(),
                        delta: "acknowledged".to_owned(),
                    })
                    .await;
                let _ = tx
                    .send(NormalizedAgentEvent::UsageReported {
                        turn_id: Some(input.turn_id.clone()),
                        input_tokens: 120,
                        output_tokens: 45,
                        cached_input_tokens: Some(30),
                        cache_creation_input_tokens: Some(10),
                        cost_microdollars: Some(5_000),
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
        self.hold_turn.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.hold_turn.notify_waiters();
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for RecordingTestDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        "Recording Test Driver"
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

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: Some("recording-test".to_owned()),
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let prompts = Arc::clone(&self.recorded_prompts);
        let hold = Arc::clone(&self.hold_turn);
        let should_hold = self.should_hold;
        Box::pin(async move {
            Ok(Arc::new(RecordingLiveSession {
                event_tx,
                recorded_prompts: prompts,
                hold_turn: hold,
                should_hold,
            }) as Arc<dyn LiveSession>)
        })
    }
}

/// ハーネス予算ゲージ検証用の静的 LLM トランスポート。
struct StaticUsageTransport;

#[async_trait::async_trait]
impl LlmTransport for StaticUsageTransport {
    async fn stream_chat(&self, _request: LlmChatRequest) -> Result<LlmDeltaStream, HarnessError> {
        let deltas = vec![
            LlmStreamDelta::TextDelta {
                delta: "harness reply".to_owned(),
            },
            LlmStreamDelta::Usage {
                usage: LlmTokenUsage {
                    input_tokens: 2_000,
                    output_tokens: 500,
                    estimated_cost_usd: 0.25,
                },
            },
            LlmStreamDelta::Done,
        ];
        Ok(Box::pin(futures_util::stream::iter(
            deltas.into_iter().map(Ok),
        )))
    }
}

async fn rpc_call(
    client: &Client,
    base_url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> JsonRpcResponse {
    client
        .post(format!("{base_url}/api/rpc"))
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("rpc request")
        .json::<JsonRpcResponse>()
        .await
        .expect("rpc json")
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    client: &Client,
    base_url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> T {
    let resp = rpc_call(client, base_url, token, method, params).await;
    assert!(
        resp.error.is_none(),
        "expected ok for {method}, got error: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("result present")).expect("deserialize result")
}

async fn wait_session_idle(client: &Client, base_url: &str, token: &str, session_id: &str) {
    for _ in 0..80 {
        let list: SessionListResult =
            rpc_ok(client, base_url, token, "session.list", json!({})).await;
        if let Some(s) = list.sessions.iter().find(|s| s.session_id == session_id)
            && s.status == SessionStatus::Idle
            && s.last_output_at_ms.is_some()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("session {session_id} did not reach Idle with last_output_at_ms in time");
}

#[tokio::test]
async fn projects_sessions_workspace_search_skills_and_attachments_e2e() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_a = tmp.path().join("ws_alpha");
    let ws_b = tmp.path().join("ws_beta");
    fs::create_dir_all(ws_a.join("src")).expect("ws_a/src");
    fs::create_dir_all(ws_a.join("node_modules/pkg")).expect("node_modules");
    fs::create_dir_all(ws_a.join("target/debug")).expect("target");
    for args in [
        vec!["init"],
        vec!["worktree", "add", "--orphan", "-b", "linked", "../linked"],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&ws_a)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let linked_image = tmp.path().join("linked/shot.png");
    fs::write(&linked_image, b"\x89PNG\r\n\x1a\n").unwrap();
    fs::create_dir_all(ws_a.join(".nexum/skills/code-review")).expect("nexum skill");
    fs::create_dir_all(ws_a.join(".claude/skills/refactor")).expect("claude skill");
    fs::create_dir_all(&ws_b).expect("ws_b");

    fs::write(ws_a.join("src/MainApp.rs"), "fn main() {}\n").expect("write src");
    fs::write(ws_a.join("src/notes.txt"), "workspace note content\n").expect("write note");
    fs::write(ws_a.join("node_modules/pkg/MainApp.js"), "// ignored\n").expect("write nm");
    fs::write(ws_a.join("target/debug/MainApp.exe"), "bin").expect("write target");
    fs::write(
        ws_a.join(".nexum/skills/code-review/SKILL.md"),
        "---\nname: code-review\ndescription: Review Rust diffs safely\n---\n# Code Review\n",
    )
    .expect("write skill 1");
    fs::write(
        ws_a.join(".claude/skills/refactor/SKILL.md"),
        "# Refactor Assistant\nHelps split large modules.\n",
    )
    .expect("write skill 2");

    let (instant_driver, recorded_prompts) = RecordingTestDriver::instant("rec_instant");
    let (blocking_driver, hold_notify) = RecordingTestDriver::blocking("rec_blocking");

    let daemon = start_daemon_with_options(
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir: data_dir.clone(),
            heartbeat_interval: Duration::from_secs(30),
        },
        vec![Arc::new(instant_driver), Arc::new(blocking_driver)],
        DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            harness_transport_override: Some(Arc::new(StaticUsageTransport)),
            ..DaemonOptions::default()
        },
    )
    .await
    .expect("start daemon");

    let base_url = format!("http://{}", daemon.addr);
    let token = daemon.token.clone();
    let client = Client::new();

    // 1. ワークスペース登録・更新・並べ替え
    let w1: WorkspaceRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        "workspace.create",
        json!({ "name": "Alpha", "root_path": ws_a }),
    )
    .await;
    let w2: WorkspaceRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        "workspace.create",
        json!({ "name": "Beta", "root_path": ws_b }),
    )
    .await;

    let w1_upd: WorkspaceRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::WORKSPACE_UPDATE,
        json!({ "workspace_id": w1.workspace_id, "name": "Alpha Prime", "is_collapsed": true }),
    )
    .await;
    assert_eq!(w1_upd.name, "Alpha Prime");
    assert!(w1_upd.is_collapsed);

    let ws_reordered: WorkspaceReorderResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::WORKSPACE_REORDER,
        json!({ "workspace_ids": [w2.workspace_id, w1.workspace_id] }),
    )
    .await;
    assert_eq!(ws_reordered.workspaces[0].workspace_id, w2.workspace_id);
    assert_eq!(ws_reordered.workspaces[1].workspace_id, w1.workspace_id);

    // 2. workspace.search_files（大文字小文字無視・除外ディレクトリ・limit/truncated）
    let search_res: WorkspaceSearchFilesResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::WORKSPACE_SEARCH_FILES,
        json!({ "workspace_id": w1.workspace_id, "query": "mainapp", "limit": 10 }),
    )
    .await;
    assert_eq!(search_res.files.len(), 1);
    assert_eq!(search_res.files[0].relative_path, "src/MainApp.rs");
    assert!(!search_res.truncated);

    let trunc_res: WorkspaceSearchFilesResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::WORKSPACE_SEARCH_FILES,
        json!({ "workspace_id": w1.workspace_id, "query": "", "limit": 1 }),
    )
    .await;
    assert_eq!(trunc_res.files.len(), 1);
    assert!(trunc_res.truncated);

    // 3. workspace.list_skills（SKILL.md + ハーネス）
    let skills_res: WorkspaceListSkillsResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::WORKSPACE_LIST_SKILLS,
        json!({ "workspace_id": w1.workspace_id }),
    )
    .await;
    assert!(
        skills_res
            .skills
            .iter()
            .any(|s| s.name == "code-review" && s.source == "nexum")
    );
    assert!(
        skills_res
            .skills
            .iter()
            .any(|s| s.name == "Refactor Assistant" && s.source == "claude")
    );
    assert!(skills_res.skills.iter().any(|s| s.source == "harness"));

    // 4. プロジェクト CRUD & 安全削除
    let p1: ProjectRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::PROJECT_CREATE,
        json!({ "name": "Core", "color": "#22c55e", "description": "Core work" }),
    )
    .await;
    let p2: ProjectRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::PROJECT_CREATE,
        json!({ "name": "UI" }),
    )
    .await;

    let p_reordered: ProjectReorderResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::PROJECT_REORDER,
        json!({ "project_ids": [p2.project_id, p1.project_id] }),
    )
    .await;
    assert_eq!(p_reordered.projects[0].project_id, p2.project_id);

    let s1: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": w1.workspace_id,
            "driver_id": "rec_instant",
            "title": "Instant Session",
            "project_id": p1.project_id,
        }),
    )
    .await;
    assert_eq!(s1.project_id.as_deref(), Some(p1.project_id.as_str()));

    let p1_del: ProjectDeleteResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::PROJECT_DELETE,
        json!({ "project_id": p1.project_id }),
    )
    .await;
    assert!(p1_del.deleted);
    assert_eq!(p1_del.unassigned_session_ids, vec![s1.session_id.clone()]);

    let projects_after: ProjectListResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::PROJECT_LIST,
        json!({}),
    )
    .await;
    assert_eq!(projects_after.projects.len(), 1);

    // 5. 添付ステージング・境界拒否・send_turn 注入・稼働時刻
    let bad_traversal = rpc_call(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s1.session_id,
            "file_name": "../escape.txt",
            "data_base64": BASE64_STANDARD.encode(b"evil"),
        }),
    )
    .await;
    assert_eq!(
        bad_traversal.error.expect("must deny traversal").code,
        ErrorCode::PathDenied
    );

    let bad_reserved = rpc_call(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s1.session_id,
            "file_name": "CON.txt",
            "data_base64": BASE64_STANDARD.encode(b"evil"),
        }),
    )
    .await;
    assert_eq!(
        bad_reserved.error.expect("must deny reserved name").code,
        ErrorCode::PathDenied
    );

    let staged_txt: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s1.session_id,
            "file_name": "spec.txt",
            "data_base64": BASE64_STANDARD.encode(b"hello attachment body"),
        }),
    )
    .await;
    assert_eq!(staged_txt.kind, PromptAttachmentKind::TextFile);
    assert!(Path::new(&staged_txt.staged_path).is_file());

    // `<data_dir>/daemon.token` への HostPath 添付は PathDenied で拒否
    let secret_host_err = rpc_call(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({
            "session_id": s1.session_id,
            "prompt": "read token",
            "attachments": [
                PromptAttachmentInput::HostPath {
                    path: data_dir.join("daemon.token").to_string_lossy().into_owned(),
                    kind: PromptAttachmentKind::TextFile,
                }
            ]
        }),
    )
    .await;
    assert_eq!(
        secret_host_err.error.expect("must deny daemon.token").code,
        ErrorCode::PathDenied
    );

    // 正常な Staged + WS 内 HostPath 添付付きターン送信 + reasoning_effort 更新
    let _turn_res: SessionSendTurnResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({
            "session_id": s1.session_id,
            "prompt": "Please inspect these files",
            "reasoning_effort": "high",
            "attachments": [
                PromptAttachmentInput::Staged {
                    attachment_id: staged_txt.attachment_id.clone(),
                },
                PromptAttachmentInput::HostPath {
                    path: ws_a.join("src/notes.txt").to_string_lossy().into_owned(),
                    kind: PromptAttachmentKind::TextFile,
                },
                PromptAttachmentInput::HostPath {
                    path: linked_image.to_string_lossy().into_owned(),
                    kind: PromptAttachmentKind::Image,
                }
            ]
        }),
    )
    .await;

    wait_session_idle(&client, &base_url, &token, &s1.session_id).await;

    // ドライバーへ渡されたプロンプトに <attached_context> が含まれ、UserMessage.content は純粋であること
    {
        let prompts = recorded_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("<attached_context>"));
        assert!(prompts[0].contains("hello attachment body"));
        assert!(prompts[0].contains("workspace note content"));
        assert!(prompts[0].ends_with("Please inspect these files"));
    }

    let events_res: SessionEventsResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.events",
        json!({ "session_id": s1.session_id }),
    )
    .await;
    let user_msg = events_res
        .events
        .iter()
        .find_map(|e| match &e.event {
            NormalizedAgentEvent::UserMessage {
                content,
                attachments,
                ..
            } => Some((content.clone(), attachments.clone())),
            _ => None,
        })
        .expect("UserMessage present");
    assert_eq!(user_msg.0, "Please inspect these files");
    let attachments = user_msg.1.unwrap();
    assert_eq!(attachments.len(), 3);
    assert_eq!(attachments[2].mime_type.as_deref(), Some("image/png"));
    assert_eq!(attachments[2].byte_length, 8);

    // セッション完了切替・並べ替え・稼働時刻・reasoning_effort の永続化確認
    let completed: SessionSetCompletedResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_SET_COMPLETED,
        json!({ "session_id": s1.session_id, "completed": true }),
    )
    .await;
    assert!(completed.session.completed_at_ms.is_some());
    assert!(completed.session.last_turn_started_at_ms.is_some());
    assert!(completed.session.last_output_at_ms.is_some());
    assert_eq!(completed.session.reasoning_effort.as_deref(), Some("high"));

    // 6. 稼働中セッションの削除保護 (force_stop=false -> Conflict, force_stop=true -> 削除 & 添付掃除)
    let s_run: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": w1.workspace_id,
            "driver_id": "rec_blocking",
            "title": "Running Session",
        }),
    )
    .await;
    let staged_for_run: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s_run.session_id,
            "file_name": "temp.txt",
            "data_base64": BASE64_STANDARD.encode(b"cleanup me"),
        }),
    )
    .await;
    assert!(Path::new(&staged_for_run.staged_path).exists());

    let _: SessionSendTurnResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({ "session_id": s_run.session_id, "prompt": "hold" }),
    )
    .await;

    let del_conflict = rpc_call(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_DELETE,
        json!({ "session_id": s_run.session_id, "force_stop": false }),
    )
    .await;
    assert_eq!(
        del_conflict.error.expect("running delete conflict").code,
        ErrorCode::Conflict
    );

    let del_ok: SessionDeleteResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_DELETE,
        json!({ "session_id": s_run.session_id, "force_stop": true }),
    )
    .await;
    assert!(del_ok.deleted);
    hold_notify.notify_waiters();
    assert!(!Path::new(&staged_for_run.staged_path).exists());

    // セッション並べ替え RPC
    let reorder_sess: SessionReorderResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_REORDER,
        json!({
            "scope": SessionReorderScope::Workspace,
            "workspace_id": w1.workspace_id,
            "session_ids": [s1.session_id],
        }),
    )
    .await;
    assert_eq!(reorder_sess.updated.len(), 1);
    assert_eq!(reorder_sess.updated[0].sort_order, 1000);

    // 7. github.summary 異常系フォールバック（非 Git リポ -> NotGitRepo）
    let gh_not_git: GithubSummaryResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::GITHUB_SUMMARY,
        json!({ "workspace_id": w2.workspace_id }),
    )
    .await;
    assert_eq!(gh_not_git.status, GithubAvailabilityStatus::NotGitRepo);
    assert!(gh_not_git.guidance_message.is_some());

    // 8. pty.delete（生存中は Conflict、force_kill=true で削除）
    let pty: PtyInfo = rpc_ok(
        &client,
        &base_url,
        &token,
        "pty.create",
        json!({ "workspace_id": w1.workspace_id, "cols": 80, "rows": 24 }),
    )
    .await;
    let pty_conflict = rpc_call(
        &client,
        &base_url,
        &token,
        rpc_methods::PTY_DELETE,
        json!({ "pty_id": pty.pty_id, "force_kill": false }),
    )
    .await;
    assert_eq!(
        pty_conflict.error.expect("alive pty conflict").code,
        ErrorCode::Conflict
    );
    let pty_del: PtyDeleteResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::PTY_DELETE,
        json!({ "pty_id": pty.pty_id, "force_kill": true }),
    )
    .await;
    assert!(pty_del.deleted);

    // 9. usage.summary（ハーネス予算残枠ゲージ + 期間別集計 + quota_notes）
    let default_harness: HarnessGetResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "harness.get",
        json!({ "workspace_id": w1.workspace_id, "name": "default" }),
    )
    .await;
    let mut custom_harness = default_harness.config;
    custom_harness.name = "budget-harness".to_owned();
    custom_harness.policy.budget.max_turns = Some(10);
    custom_harness.policy.budget.max_input_tokens = Some(10_000);
    custom_harness.policy.budget.max_cost_usd = Some(1.0);
    let _: Value = rpc_ok(
        &client,
        &base_url,
        &token,
        "harness.save",
        json!({
            "workspace_id": w1.workspace_id,
            "name": "budget-harness",
            "source": { "kind": "config", "config": custom_harness },
        }),
    )
    .await;

    let _: Value = rpc_ok(
        &client,
        &base_url,
        &token,
        "secret.set_provider_key",
        json!({ "provider_id": "openai", "api_key": "test-dummy-key-for-v15-e2e" }),
    )
    .await;

    let s_harness: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": w1.workspace_id,
            "driver_id": BUILTIN_HARNESS_DRIVER_ID,
            "title": "Harness Budget Session",
            "harness_name": "budget-harness",
        }),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({ "session_id": s_harness.session_id, "prompt": "budget check" }),
    )
    .await;
    wait_session_idle(&client, &base_url, &token, &s_harness.session_id).await;

    let now = unix_time_ms();
    let usage_res: UsageSummaryResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::USAGE_SUMMARY,
        json!({
            "workspace_id": w1.workspace_id,
            "session_id": s_harness.session_id,
            "today_start_ms": now.saturating_sub(60_000),
            "month_start_ms": now.saturating_sub(3_600_000),
        }),
    )
    .await;
    assert!(usage_res.global.today.input_tokens >= 2_120);
    assert!(usage_res.global.today.cached_input_tokens >= 30);
    assert!(usage_res.global.today.cache_creation_input_tokens >= 10);
    assert!(!usage_res.quota_notes.is_empty());

    let active = usage_res
        .active_session
        .expect("active harness session breakdown");
    assert_eq!(active.session_id, s_harness.session_id);
    assert_eq!(active.metrics.input_tokens, 2_000);
    assert_eq!(active.metrics.output_tokens, 500);
    let gauge = active.budget_gauge.expect("budget_gauge present");
    assert_eq!(gauge.harness_name, "budget-harness");
    assert!(gauge.limits_configured);
    let turns_g = gauge.turns.expect("turns gauge");
    assert_eq!(turns_g.limit, 10.0);
    assert_eq!(turns_g.used, 1.0);
    let tokens_g = gauge.input_tokens.expect("input_tokens gauge");
    assert_eq!(tokens_g.limit, 10_000.0);
    assert_eq!(tokens_g.used, 2_000.0);
    let cost_g = gauge.cost_usd.expect("cost gauge");
    assert_eq!(cost_g.limit, 1.0);
    assert!((cost_g.used - 0.25).abs() < 1e-6);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon clean shutdown");
}

#[tokio::test]
async fn v15_security_and_edge_case_regressions() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws = tmp.path().join("ws_reg");
    let outside = tmp.path().join("outside_secret");
    fs::create_dir_all(ws.join("src")).expect("ws/src");
    fs::create_dir_all(ws.join(".nexum/skills/no-desc-skill")).expect("skill dir");
    fs::create_dir_all(&outside).expect("outside");

    fs::write(ws.join("src/sample.txt"), "hello sample\n").expect("sample");
    fs::write(outside.join("secret.txt"), "outside secret\n").expect("outside secret");

    // 40 KiB のテキストファイル（インライン展開上限 32 KiB 超過）
    let big_text_path = ws.join("src/large_doc.txt");
    let big_text_marker = "LARGE_TEXT_SENTINEL_SHOULD_NOT_BE_INLINED";
    let mut big_text = String::from(big_text_marker);
    big_text.push_str(&"x".repeat(40 * 1024));
    fs::write(&big_text_path, &big_text).expect("write big_text");

    // frontmatter に description がない SKILL.md（閉じ `---` 以降の本文のみ抽出されるべき）
    fs::write(
        ws.join(".nexum/skills/no-desc-skill/SKILL.md"),
        "---\nname: no-desc-skill\n---\n# Heading Ignored For Desc\nActual body summary line.\n",
    )
    .expect("write no-desc skill");

    let (instant_driver, recorded_prompts) = RecordingTestDriver::instant("rec_reg");
    let daemon = start_daemon_with_options(
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir: data_dir.clone(),
            heartbeat_interval: Duration::from_secs(30),
        },
        vec![Arc::new(instant_driver)],
        DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            ..DaemonOptions::default()
        },
    )
    .await
    .expect("start daemon");

    let base_url = format!("http://{}", daemon.addr);
    let token = daemon.token.clone();
    let client = Client::new();

    let workspace: WorkspaceRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        "workspace.create",
        json!({ "name": "RegWS", "root_path": ws }),
    )
    .await;

    // 1. [Item 10] session.create で不正 reasoning_effort（制御文字）を拒否
    let bad_create_effort = rpc_call(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": workspace.workspace_id,
            "driver_id": "rec_reg",
            "title": "Bad Effort",
            "reasoning_effort": "high\nnewline",
        }),
    )
    .await;
    assert_eq!(
        bad_create_effort
            .error
            .expect("must reject invalid reasoning_effort on create")
            .code,
        ErrorCode::InvalidParams
    );

    let s1: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": workspace.workspace_id,
            "driver_id": "rec_reg",
            "title": "Reg Session 1",
            "reasoning_effort": "low",
        }),
    )
    .await;
    let s2: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": workspace.workspace_id,
            "driver_id": "rec_reg",
            "title": "Reg Session 2",
        }),
    )
    .await;

    // 2. [B-1] 2.5 MiB の添付が HTTP `/api/rpc` を通過すること
    let payload_2_5_mib = vec![b'A'; 2_500_000];
    let staged_large: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s1.session_id,
            "file_name": "large_2_5mb.bin",
            "data_base64": BASE64_STANDARD.encode(&payload_2_5_mib),
        }),
    )
    .await;
    assert_eq!(staged_large.byte_length, 2_500_000);

    // 3. [B-1] 10 MiB 超 Base64 がデコード前チェックで即 InvalidParams 拒否されること
    let oversized_b64 = "A".repeat(14_000_000);
    let oversized_resp = rpc_call(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s1.session_id,
            "file_name": "too_big.bin",
            "data_base64": oversized_b64,
        }),
    )
    .await;
    assert_eq!(
        oversized_resp
            .error
            .expect("oversized base64 must fail")
            .code,
        ErrorCode::InvalidParams
    );

    // 4. [B-3] Staged attachment_id の前方一致ワイルドカード ("att")・不正形式を InvalidParams で拒否
    for bad_id in ["att", "att_1234", "att_ABCDEF0123456789ABCDEF0123456789"] {
        let bad_staged = rpc_call(
            &client,
            &base_url,
            &token,
            "session.send_turn",
            json!({
                "session_id": s1.session_id,
                "prompt": "wildcard test",
                "reasoning_effort": "max",
                "attachments": [
                    PromptAttachmentInput::Staged {
                        attachment_id: bad_id.to_owned(),
                    }
                ]
            }),
        )
        .await;
        assert_eq!(
            bad_staged
                .error
                .expect("invalid staged attachment_id must fail")
                .code,
            ErrorCode::InvalidParams
        );
    }

    // [Item 10] 添付検証失敗時は reasoning_effort が更新されないこと
    let list_after_fail: SessionListResult =
        rpc_ok(&client, &base_url, &token, "session.list", json!({})).await;
    let s1_after_fail = list_after_fail
        .sessions
        .iter()
        .find(|s| s.session_id == s1.session_id)
        .expect("s1 present");
    assert_eq!(s1_after_fail.reasoning_effort.as_deref(), Some("low"));

    // 5. [B-4] 相対パス、予約デバイス名、代替データストリームを拒否する。
    let ads = ws.join("src/sample.txt:stream");
    for bad_host in [
        "src/sample.txt",
        "C:sample.txt",
        "CON.txt",
        ads.to_str().unwrap(),
    ] {
        let resp = rpc_call(
            &client,
            &base_url,
            &token,
            "session.send_turn",
            json!({
                "session_id": s1.session_id,
                "prompt": "relative path test",
                "attachments": [
                    PromptAttachmentInput::HostPath {
                        path: bad_host.to_owned(),
                        kind: PromptAttachmentKind::TextFile,
                    }
                ]
            }),
        )
        .await;
        assert_eq!(
            resp.error
                .expect("relative/reserved host path must fail")
                .code,
            ErrorCode::PathDenied
        );
    }

    // 6. [Item 11] 他セッションの添付ファイルを HostPath で参照することは PathDenied
    let cross_session_err = rpc_call(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({
            "session_id": s2.session_id,
            "prompt": "steal s1 attachment",
            "attachments": [
                PromptAttachmentInput::HostPath {
                    path: staged_large.staged_path.clone(),
                    kind: PromptAttachmentKind::BinaryFile,
                }
            ]
        }),
    )
    .await;
    assert_eq!(
        cross_session_err
            .error
            .expect("cross-session host path must fail")
            .code,
        ErrorCode::PathDenied
    );

    // 7. [Item 8] 4 KiB 超の日本語 UTF-8 テキスト（4096 バイト境界でマルチバイト文字が切断される）が
    //    TextFile として正しく分類されインライン展開されること
    let jp_body = format!("日本語プレフィックス_{}", "あ".repeat(1500));
    assert!(jp_body.len() > 4096);
    let staged_jp: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s1.session_id,
            "file_name": "日本語メモ.txt",
            "data_base64": BASE64_STANDARD.encode(jp_body.as_bytes()),
        }),
    )
    .await;
    assert_eq!(staged_jp.kind, PromptAttachmentKind::TextFile);

    // [B-4] 32 KiB 超のテキスト添付と 4 KiB 超日本語テキストを同時に送信し、
    // 日本語テキストはインライン展開され、40 KiB ファイルはメタデータのみ（本文非展開）となることを検証
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({
            "session_id": s1.session_id,
            "prompt": "check inline behavior",
            "attachments": [
                PromptAttachmentInput::Staged {
                    attachment_id: staged_jp.attachment_id.clone(),
                },
                PromptAttachmentInput::HostPath {
                    path: big_text_path.to_string_lossy().into_owned(),
                    kind: PromptAttachmentKind::TextFile,
                }
            ]
        }),
    )
    .await;
    wait_session_idle(&client, &base_url, &token, &s1.session_id).await;

    {
        let prompts = recorded_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("日本語プレフィックス_あああ"),
            "4 KiB+ Japanese UTF-8 attachment must be inlined as TextFile"
        );
        assert!(
            prompts[0].contains("large_doc.txt"),
            "oversized text attachment metadata must still be present"
        );
        assert!(
            !prompts[0].contains(big_text_marker),
            "text attachment exceeding 32 KiB must not be inlined"
        );
    }

    // 8. [Item 7] frontmatter に description がない SKILL.md で `name: ...` が入らず本文のみ抽出されること
    let skills_res: WorkspaceListSkillsResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::WORKSPACE_LIST_SKILLS,
        json!({ "workspace_id": workspace.workspace_id }),
    )
    .await;
    let no_desc = skills_res
        .skills
        .iter()
        .find(|s| s.name == "no-desc-skill")
        .expect("no-desc-skill present");
    assert_eq!(no_desc.description, "Actual body summary line.");

    // 9. [B-2 & Item 9] symlink 脱出拒否・他セッション添付ディレクトリ symlink 削除防止・scratch 清掃
    let scratch_s1 = data_dir.join("scratch").join(&s1.session_id);
    fs::create_dir_all(&scratch_s1).expect("create scratch_s1");
    fs::write(scratch_s1.join("tmp.txt"), "scratch data").expect("write scratch");

    let s2_staged: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": s2.session_id,
            "file_name": "keep_me.txt",
            "data_base64": BASE64_STANDARD.encode(b"must survive"),
        }),
    )
    .await;
    assert!(Path::new(&s2_staged.staged_path).exists());

    // s3 の添付ディレクトリを s2 の添付ディレクトリへの symlink に細工して、
    // (a) s3 へのステージングが PathDenied になること
    // (b) s3 の削除時に s2 の添付ファイルが削除されないこと を検証（symlink 作成権限がある場合）
    let s3: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": workspace.workspace_id,
            "driver_id": "rec_reg",
            "title": "Symlink Victim Session",
        }),
    )
    .await;
    let s2_att_dir = data_dir.join("attachments").join(&s2.session_id);
    let s3_att_dir = data_dir.join("attachments").join(&s3.session_id);
    #[cfg(unix)]
    let dir_link_created = std::os::unix::fs::symlink(&s2_att_dir, &s3_att_dir).is_ok();
    #[cfg(windows)]
    let dir_link_created = std::os::windows::fs::symlink_dir(&s2_att_dir, &s3_att_dir).is_ok();

    if dir_link_created {
        let stage_through_link = rpc_call(
            &client,
            &base_url,
            &token,
            rpc_methods::SESSION_STAGE_ATTACHMENT,
            json!({
                "session_id": s3.session_id,
                "file_name": "evil.txt",
                "data_base64": BASE64_STANDARD.encode(b"escape"),
            }),
        )
        .await;
        assert_eq!(
            stage_through_link
                .error
                .expect("staging into symlink session dir must fail")
                .code,
            ErrorCode::PathDenied
        );

        let del_s3: SessionDeleteResult = rpc_ok(
            &client,
            &base_url,
            &token,
            rpc_methods::SESSION_DELETE,
            json!({ "session_id": s3.session_id, "force_stop": true }),
        )
        .await;
        assert!(del_s3.deleted);
        assert!(
            Path::new(&s2_staged.staged_path).exists(),
            "deleting symlinked session must never delete target session's attachments"
        );
    }

    // s1 削除時に scratch/<s1> も安全清掃されること
    let del_s1: SessionDeleteResult = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_DELETE,
        json!({ "session_id": s1.session_id, "force_stop": true }),
    )
    .await;
    assert!(del_s1.deleted);
    assert!(!scratch_s1.exists());

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon clean shutdown");
}

struct SteerableAttachmentTestDriver {
    driver_id: String,
    recorded_prompts: Arc<Mutex<Vec<String>>>,
    turn_started: Arc<Notify>,
    release_turn: Arc<Notify>,
    hold_next_turn: Arc<std::sync::atomic::AtomicBool>,
}

struct SteerableAttachmentLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    recorded_prompts: Arc<Mutex<Vec<String>>>,
    turn_started: Arc<Notify>,
    release_turn: Arc<Notify>,
    hold_next_turn: Arc<std::sync::atomic::AtomicBool>,
}

impl LiveSession for SteerableAttachmentLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let prompts = Arc::clone(&self.recorded_prompts);
        let turn_started = Arc::clone(&self.turn_started);
        let release_turn = Arc::clone(&self.release_turn);
        let should_hold = self
            .hold_next_turn
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        Box::pin(async move {
            prompts.lock().unwrap().push(input.prompt.clone());
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                if should_hold {
                    turn_started.notify_waiters();
                    release_turn.notified().await;
                }
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id.clone(),
                        delta: "attachment turn ok".to_owned(),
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

    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let prompts = Arc::clone(&self.recorded_prompts);
        Box::pin(async move {
            prompts.lock().unwrap().push(input.prompt);
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_turn.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_turn.notify_waiters();
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for SteerableAttachmentTestDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        "Steerable Attachment Test Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::Mock,
            supports_mid_turn_steer: true,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: Some("mock".to_owned()),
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
        let turn_started = Arc::clone(&self.turn_started);
        let release_turn = Arc::clone(&self.release_turn);
        let hold_next_turn = Arc::clone(&self.hold_next_turn);
        Box::pin(async move {
            Ok(Arc::new(SteerableAttachmentLiveSession {
                event_tx,
                recorded_prompts,
                turn_started,
                release_turn,
                hold_next_turn,
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn attachment_only_empty_prompt_send_turn_steer_search_and_fork_handover() {
    let temp = TempDir::new().expect("tempdir");
    let data_dir = temp.path().join("data");
    let ws_root = temp.path().join("ws_empty_prompt");
    fs::create_dir_all(&ws_root).expect("create ws");

    let recorded_prompts = Arc::new(Mutex::new(Vec::new()));
    let turn_started = Arc::new(Notify::new());
    let release_turn = Arc::new(Notify::new());
    let hold_next_turn = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let driver = SteerableAttachmentTestDriver {
        driver_id: "steer_att_test".to_owned(),
        recorded_prompts: Arc::clone(&recorded_prompts),
        turn_started: Arc::clone(&turn_started),
        release_turn: Arc::clone(&release_turn),
        hold_next_turn: Arc::clone(&hold_next_turn),
    };

    let daemon = start_daemon_with_options(
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir,
            heartbeat_interval: Duration::from_secs(30),
        },
        vec![Arc::new(driver)],
        DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            ..DaemonOptions::default()
        },
    )
    .await
    .expect("start daemon");

    let base_url = format!("http://{}", daemon.addr);
    let token = daemon.token.clone();
    let client = Client::new();

    let workspace: WorkspaceRecord = rpc_ok(
        &client,
        &base_url,
        &token,
        "workspace.create",
        json!({ "name": "EmptyPromptWS", "root_path": ws_root }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.create",
        json!({
            "workspace_id": workspace.workspace_id,
            "driver_id": "steer_att_test",
            "title": "Attachment Only Session",
        }),
    )
    .await;

    let staged_img: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": session.session_id,
            "file_name": "diagram.png",
            "mime_type": "image/png",
            "data_base64": BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\nfake"),
        }),
    )
    .await;

    let staged_txt: StagedAttachment = rpc_ok(
        &client,
        &base_url,
        &token,
        rpc_methods::SESSION_STAGE_ATTACHMENT,
        json!({
            "session_id": session.session_id,
            "file_name": "extra_note.txt",
            "mime_type": "text/plain",
            "data_base64": BASE64_STANDARD.encode(b"follow-up note"),
        }),
    )
    .await;

    // 1. 本文空 + 添付で session.send_turn を開始（実行中で一時停止）
    let started_waiter = turn_started.notified();
    let send_res: SessionSendTurnResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({
            "session_id": session.session_id,
            "prompt": "",
            "attachments": [
                PromptAttachmentInput::Staged {
                    attachment_id: staged_img.attachment_id.clone(),
                }
            ]
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), started_waiter)
        .await
        .expect("turn should start");

    // 2. 実行中ターンに対して本文空 + 添付で session.steer を送信
    let steer_res: SessionSteerResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.steer",
        json!({
            "session_id": session.session_id,
            "prompt": "",
            "attachments": [
                PromptAttachmentInput::Staged {
                    attachment_id: staged_txt.attachment_id.clone(),
                }
            ]
        }),
    )
    .await;
    assert_eq!(steer_res.turn_id, send_res.turn_id);
    assert_eq!(steer_res.delivery, SessionSteerDelivery::Steered);

    // ターンを完走させる
    release_turn.notify_waiters();
    wait_session_idle(&client, &base_url, &token, &session.session_id).await;

    // 3. NormalizedAgentEvent::UserMessage.content は "" のまま添付が保持されること
    let events_res: SessionEventsResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.events",
        json!({ "session_id": session.session_id, "after_seq_id": 0, "limit": 50 }),
    )
    .await;
    let user_messages: Vec<(&str, Vec<&str>)> = events_res
        .events
        .iter()
        .filter_map(|ev| match &ev.event {
            NormalizedAgentEvent::UserMessage {
                content,
                attachments,
                ..
            } => Some((
                content.as_str(),
                attachments
                    .as_ref()
                    .map(|list| list.iter().map(|a| a.display_name.as_str()).collect())
                    .unwrap_or_default(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_messages,
        vec![("", vec!["diagram.png"]), ("", vec!["extra_note.txt"])]
    );

    // 4. FTS 検索（session.search）で添付名サマリがヒットすること
    let search_img: SessionSearchResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.search",
        json!({
            "workspace_id": workspace.workspace_id,
            "query": "diagram",
            "limit": 20,
        }),
    )
    .await;
    assert!(
        search_img
            .hits
            .iter()
            .any(|hit| hit.session_id == session.session_id && hit.role == "user"),
        "attachment-only send_turn must be searchable via FTS: {:?}",
        search_img.hits
    );

    let search_steer: SessionSearchResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.search",
        json!({
            "workspace_id": workspace.workspace_id,
            "query": "extra_note",
            "limit": 20,
        }),
    )
    .await;
    assert!(
        search_steer
            .hits
            .iter()
            .any(|hit| hit.session_id == session.session_id && hit.role == "user"),
        "attachment-only steer must be searchable via FTS: {:?}",
        search_steer.hits
    );

    // 5. session.fork の引き継ぎ文脈に添付ターンのサマリが含まれること
    let forked: SessionSummary = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.fork",
        json!({
            "source_session_id": session.session_id,
            "target_driver_id": "steer_att_test",
            "title": "Forked Attachment Session",
        }),
    )
    .await;

    let _fork_turn: SessionSendTurnResult = rpc_ok(
        &client,
        &base_url,
        &token,
        "session.send_turn",
        json!({
            "session_id": forked.session_id,
            "prompt": "follow up after fork",
        }),
    )
    .await;
    wait_session_idle(&client, &base_url, &token, &forked.session_id).await;

    {
        let prompts = recorded_prompts.lock().unwrap();
        let fork_prompt = prompts.last().expect("fork turn prompt recorded");
        assert!(
            fork_prompt.contains("<prior_conversation_context>"),
            "fork handover block missing: {fork_prompt}"
        );
        assert!(
            fork_prompt.contains("[user] [attachment: diagram.png]"),
            "send_turn attachment summary missing from fork handover: {fork_prompt}"
        );
        assert!(
            fork_prompt.contains("[user] [attachment: extra_note.txt]"),
            "steer attachment summary missing from fork handover: {fork_prompt}"
        );
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon clean shutdown");
}

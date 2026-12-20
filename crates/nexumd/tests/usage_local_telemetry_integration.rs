#![forbid(unsafe_code)]
//! Issue #234: 外部 CLI ローカル使用量ログ・クォータテレメトリ統合テスト。

use std::sync::Arc;
use std::time::Duration;

use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, JsonRpcResponse,
    NormalizedAgentEvent, QuotaWindowMeasureKind, QuotaWindowSourceKind, SessionListResult,
    SessionSendTurnResult, SessionStatus, SessionSummary, TurnStopReason, UsageSummaryResult,
    WorkspaceRecord, rpc_methods,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::unix_time_ms;
use nexum_core::secrets::InMemorySecretStore;
use nexumd::{DaemonOptions, ServerConfig, start_daemon_with_options};
use serde_json::{Value, json};
use tokio::sync::mpsc;

async fn rpc_call(
    client: &reqwest::Client,
    http_url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> JsonRpcResponse {
    let resp = client
        .post(format!("{http_url}/api/rpc"))
        .header("authorization", format!("Bearer {token}"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("rpc request");
    assert!(resp.status().is_success());
    resp.json::<JsonRpcResponse>().await.expect("parse rpc")
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    http_url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> T {
    let resp = rpc_call(client, http_url, token, method, params).await;
    assert!(
        resp.error.is_none(),
        "rpc `{method}` failed: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("rpc result")).expect("decode rpc result")
}

/// 指定の `external_session_id` を持ち、1 ターン実行時に固定トークン使用量を報告するテストドライバー。
struct UsageReportingStubDriver {
    driver_id: String,
    display_name: String,
    available: bool,
    ext_session_id: String,
    report_usage: bool,
}

struct UsageReportingStubSession {
    ext_session_id: String,
    report_usage: bool,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
}

impl LiveSession for UsageReportingStubSession {
    fn external_session_id(&self) -> Option<String> {
        Some(self.ext_session_id.clone())
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let ext = self.ext_session_id.clone();
        let report_usage = self.report_usage;
        Box::pin(async move {
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::ExternalSessionBound {
                        external_session_id: ext,
                    })
                    .await;
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                if report_usage {
                    let _ = tx
                        .send(NormalizedAgentEvent::UsageReported {
                            turn_id: Some(input.turn_id.clone()),
                            input_tokens: 1_000,
                            output_tokens: 200,
                            cached_input_tokens: Some(0),
                            cache_creation_input_tokens: Some(0),
                            cost_microdollars: None,
                        })
                        .await;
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

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for UsageReportingStubDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: true,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
            supports_mid_turn_steer: false,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        let available = self.available;
        Box::pin(async move {
            DriverAvailability {
                available,
                resolved_command: None,
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let ext = self.ext_session_id.clone();
        let report_usage = self.report_usage;
        Box::pin(async move {
            Ok(Arc::new(UsageReportingStubSession {
                ext_session_id: ext,
                report_usage,
                event_tx,
            }) as Arc<dyn LiveSession>)
        })
    }
}

/// 現在の UTC ミリ秒を RFC3339 文字列（`YYYY-MM-DDTHH:MM:SSZ`）へ変換するテスト補助関数。
fn format_rfc3339_utc(epoch_ms: u64) -> String {
    let total_secs = (epoch_ms / 1_000) as i64;
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;
    let second = sec_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[tokio::test]
async fn local_claude_and_codex_telemetry_dedup_isolation_and_opt_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).expect("create workspace");

    let claude_home = tmp.path().join("claude-home");
    let claude_proj = claude_home.join("projects").join("demo-proj");
    std::fs::create_dir_all(&claude_proj).expect("create claude projects dir");

    let codex_home = tmp.path().join("codex-home");
    let codex_day = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("17");
    std::fs::create_dir_all(&codex_day).expect("create codex sessions dir");

    let now_ms = unix_time_ms();
    let recent_ts = format_rfc3339_utc(now_ms.saturating_sub(60_000));
    let future_5h_sec = (now_ms + 3 * 3_600_000) / 1_000;
    let future_7d_sec = (now_ms + 5 * 86_400_000) / 1_000;

    // 1. Claude Code ローカル JSONL:
    //    - セッション A ("nexum-dup-uuid"): Nexum 側でも同 UUID で UsageReported 済み → 二重計上されないこと
    //    - セッション B ("claude-ext-only"): ストリーミング重複 2 チャンク → 最大 1 件 (in=500, out=300, cr=200) のみ計上
    let claude_dup_file = claude_proj.join("nexum-dup-uuid.jsonl");
    std::fs::write(
        &claude_dup_file,
        format!(
            r#"{{"type":"assistant","sessionId":"nexum-dup-uuid","timestamp":"{recent_ts}","message":{{"id":"msg_dup","model":"claude-sonnet-4-5","usage":{{"input_tokens":9999,"output_tokens":8888}}}}}}"#
        ),
    )
    .expect("write claude dup file");

    let claude_ext_file = claude_proj.join("claude-ext-only.jsonl");
    let claude_ext_lines = [
        format!(
            r#"{{"type":"assistant","sessionId":"claude-ext-only","timestamp":"{recent_ts}","message":{{"id":"msg_stream","model":"claude-sonnet-4-5","usage":{{"input_tokens":500,"output_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":0}}}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"claude-ext-only","timestamp":"{recent_ts}","message":{{"id":"msg_stream","model":"claude-sonnet-4-5","usage":{{"input_tokens":500,"output_tokens":300,"cache_read_input_tokens":200,"cache_creation_input_tokens":0}}}}}}"#
        ),
    ];
    std::fs::write(&claude_ext_file, claude_ext_lines.join("\n")).expect("write claude ext file");

    // 2. Codex ローカル rollout JSONL:
    //    - total_tokens のみ非ゼロ (51,390) + 公式 rate_limits テレメトリ (primary=24%, secondary=55%)
    let codex_rollout = codex_day.join("rollout-2026-12-17T12-00-00.jsonl");
    let codex_lines = [
        r#"{"type":"session_meta","payload":{"id":"codex-local-1","model":"gpt-5.4"}}"#.to_owned(),
        format!(
            r#"{{"type":"event_msg","timestamp":"{recent_ts}","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":51390}}}},"rate_limits":{{"primary":{{"used_percent":24.0,"window_minutes":300,"resets_at":{future_5h_sec}}},"secondary":{{"used_percent":55.0,"window_minutes":10080,"resets_at":{future_7d_sec}}}}}}}}}"#
        ),
    ];
    std::fs::write(&codex_rollout, codex_lines.join("\n")).expect("write codex rollout");

    // 3. デーモン起動（acp:codex は unavailable でもログと公式テレメトリで可視になることを確認）
    let secret_store = Arc::new(InMemorySecretStore::new());
    let options = DaemonOptions {
        secret_store: Some(secret_store),
        ..DaemonOptions::default()
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path().join("daemon-data"),
        heartbeat_interval: Duration::from_secs(30),
    };
    let drivers: Vec<Arc<dyn AgentDriver>> = vec![
        Arc::new(UsageReportingStubDriver {
            driver_id: "claude-cli".to_owned(),
            display_name: "Claude".to_owned(),
            available: true,
            ext_session_id: "nexum-dup-uuid".to_owned(),
            report_usage: true,
        }),
        Arc::new(UsageReportingStubDriver {
            driver_id: "acp:codex".to_owned(),
            display_name: "Codex".to_owned(),
            available: false,
            ext_session_id: "unused-codex".to_owned(),
            report_usage: true,
        }),
        Arc::new(UsageReportingStubDriver {
            driver_id: "acp:gemini".to_owned(),
            display_name: "Gemini".to_owned(),
            available: true,
            ext_session_id: "unused-gemini".to_owned(),
            report_usage: true,
        }),
    ];
    let daemon = start_daemon_with_options(config, drivers, options)
        .await
        .expect("start daemon");
    let http_url = format!("http://{}", daemon.addr);
    let client = reqwest::Client::new();

    // 4. home_dir 上書きを設定（ローカル個人ディレクトリと完全隔離）＆ agy は無効化
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "claude-cli",
            "usage_access_enabled": true,
            "home_dir": claude_home.to_string_lossy().to_string(),
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "usage_access_enabled": true,
            "home_dir": codex_home.to_string_lossy().to_string(),
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:agy",
            "enabled": false,
            "usage_access_enabled": false,
        }),
    )
    .await;

    // 5. Nexum 内で claude-cli セッション（external_session_id = "nexum-dup-uuid"）を 1 ターン実行
    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        "workspace.create",
        json!({ "root_path": ws_dir.to_string_lossy().to_string(), "name": "demo" }),
    )
    .await;
    let sess: SessionSummary = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "claude-cli",
            "title": "Claude Nexum Session",
        }),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        "session.send_turn",
        json!({ "session_id": sess.session_id, "prompt": "hello" }),
    )
    .await;

    // ターン完了待機
    for _ in 0..50 {
        let list: SessionListResult = rpc_ok(
            &client,
            &http_url,
            &daemon.token,
            "session.list",
            json!({ "workspace_id": ws.workspace_id }),
        )
        .await;
        if list
            .sessions
            .iter()
            .find(|s| s.session_id == sess.session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 6. グローバル usage.summary を検証
    let summary: UsageSummaryResult = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::USAGE_SUMMARY,
        json!({ "period": "7d" }),
    )
    .await;

    // Claude 合計: Nexum DB (1,000 in + 200 out = 1,200) + 外部のみ (500 in + 300 out + 200 cr = 1,000) = 2,200
    // （"nexum-dup-uuid" の 9999+8888 は二重計上防止で除外されること！）
    let claude_5h = summary
        .quota_windows
        .iter()
        .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
        .expect("claude-cli 5h window");
    assert_eq!(claude_5h.used_value, 2_200);
    assert_eq!(
        claude_5h.measure_kind,
        QuotaWindowMeasureKind::ObservedWindowOnly
    );
    assert_eq!(claude_5h.used_percent, None);
    assert!(claude_5h.resets_at_ms.is_some());

    // Codex はドライバーが unavailable でもローカル rollout ログ & 公式テレメトリで表示される
    let codex_5h = summary
        .quota_windows
        .iter()
        .find(|w| w.provider_id == "acp:codex" && w.window_id == "5h")
        .expect("acp:codex 5h window");
    assert_eq!(codex_5h.used_value, 51_390);
    assert_eq!(codex_5h.measure_kind, QuotaWindowMeasureKind::ExactLimit);
    assert_eq!(
        codex_5h.source_kind,
        Some(QuotaWindowSourceKind::OfficialTelemetry)
    );
    assert!((codex_5h.used_percent.expect("codex 5h %") - 24.0).abs() < 1e-6);

    let codex_weekly = summary
        .quota_windows
        .iter()
        .find(|w| w.provider_id == "acp:codex" && w.window_id == "weekly")
        .expect("acp:codex weekly window");
    assert!((codex_weekly.used_percent.expect("codex 7d %") - 55.0).abs() < 1e-6);

    // 消費 0 の ObservedWindowOnly ドライバー（acp:gemini）は resets_at_ms == None になる
    let gemini_5h = summary
        .quota_windows
        .iter()
        .find(|w| w.provider_id == "acp:gemini" && w.window_id == "5h")
        .expect("acp:gemini 5h window");
    assert_eq!(gemini_5h.used_value, 0);
    assert_eq!(gemini_5h.resets_at_ms, None);

    // グローバルスコープでは window_totals / by_provider にも外部ログが統合される
    assert!(
        summary
            .by_provider
            .iter()
            .any(|p| p.provider_id == "acp:codex" && p.processed_tokens == 51_390)
    );
    assert!(
        summary
            .by_provider
            .iter()
            .any(|p| p.provider_id == "claude-cli" && p.processed_tokens == 2_200)
    );
    assert_eq!(summary.window_totals.processed_tokens, 53_590);

    // 6b. workspace_id 指定時も summary.workspace は Nexum DB ワークスペース分のみへ完全隔離しつつ、
    //     summary.global / window_totals / by_provider には外部 CLI テレメトリが引き続き統合されること
    let ws_summary: UsageSummaryResult = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::USAGE_SUMMARY,
        json!({ "period": "7d", "workspace_id": ws.workspace_id }),
    )
    .await;

    let ws_usage = ws_summary
        .workspace
        .as_ref()
        .expect("workspace summary must be present");
    assert_eq!(ws_usage.all_time.input_tokens, 1_000);
    assert_eq!(ws_usage.all_time.output_tokens, 200);
    assert_eq!(ws_usage.all_time.cached_input_tokens, 0);
    assert_eq!(ws_usage.all_time.cache_creation_input_tokens, 0);
    assert_eq!(ws_summary.top_sessions.len(), 1);
    assert_eq!(ws_summary.top_sessions[0].session_id, sess.session_id);

    // global / window_totals / by_provider は workspace_id 指定時でも外部 CLI 分を保持する
    assert_eq!(
        ws_summary.global.all_time.input_tokens,
        1_000 + 500 + 51_390
    );
    assert_eq!(ws_summary.global.all_time.output_tokens, 200 + 300);
    assert_eq!(ws_summary.global.all_time.cached_input_tokens, 200);
    assert_eq!(ws_summary.window_totals.processed_tokens, 53_590);
    assert!(
        ws_summary
            .by_provider
            .iter()
            .any(|p| p.provider_id == "acp:codex" && p.processed_tokens == 51_390)
    );
    assert!(
        ws_summary
            .by_provider
            .iter()
            .any(|p| p.provider_id == "claude-cli" && p.processed_tokens == 2_200)
    );

    // 7. usage_access_enabled = false でローカルログ読み取りが完全停止すること
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "claude-cli",
            "usage_access_enabled": false,
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "usage_access_enabled": false,
        }),
    )
    .await;

    let disabled_summary: UsageSummaryResult = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::USAGE_SUMMARY,
        json!({ "period": "7d" }),
    )
    .await;

    // Claude は Nexum DB 分 (1,200) のみとなり、外部ログ分 (1,000) は消える
    let claude_5h_after = disabled_summary
        .quota_windows
        .iter()
        .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
        .expect("claude-cli 5h after disable");
    assert_eq!(claude_5h_after.used_value, 1_200);

    // Codex は unavailable かつ usage_access_enabled=false なので quota_windows から消える
    assert!(
        disabled_summary
            .quota_windows
            .iter()
            .all(|w| w.provider_id != "acp:codex"),
        "codex must not appear when unavailable and usage_access_enabled=false"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("shutdown daemon");
}

#[tokio::test]
async fn zero_usage_turn_session_does_not_suppress_local_cli_fallback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).expect("create workspace");

    let claude_home = tmp.path().join("claude-home");
    let claude_proj = claude_home.join("projects").join("zero-usage-proj");
    std::fs::create_dir_all(&claude_proj).expect("create claude projects dir");

    let now_ms = unix_time_ms();
    let recent_ts = format_rfc3339_utc(now_ms.saturating_sub(30_000));
    let ext_id = "claude-zero-usage-turn-uuid";

    // ローカル JSONL に実トークンが存在する外部セッション
    std::fs::write(
        claude_proj.join(format!("{ext_id}.jsonl")),
        format!(
            r#"{{"type":"assistant","sessionId":"{ext_id}","timestamp":"{recent_ts}","message":{{"id":"msg_zero_fb","model":"claude-sonnet-4-5","usage":{{"input_tokens":400,"output_tokens":150}}}}}}"#
        ),
    )
    .expect("write claude fallback jsonl");

    let secret_store = Arc::new(InMemorySecretStore::new());
    let options = DaemonOptions {
        secret_store: Some(secret_store),
        ..DaemonOptions::default()
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path().join("daemon-data"),
        heartbeat_interval: Duration::from_secs(30),
    };
    let drivers: Vec<Arc<dyn AgentDriver>> = vec![Arc::new(UsageReportingStubDriver {
        driver_id: "claude-cli".to_owned(),
        display_name: "Claude".to_owned(),
        available: true,
        ext_session_id: ext_id.to_owned(),
        report_usage: false,
    })];
    let daemon = start_daemon_with_options(config, drivers, options)
        .await
        .expect("start daemon");
    let http_url = format!("http://{}", daemon.addr);
    let client = reqwest::Client::new();

    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "claude-cli",
            "usage_access_enabled": true,
            "home_dir": claude_home.to_string_lossy().to_string(),
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "usage_access_enabled": false,
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:agy",
            "enabled": false,
            "usage_access_enabled": false,
        }),
    )
    .await;

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        "workspace.create",
        json!({ "root_path": ws_dir.to_string_lossy().to_string(), "name": "zero-usage" }),
    )
    .await;
    let sess: SessionSummary = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "claude-cli",
            "title": "Zero Usage Turn Session",
        }),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        "session.send_turn",
        json!({ "session_id": sess.session_id, "prompt": "hello without usage event" }),
    )
    .await;

    for _ in 0..50 {
        let list: SessionListResult = rpc_ok(
            &client,
            &http_url,
            &daemon.token,
            "session.list",
            json!({ "workspace_id": ws.workspace_id }),
        )
        .await;
        if list
            .sessions
            .iter()
            .find(|s| s.session_id == sess.session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let summary: UsageSummaryResult = rpc_ok(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::USAGE_SUMMARY,
        json!({ "period": "7d" }),
    )
    .await;

    // Nexum 側で turn_count > 0 でも UsageReported が 0 件なら、ローカル JSONL フォールバック (400+150=550) が抑止されないこと
    let claude_5h = summary
        .quota_windows
        .iter()
        .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
        .expect("claude-cli 5h window");
    assert_eq!(claude_5h.used_value, 550);
    assert_eq!(summary.window_totals.processed_tokens, 550);

    daemon.request_shutdown();
    daemon.wait().await.expect("shutdown daemon");
}

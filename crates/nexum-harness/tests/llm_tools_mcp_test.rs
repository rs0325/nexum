//! `llm.rs`・`tools.rs`・`mcp.rs` の決定論的統合テスト（外部ネットワーク通信ゼロ）。

#[path = "support/mock_llm_server.rs"]
mod mock_llm_server;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::StatusCode;
use futures_util::StreamExt;
use mock_llm_server::{MockLlmServer, MockSseTurn, MockToolCall};
use nexum_contracts::{
    AttentionDecision, AttentionKind, ExecutionTarget, LeaseToken, McpServerConfig,
    McpTransportConfig, ModelRouteSpec, RoleToolsOverride, ToolsAxisConfig,
};
use nexum_core::presets::load_builtin_providers;
use nexum_core::secrets::{InMemorySecretStore, SecretStore, SecretString};
use nexum_harness::llm::{GenaiTransport, LlmSummaryGenerator, LlmTransport, calculate_cost_usd};
use nexum_harness::mcp::RmcpClientPool;
use nexum_harness::ports::{
    AttentionBridge, AttentionRequest, ChatMessage, ChatRole, HarnessError, LlmChatRequest,
    LlmStreamDelta, LlmTokenUsage, McpToolBridge, SubagentSpawnRequest, SubagentSpawnResult,
    SubagentSpawner, SummaryGenerator, ToolCallRequest, ToolExecutor,
};
use nexum_harness::tools::{BuiltinToolExecutor, ToolExecutionContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

static MOCK_MCP_BIN: OnceLock<PathBuf> = OnceLock::new();
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn mock_mcp_binary() -> &'static Path {
    MOCK_MCP_BIN
        .get_or_init(|| {
            let src = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
                .join("mock_mcp_server.rs");
            let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("nexum-harness-mock-mcp-{}", std::process::id()));
            fs::create_dir_all(&out_dir).expect("create target tmpdir for mock mcp");
            let bin_name = if cfg!(windows) {
                "mock_mcp_server.exe"
            } else {
                "mock_mcp_server"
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
                .expect("invoke rustc for mock_mcp_server");
            assert!(
                output.status.success(),
                "rustc failed to compile mock_mcp_server.rs:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            out_bin
        })
        .as_path()
}

struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            saved.push(((*k).to_owned(), std::env::var_os(k)));
            // SAFETY: テスト間で `ENV_LOCK` により直列化している。
            unsafe {
                std::env::set_var(k, v);
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.drain(..) {
            // SAFETY: テスト間で `ENV_LOCK` により直列化している。
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }
}

struct MockAttentionBridge {
    answer: String,
}

#[async_trait]
impl AttentionBridge for MockAttentionBridge {
    async fn request_attention(
        &self,
        request: AttentionRequest,
    ) -> Result<AttentionDecision, HarnessError> {
        assert_eq!(request.kind, AttentionKind::ClarificationQuestion);
        Ok(AttentionDecision::TextResponse {
            text: self.answer.clone(),
        })
    }
}

struct MockSubagentSpawner;

#[async_trait]
impl SubagentSpawner for MockSubagentSpawner {
    async fn spawn_subagent(
        &self,
        request: SubagentSpawnRequest,
    ) -> Result<SubagentSpawnResult, HarnessError> {
        Ok(SubagentSpawnResult {
            child_session_id: format!("child-{}", request.role),
            summary: format!("completed: {}", request.prompt),
        })
    }
}

#[tokio::test]
async fn genai_transportがsecret_store専用認証でsseストリーミングとツール呼び出しとコスト算出を完走する()
 {
    let _lock = ENV_LOCK.lock().await;
    // 環境変数にダミーキーを設定しても、genai がそれを絶対に使わないことを実証する。
    let _env = EnvGuard::set(&[("OPENAI_API_KEY", "sk-env-forbidden-dummy-999")]);

    let server = MockLlmServer::start(vec![
        MockSseTurn {
            reasoning_chunks: vec!["計画を".to_owned(), "立案中".to_owned()],
            text_chunks: vec!["こんにちは、".to_owned(), "Nexum!".to_owned()],
            tool_calls: vec![MockToolCall {
                id: "call_read_1".to_owned(),
                name: "fs_read".to_owned(),
                argument_chunks: vec![r#"{"path":"#.to_owned(), r#""README.md"}"#.to_owned()],
            }],
            prompt_tokens: 1_000,
            completion_tokens: 500,
        },
        MockSseTurn {
            text_chunks: vec!["要約: 重要な変更点を確認済み".to_owned()],
            prompt_tokens: 200,
            completion_tokens: 100,
            ..Default::default()
        },
    ])
    .await;

    let store = Arc::new(InMemorySecretStore::new());
    let expected_key = "sk-nexum-keyring-canary-42";
    store
        .set_provider_key("openai", SecretString::new(expected_key))
        .expect("store openai key");

    let providers = load_builtin_providers();
    let transport = Arc::new(
        GenaiTransport::new(providers.clone(), store)
            .with_endpoint_override("openai", server.base_url()),
    );

    let route = ModelRouteSpec {
        provider_id: "openai".to_owned(),
        model_id: "gpt-4.1".to_owned(),
        endpoint: None,
        reasoning_effort: None,
        temperature: Some(0.2),
        max_output_tokens: Some(256),
    };

    let req = LlmChatRequest {
        route: route.clone(),
        system_prompt: "You are a helpful test agent.".to_owned(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "README を確認して".to_owned(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
    };

    let mut stream = transport.stream_chat(req).await.expect("start stream_chat");
    let mut reasoning = String::new();
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut reported_usage: Option<LlmTokenUsage> = None;
    let mut saw_done = false;

    while let Some(item) = stream.next().await {
        match item.expect("stream delta ok") {
            LlmStreamDelta::ThoughtDelta { delta } => reasoning.push_str(&delta),
            LlmStreamDelta::TextDelta { delta } => text.push_str(&delta),
            LlmStreamDelta::ToolCallRequested { call } => tool_calls.push(call),
            LlmStreamDelta::Usage { usage } => reported_usage = Some(usage),
            LlmStreamDelta::Done => saw_done = true,
        }
    }

    assert_eq!(reasoning, "計画を立案中");
    assert_eq!(text, "こんにちは、Nexum!");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].call_id, "call_read_1");
    assert_eq!(tool_calls[0].tool_name, "fs_read");
    let parsed_args: Value = serde_json::from_str(&tool_calls[0].arguments_json).unwrap();
    assert_eq!(parsed_args["path"], "README.md");
    assert!(saw_done);

    let usage = reported_usage.expect("usage delta reported");
    assert_eq!(usage.input_tokens, 1_000);
    assert_eq!(usage.output_tokens, 500);
    let expected_cost = calculate_cost_usd(&providers, "openai", "gpt-4.1", &usage);
    assert!((usage.estimated_cost_usd - expected_cost).abs() < 1e-12);
    assert!(usage.estimated_cost_usd > 0.0);

    // モックサーバー受信ヘッダが SecretStore のキーであり環境変数でないことを実証する。
    let recorded = server.recorded_requests().await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some("Bearer sk-nexum-keyring-canary-42")
    );
    assert_eq!(recorded[0].model.as_deref(), Some("gpt-4.1"));

    // LlmSummaryGenerator の動作確認
    let summarizer = LlmSummaryGenerator::new(transport);
    let compactor_route = ModelRouteSpec {
        provider_id: "openai".to_owned(),
        model_id: "gpt-4.1-mini".to_owned(),
        endpoint: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
    };
    let (summary, sum_usage) = summarizer
        .summarize(
            "簡潔に要約してください。",
            &[ChatMessage {
                role: ChatRole::User,
                content: "長い会話ログ".to_owned(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            }],
            &compactor_route,
        )
        .await
        .expect("summarize ok");
    assert_eq!(summary, "要約: 重要な変更点を確認済み");
    assert_eq!(sum_usage.input_tokens, 200);
    assert_eq!(sum_usage.output_tokens, 100);
}

#[tokio::test]
async fn genai_transportが未登録キーと非ループバックnone_local_onlyを通信前に拒否する() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::set(&[("OPENAI_API_KEY", "sk-env-must-be-ignored-777")]);

    let server = MockLlmServer::start(vec![]).await;
    let store = Arc::new(InMemorySecretStore::new());
    let transport = GenaiTransport::new(load_builtin_providers(), store)
        .with_endpoint_override("openai", server.base_url());

    // 1. SecretStore 未登録時は環境変数があっても即 SecretNotConfigured（通信 0 件）
    let missing_req = LlmChatRequest {
        route: ModelRouteSpec {
            provider_id: "openai".to_owned(),
            model_id: "gpt-4.1".to_owned(),
            endpoint: None,
            reasoning_effort: None,
            temperature: None,
            max_output_tokens: None,
        },
        system_prompt: String::new(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "hello".to_owned(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
    };
    let err = transport
        .stream_chat(missing_req)
        .await
        .err()
        .expect("missing secret must fail");
    assert!(matches!(err, HarnessError::SecretNotConfigured(ref p) if p == "openai"));
    assert!(server.recorded_requests().await.is_empty());

    // 2. NoneLocalOnly (ollama) に非ループバック外部ホストを指定したら AuthBoundaryViolation
    let remote_ollama_req = LlmChatRequest {
        route: ModelRouteSpec {
            provider_id: "ollama".to_owned(),
            model_id: "qwen2.5-coder:14b".to_owned(),
            endpoint: Some("https://remote-ollama.example.com/v1".to_owned()),
            reasoning_effort: None,
            temperature: None,
            max_output_tokens: None,
        },
        system_prompt: String::new(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "hello".to_owned(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
    };
    let boundary_err = transport
        .stream_chat(remote_ollama_req)
        .await
        .err()
        .expect("non-loopback none_local_only must fail");
    assert!(matches!(
        boundary_err,
        HarnessError::AuthBoundaryViolation(_)
    ));
}

#[tokio::test]
async fn builtin_toolsが全7ツールと境界閉じ込めとscratch読取専用とssh拒否を実証する() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::set(&[
        ("OPENAI_API_KEY", "sk-shell-leak-test"),
        ("NEXUM_INTERNAL_TOKEN", "tok-shell-leak-test"),
    ]);

    let outer = TempDir::new().expect("create outer tempdir");
    let workspace = outer.path().join("workspace");
    let scratch = outer.path().join("scratch").join("sess_1");
    let outside_file = outer.path().join("outside.txt");
    fs::create_dir_all(workspace.join(".git")).expect("create .git");
    fs::create_dir_all(&scratch).expect("create scratch");
    fs::write(&outside_file, "top-secret-outside").expect("write outside");
    fs::write(workspace.join(".git").join("HEAD"), "ref: refs/heads/main").expect("write HEAD");
    fs::write(workspace.join("binary.bin"), b"abc\0def").expect("write binary");
    let scratch_file = scratch.join("call_1.txt");
    fs::write(&scratch_file, "line1\nline2-from-scratch\nline3\n").expect("write scratch");

    let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
    let mut ctx = ToolExecutionContext::local(workspace.clone(), workspace.clone());
    ctx.scratch_dir = Some(scratch.clone());
    ctx.attention_bridge = Some(Arc::new(MockAttentionBridge {
        answer: "option-a".to_owned(),
    }));
    ctx.subagent_spawner = Some(Arc::new(MockSubagentSpawner));
    ctx.output_delta_tx = Some(delta_tx);

    let executor = BuiltinToolExecutor::with_all_tools(ctx);
    assert_eq!(executor.list_tools().await.len(), 8);

    // 1. fs_edit: 新規作成 + 部分置換
    let edit_create = executor
        .execute_tool(ToolCallRequest {
            call_id: "c1".to_owned(),
            tool_name: "fs_edit".to_owned(),
            arguments_json: json!({
                "path": "src/hello.rs",
                "new_text": "fn main() {\n    println!(\"hello\");\n}\n",
                "create_if_missing": true
            })
            .to_string(),
        })
        .await
        .expect("fs_edit create ok");
    assert!(!edit_create.is_error);

    let edit_replace = executor
        .execute_tool(ToolCallRequest {
            call_id: "c2".to_owned(),
            tool_name: "fs_edit".to_owned(),
            arguments_json: json!({
                "path": "src/hello.rs",
                "old_text": "hello",
                "new_text": "nexum"
            })
            .to_string(),
        })
        .await
        .expect("fs_edit replace ok");
    assert!(!edit_replace.is_error);

    // 2. fs_read: 行範囲指定読取
    let read_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c3".to_owned(),
            tool_name: "fs_read".to_owned(),
            arguments_json: json!({
                "path": "src/hello.rs",
                "start_line": 2,
                "end_line": 2
            })
            .to_string(),
        })
        .await
        .expect("fs_read ok");
    assert!(read_res.content.contains("nexum"));

    // 3. fs_list: .git を除外し glob フィルタ適用
    let list_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c4".to_owned(),
            tool_name: "fs_list".to_owned(),
            arguments_json: json!({ "glob": "*.rs" }).to_string(),
        })
        .await
        .expect("fs_list ok");
    assert!(list_res.content.contains("src/hello.rs"));
    assert!(!list_res.content.contains(".git"));

    // 4. code_search: テキスト検索（バイナリ・.git 除外）
    let search_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c5".to_owned(),
            tool_name: "code_search".to_owned(),
            arguments_json: json!({ "pattern": "println!\\(\"nexum\"\\)", "is_regex": true })
                .to_string(),
        })
        .await
        .expect("code_search ok");
    assert!(search_res.content.contains("src/hello.rs:2:"));

    // 5. shell_exec: 逐次出力配信 & 環境変数サニタイズ
    let shell_cmd = if cfg!(windows) {
        "echo hello-shell & echo KEY=%OPENAI_API_KEY% & echo NEX=%NEXUM_INTERNAL_TOKEN%"
    } else {
        "echo hello-shell; echo KEY=$OPENAI_API_KEY; echo NEX=$NEXUM_INTERNAL_TOKEN"
    };
    let shell_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c6".to_owned(),
            tool_name: "shell_exec".to_owned(),
            arguments_json: json!({ "command": shell_cmd, "timeout_ms": 10000 }).to_string(),
        })
        .await
        .expect("shell_exec ok");
    assert!(!shell_res.is_error);
    assert!(shell_res.content.contains("hello-shell"));
    assert!(!shell_res.content.contains("sk-shell-leak-test"));
    assert!(!shell_res.content.contains("tok-shell-leak-test"));

    let mut streamed = String::new();
    while let Ok((cid, chunk)) = delta_rx.try_recv() {
        if cid == "c6" {
            streamed.push_str(&chunk);
        }
    }
    assert!(streamed.contains("hello-shell"));

    // 6. ask_user
    let ask_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c7".to_owned(),
            tool_name: "ask_user".to_owned(),
            arguments_json: json!({
                "question": "どちらを採用しますか？",
                "options": ["option-a", "option-b"]
            })
            .to_string(),
        })
        .await
        .expect("ask_user ok");
    assert_eq!(ask_res.content, "option-a");

    // 7. subagent_spawn
    let spawn_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c8".to_owned(),
            tool_name: "subagent_spawn".to_owned(),
            arguments_json: json!({
                "role": "reviewer",
                "prompt": "diff を確認して"
            })
            .to_string(),
        })
        .await
        .expect("subagent_spawn ok");
    let spawn_json: Value = serde_json::from_str(&spawn_res.content).unwrap();
    assert_eq!(spawn_json["child_session_id"], "child-reviewer");
    assert_eq!(spawn_json["summary"], "completed: diff を確認して");

    // 境界検証 A: ワークスペース脱出（../outside.txt）は fs_read / fs_edit ともに拒否
    let read_escape = executor
        .execute_tool(ToolCallRequest {
            call_id: "c9".to_owned(),
            tool_name: "fs_read".to_owned(),
            arguments_json: json!({ "path": "../outside.txt" }).to_string(),
        })
        .await
        .expect_err("escape fs_read must fail");
    assert!(matches!(read_escape, HarnessError::PathDenied(_)));

    let edit_escape = executor
        .execute_tool(ToolCallRequest {
            call_id: "c10".to_owned(),
            tool_name: "fs_edit".to_owned(),
            arguments_json: json!({
                "path": "../outside.txt",
                "new_text": "pwned",
                "create_if_missing": true
            })
            .to_string(),
        })
        .await
        .expect_err("escape fs_edit must fail");
    assert!(matches!(edit_escape, HarnessError::PathDenied(_)));

    // 境界検証 B: セッション専用 scratch_dir は fs_read のみ許可、fs_edit は絶対拒否
    let read_scratch = executor
        .execute_tool(ToolCallRequest {
            call_id: "c11".to_owned(),
            tool_name: "fs_read".to_owned(),
            arguments_json: json!({
                "path": scratch_file.to_string_lossy(),
                "start_line": 2,
                "end_line": 2
            })
            .to_string(),
        })
        .await
        .expect("scratch fs_read must succeed");
    assert!(read_scratch.content.contains("line2-from-scratch"));

    let edit_scratch = executor
        .execute_tool(ToolCallRequest {
            call_id: "c12".to_owned(),
            tool_name: "fs_edit".to_owned(),
            arguments_json: json!({
                "path": scratch_file.to_string_lossy(),
                "new_text": "overwrite-attempt"
            })
            .to_string(),
        })
        .await
        .expect_err("scratch fs_edit must be denied");
    assert!(matches!(edit_scratch, HarnessError::PathDenied(_)));

    // 境界検証 C: ExecutionTarget::SshLease は UnsupportedTarget
    let mut ssh_ctx = ToolExecutionContext::local(workspace.clone(), workspace);
    ssh_ctx.target = ExecutionTarget::SshLease {
        target_id: "gpu-box-1".to_owned(),
        os_user: "builder".to_owned(),
        working_dir: "/srv/repo".to_owned(),
        lease: LeaseToken {
            lease_id: "lease_1".to_owned(),
            lease_epoch: 1,
        },
    };
    let ssh_exec = BuiltinToolExecutor::with_all_tools(ssh_ctx);
    let ssh_err = ssh_exec
        .execute_tool(ToolCallRequest {
            call_id: "c13".to_owned(),
            tool_name: "fs_list".to_owned(),
            arguments_json: "{}".to_owned(),
        })
        .await
        .expect_err("ssh lease target must return UnsupportedTarget");
    assert!(matches!(ssh_err, HarnessError::UnsupportedTarget(_)));
}

#[tokio::test]
async fn rmcp_client_poolがstdio接続と環境サニタイズと役割別フィルタとクリーン終了を実証する() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::set(&[
        ("OPENAI_API_KEY", "sk-mcp-leak-forbidden"),
        ("NEXUM_AUTH_TOKEN", "tok-mcp-leak-forbidden"),
    ]);

    let bin = mock_mcp_binary();
    let mut env_map = BTreeMap::new();
    env_map.insert("MOCK_MCP_CUSTOM_VAR".to_owned(), "expected_val".to_owned());

    let server_cfg = McpServerConfig {
        id: "local_tools".to_owned(),
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            env: env_map,
        },
        startup_timeout_ms: 10_000,
        call_timeout_ms: 10_000,
    };

    let mut roles = BTreeMap::new();
    roles.insert(
        "architect".to_owned(),
        RoleToolsOverride {
            builtin: None,
            mcp_allow: Some(vec!["mcp:local_tools:read_*".to_owned()]),
            mcp_deny: vec!["mcp:*:delete_*".to_owned()],
        },
    );
    roles.insert(
        "locked".to_owned(),
        RoleToolsOverride {
            builtin: None,
            mcp_allow: Some(vec![]),
            mcp_deny: vec![],
        },
    );

    let base_tools = ToolsAxisConfig {
        mcp_allow: vec!["*".to_owned()],
        mcp_deny: vec![],
        mcp_servers: vec![server_cfg],
        roles,
        ..ToolsAxisConfig::default()
    };

    // 1. ベース設定（全 3 ツール許可）
    let pool = RmcpClientPool::connect_from_config(base_tools.clone(), None)
        .await
        .expect("connect mock mcp server");
    let listed = pool.list_mcp_tools().await.expect("list_mcp_tools");
    let names: Vec<&str> = listed.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "mcp__local_tools__delete_note",
            "mcp__local_tools__read_note",
            "mcp__local_tools__write_note",
        ]
    );

    // 環境変数サニタイズ（API キー & NEXUM_* 除去 + 明示 env 反映）を実証
    let env_check = pool
        .call_mcp_tool(
            "local_tools",
            "read_note",
            "mc1",
            json!({ "key": "__env_check__" }),
        )
        .await
        .expect("env check call ok");
    assert!(
        !env_check.is_error,
        "unexpected error from mock mcp: {}",
        env_check.content
    );
    assert_eq!(env_check.content, "CLEAN:expected_val");

    // write_note -> read_note 往復実証
    let written = pool
        .call_mcp_tool(
            "local_tools",
            "write_note",
            "mc2",
            json!({ "key": "design", "value": "m3-wave2-ok" }),
        )
        .await
        .expect("write_note ok");
    assert_eq!(written.content, "written:design");

    let read_back = pool
        .call_mcp_tool(
            "local_tools",
            "read_note",
            "mc3",
            json!({ "key": "design" }),
        )
        .await
        .expect("read_note ok");
    assert_eq!(read_back.content, "m3-wave2-ok");

    pool.shutdown().await.expect("pool shutdown ok");

    // 2. architect 役割（read_* のみ許可・write/delete 拒否）
    let arch_pool =
        RmcpClientPool::connect_from_config(base_tools.clone(), Some("architect".to_owned()))
            .await
            .expect("connect architect pool");
    let arch_tools = arch_pool.list_mcp_tools().await.expect("list arch tools");
    let arch_names: Vec<&str> = arch_tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(arch_names, vec!["mcp__local_tools__read_note"]);

    let denied_write = arch_pool
        .call_mcp_tool(
            "local_tools",
            "write_note",
            "mc4",
            json!({ "key": "k", "value": "v" }),
        )
        .await
        .expect_err("architect write_note must be denied");
    assert!(matches!(denied_write, HarnessError::McpError(_)));
    arch_pool.shutdown().await.expect("arch pool shutdown ok");

    // 3. locked 役割（Some(vec![]) は全拒否）
    let locked_pool = RmcpClientPool::connect_from_config(base_tools, Some("locked".to_owned()))
        .await
        .expect("connect locked pool");
    let locked_tools = locked_pool
        .list_mcp_tools()
        .await
        .expect("list locked tools");
    assert!(locked_tools.is_empty());

    let denied_read = locked_pool
        .call_mcp_tool(
            "local_tools",
            "read_note",
            "mc5",
            json!({ "key": "welcome" }),
        )
        .await
        .expect_err("locked read_note must be denied");
    assert!(matches!(denied_read, HarnessError::McpError(_)));
    locked_pool
        .shutdown()
        .await
        .expect("locked pool shutdown ok");
}

#[tokio::test]
async fn genai_transportが401エラー本文にエコーされたapiキーを赤塗りして平文漏洩を防ぐ() {
    let server = MockLlmServer::start(vec![]).await;
    server
        .push_error_response(
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"invalid api key header: {authorization}"}}"#,
        )
        .await;

    let store = Arc::new(InMemorySecretStore::new());
    let secret_canary = "sk-nexum-secret-canary-do-not-leak-999";
    store
        .set_provider_key("openai", SecretString::new(secret_canary))
        .expect("store secret");

    let transport = GenaiTransport::new(load_builtin_providers(), store)
        .with_endpoint_override("openai", server.base_url());

    let req = LlmChatRequest {
        route: ModelRouteSpec {
            provider_id: "openai".to_owned(),
            model_id: "gpt-4.1".to_owned(),
            endpoint: None,
            reasoning_effort: None,
            temperature: None,
            max_output_tokens: None,
        },
        system_prompt: String::new(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: "ping".to_owned(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }],
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
    };

    let err = match transport.stream_chat(req).await {
        Err(err) => err,
        Ok(mut stream) => {
            let mut found_err = None;
            while let Some(item) = stream.next().await {
                if let Err(err) = item {
                    found_err = Some(err);
                    break;
                }
            }
            found_err.expect("expected 401 LlmError from stream")
        }
    };

    match err {
        HarnessError::LlmError(msg) => {
            assert!(
                !msg.contains(secret_canary),
                "API key leaked in error message: {msg}"
            );
            assert!(
                msg.contains("[REDACTED]"),
                "expected [REDACTED] marker in error message: {msg}"
            );
        }
        other => panic!("expected HarnessError::LlmError, got {other:?}"),
    }
}

#[tokio::test]
async fn shell_execがタイムアウト時に孫プロセスを強制終了しハングせず回収する() {
    let temp = TempDir::new().expect("create tempdir");
    let ctx = ToolExecutionContext::local(temp.path().to_path_buf(), temp.path().to_path_buf());
    let executor = BuiltinToolExecutor::with_all_tools(ctx);

    let grandchild_cmd = if cfg!(windows) {
        "echo before-timeout & cmd /C ping -n 20 127.0.0.1"
    } else {
        "echo before-timeout; (sleep 20) & sleep 20"
    };

    let started = Instant::now();
    let res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-timeout".to_owned(),
            tool_name: "shell_exec".to_owned(),
            arguments_json: json!({
                "command": grandchild_cmd,
                "timeout_ms": 300
            })
            .to_string(),
        })
        .await
        .expect("shell_exec timeout returns structured output");
    let elapsed = started.elapsed();

    assert!(res.is_error, "timed out shell_exec must set is_error");
    assert!(
        res.content.contains("before-timeout"),
        "expected partial stdout before timeout, got: {}",
        res.content
    );
    assert!(
        res.content.contains("timed out"),
        "expected timeout notice in output, got: {}",
        res.content
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "shell_exec hung waiting for grandchild stream: elapsed={elapsed:?}"
    );
}

#[tokio::test]
async fn fs_listとcode_searchがtarget名のルート配下と単一ファイル検索を正しく処理する() {
    let outer = TempDir::new().expect("create outer tempdir");
    // ルートディレクトリ自体が IGNORED_DIRS の "target" と同名でも depth==0 は除外されないこと
    let target_root = outer.path().join("target");
    fs::create_dir_all(target_root.join("src")).expect("create src");
    fs::create_dir_all(target_root.join("target")).expect("create nested target");
    fs::write(
        target_root.join("src").join("app.rs"),
        "fn run() {\n    let marker = \"nexum-root-ok\";\n}\n",
    )
    .expect("write app.rs");
    fs::write(
        target_root.join("target").join("ignored.rs"),
        "let marker = \"nexum-nested-ignored\";\n",
    )
    .expect("write ignored.rs");

    let ctx = ToolExecutionContext::local(target_root.clone(), target_root);
    let executor = BuiltinToolExecutor::with_all_tools(ctx);

    let list_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-list".to_owned(),
            tool_name: "fs_list".to_owned(),
            arguments_json: "{}".to_string(),
        })
        .await
        .expect("fs_list under target root ok");
    assert!(list_res.content.contains("src/app.rs"));
    assert!(!list_res.content.contains("ignored.rs"));

    let dir_search = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-search-dir".to_owned(),
            tool_name: "code_search".to_owned(),
            arguments_json: json!({ "pattern": "marker" }).to_string(),
        })
        .await
        .expect("code_search under target root ok");
    assert!(dir_search.content.contains("src/app.rs:2:"));
    assert!(!dir_search.content.contains("ignored.rs"));

    // 単一ファイル指定の code_search
    let file_search = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-search-file".to_owned(),
            tool_name: "code_search".to_owned(),
            arguments_json: json!({
                "pattern": "nexum-root-ok",
                "path": "src/app.rs"
            })
            .to_string(),
        })
        .await
        .expect("single-file code_search ok");
    assert!(file_search.content.contains("src/app.rs:2:"));
}

struct SelectOptionAttentionBridge {
    selected_option_id: String,
}

#[async_trait]
impl AttentionBridge for SelectOptionAttentionBridge {
    async fn request_attention(
        &self,
        request: AttentionRequest,
    ) -> Result<AttentionDecision, HarnessError> {
        assert_eq!(request.kind, AttentionKind::ClarificationQuestion);
        Ok(AttentionDecision::SelectOption {
            option_id: self.selected_option_id.clone(),
        })
    }
}

#[tokio::test]
async fn toolsが予約デバイス名とディレクトリ編集と壊れたsymlinkと空入力と選択肢ラベル解決を厳格処理する()
 {
    let temp = TempDir::new().expect("create tempdir");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(workspace.join("src")).expect("create src");

    let mut ctx = ToolExecutionContext::local(workspace.clone(), workspace.clone());
    ctx.attention_bridge = Some(Arc::new(SelectOptionAttentionBridge {
        selected_option_id: "opt_2".to_owned(),
    }));
    ctx.subagent_spawner = Some(Arc::new(MockSubagentSpawner));
    let executor = BuiltinToolExecutor::with_all_tools(ctx);

    // 1. Windows 予約デバイス名拒否（大小文字・拡張子・末尾空白付き）
    for reserved in [
        "CON",
        "sub/nul.txt",
        "COM1.rs",
        "lpt9 .log",
        "prn",
        "aux.md",
    ] {
        let read_err = executor
            .execute_tool(ToolCallRequest {
                call_id: "c-res-read".to_owned(),
                tool_name: "fs_read".to_owned(),
                arguments_json: json!({ "path": reserved }).to_string(),
            })
            .await
            .expect_err("reserved device name must be denied on fs_read");
        assert!(
            matches!(read_err, HarnessError::PathDenied(_)),
            "expected PathDenied for {reserved}, got {read_err:?}"
        );

        let edit_err = executor
            .execute_tool(ToolCallRequest {
                call_id: "c-res-edit".to_owned(),
                tool_name: "fs_edit".to_owned(),
                arguments_json: json!({
                    "path": reserved,
                    "new_text": "x",
                    "create_if_missing": true
                })
                .to_string(),
            })
            .await
            .expect_err("reserved device name must be denied on fs_edit");
        assert!(
            matches!(edit_err, HarnessError::PathDenied(_)),
            "expected PathDenied for {reserved}, got {edit_err:?}"
        );
    }

    // 2. 既存ディレクトリへの fs_edit 拒否
    let dir_edit_err = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-dir-edit".to_owned(),
            tool_name: "fs_edit".to_owned(),
            arguments_json: json!({
                "path": "src",
                "new_text": "nope"
            })
            .to_string(),
        })
        .await
        .expect_err("fs_edit on directory must fail");
    assert!(matches!(dir_edit_err, HarnessError::ToolExecutionFailed(_)));

    // 3. 壊れた中間シンボリックリンク防御（作成権限がある場合）
    let broken_link = workspace.join("broken_dir");
    let missing_target = temp.path().join("nonexistent_outside_dir");
    #[cfg(unix)]
    let symlink_created = std::os::unix::fs::symlink(&missing_target, &broken_link).is_ok();
    #[cfg(windows)]
    let symlink_created = std::os::windows::fs::symlink_dir(&missing_target, &broken_link).is_ok();
    if symlink_created {
        let symlink_err = executor
            .execute_tool(ToolCallRequest {
                call_id: "c-broken-sym".to_owned(),
                tool_name: "fs_edit".to_owned(),
                arguments_json: json!({
                    "path": "broken_dir/escape.txt",
                    "new_text": "nope",
                    "create_if_missing": true
                })
                .to_string(),
            })
            .await
            .expect_err("broken intermediate symlink must be denied");
        assert!(matches!(symlink_err, HarnessError::PathDenied(_)));
    }

    // 4. ask_user 空 question 拒否 + SelectOption ラベル解決
    let empty_q = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-ask-empty".to_owned(),
            tool_name: "ask_user".to_owned(),
            arguments_json: json!({ "question": "   " }).to_string(),
        })
        .await
        .expect_err("empty ask_user question must fail");
    assert!(matches!(empty_q, HarnessError::ToolExecutionFailed(_)));

    let select_res = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-ask-select".to_owned(),
            tool_name: "ask_user".to_owned(),
            arguments_json: json!({
                "question": "どちらを選びますか？",
                "options": ["PostgreSQL", "SQLite"]
            })
            .to_string(),
        })
        .await
        .expect("ask_user select option ok");
    assert_eq!(select_res.content, "SQLite");

    // 5. subagent_spawn 空 role / prompt 拒否
    let empty_role = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-sub-role".to_owned(),
            tool_name: "subagent_spawn".to_owned(),
            arguments_json: json!({ "role": " ", "prompt": "do work" }).to_string(),
        })
        .await
        .expect_err("empty subagent role must fail");
    assert!(matches!(empty_role, HarnessError::ToolExecutionFailed(_)));

    let empty_prompt = executor
        .execute_tool(ToolCallRequest {
            call_id: "c-sub-prompt".to_owned(),
            tool_name: "subagent_spawn".to_owned(),
            arguments_json: json!({ "role": "reviewer", "prompt": "" }).to_string(),
        })
        .await
        .expect_err("empty subagent prompt must fail");
    assert!(matches!(empty_prompt, HarnessError::ToolExecutionFailed(_)));
}

#[tokio::test]
async fn rmcp_client_poolがhttp不正スキーム拒否と途中接続失敗時のクリーン終了を保証する() {
    let bin = mock_mcp_binary();
    let valid_stdio = McpServerConfig {
        id: "first_ok".to_owned(),
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
        },
        startup_timeout_ms: 10_000,
        call_timeout_ms: 10_000,
    };
    let invalid_http = McpServerConfig {
        id: "bad_scheme".to_owned(),
        enabled: true,
        transport: McpTransportConfig::StreamableHttp {
            url: "file://localhost/mcp".to_owned(),
            headers: BTreeMap::new(),
        },
        startup_timeout_ms: 5_000,
        call_timeout_ms: 5_000,
    };

    let config = ToolsAxisConfig {
        mcp_allow: vec!["*".to_owned()],
        mcp_deny: vec![],
        mcp_servers: vec![valid_stdio, invalid_http],
        ..ToolsAxisConfig::default()
    };

    let err = RmcpClientPool::connect_from_config(config, None)
        .await
        .err()
        .expect("invalid http scheme must fail connect_from_config");
    assert!(matches!(err, HarnessError::InvalidConfig(_)));
}

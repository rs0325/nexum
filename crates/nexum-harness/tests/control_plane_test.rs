//! `nexum-harness` 制御プレーン（`config` / `prompt` / `context` / `policy` / `hooks` / `dag`）
//! の決定論的統合テスト。

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use nexum_contracts::{
    BudgetPolicyConfig, CompactionStrategy, CompactionTriggerKind, ContextAxisConfig,
    ExecutionTarget, HarnessSaveSource, HarnessScope, HookEventKind, HookSpec, ModelRouteSpec,
    PolicyAxisConfig, PolicyDecision, PolicyRule, PolicyTargetKind, PromptSectionKind,
    RolePromptOverride, StageWorktreePolicy, WorkflowAxisConfig, WorkflowRunStatus,
    WorkflowStageKind, WorkflowStageRunStatus, WorkflowStageSpec,
};
use nexum_core::presets::load_builtin_default_harness;
use nexum_harness::config::{
    HarnessRepository, validate_harness_config, validate_harness_name, workspace_config_dir_name,
    workspace_harnesses_dir,
};
use nexum_harness::context::{CompactionInput, ContextManager, ScratchOffloader};
use nexum_harness::dag::{
    BUILTIN_HARNESS_DRIVER_ID, DagPlan, DagScheduler, render_stage_prompt_template,
};
use nexum_harness::hooks::{
    StdioHookExecutor, StopCheckDecision, StopCheckLoopController, hook_spec_for_event,
};
use nexum_harness::policy::{
    BudgetLimitKind, BudgetTracker, PolicyEvaluationInput, PolicyEvaluator,
};
use nexum_harness::ports::{
    ChatMessage, ChatRole, HarnessError, HookAction, HookExecutor, HookInput, LlmTokenUsage,
    SummaryGenerator,
};
use nexum_harness::prompt::{
    PromptBuildInput, build_system_prompt, estimate_tokens, resolve_compactor_route,
    resolve_model_route,
};
use serde_json::json;
use tempfile::TempDir;

static MOCK_HOOKS_BIN: OnceLock<PathBuf> = OnceLock::new();
static ENV_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn mock_hooks_binary() -> &'static Path {
    MOCK_HOOKS_BIN
        .get_or_init(|| {
            let src = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
                .join("mock_harness_hooks.rs");
            let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("nexum-harness-mock-hooks-{}", std::process::id()));
            fs::create_dir_all(&out_dir).expect("create target tmpdir for mock hooks");
            let bin_name = if cfg!(windows) {
                "mock_harness_hooks.exe"
            } else {
                "mock_harness_hooks"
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
                .expect("failed to invoke rustc for mock_harness_hooks");
            assert!(
                output.status.success(),
                "rustc failed to compile mock_harness_hooks.rs:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            out_bin
        })
        .as_path()
}

fn msg(role: ChatRole, content: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: content.to_owned(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
    }
}

struct MockSummaryGenerator {
    captured_prompt: Arc<Mutex<Option<String>>>,
    captured_route: Arc<Mutex<Option<ModelRouteSpec>>>,
    captured_count: Arc<Mutex<usize>>,
}

impl MockSummaryGenerator {
    fn new() -> Self {
        Self {
            captured_prompt: Arc::new(Mutex::new(None)),
            captured_route: Arc::new(Mutex::new(None)),
            captured_count: Arc::new(Mutex::new(0)),
        }
    }
}

#[async_trait]
impl SummaryGenerator for MockSummaryGenerator {
    async fn summarize(
        &self,
        summary_prompt: &str,
        messages: &[ChatMessage],
        route: &ModelRouteSpec,
    ) -> Result<(String, LlmTokenUsage), HarnessError> {
        *self.captured_prompt.lock().expect("lock prompt") = Some(summary_prompt.to_owned());
        *self.captured_route.lock().expect("lock route") = Some(route.clone());
        *self.captured_count.lock().expect("lock count") = messages.len();
        Ok((
            format!("Structured summary of {} evicted messages.", messages.len()),
            LlmTokenUsage {
                input_tokens: 120,
                output_tokens: 30,
                estimated_cost_usd: 0.002,
            },
        ))
    }
}

// =========================================================================
// 1. config.rs: TOML 双方向変換・ワークスペース永続化・包括バリデーション
// =========================================================================

#[test]
fn ハーネスリポジトリがtoml双方向変換とvalidate_onlyとワークスペース上書き削除を正しく処理する() {
    let ws = TempDir::new().expect("temp workspace");
    let repo = HarnessRepository::new(Some(ws.path().to_path_buf()));

    // 初期一覧には組み込み default のみ
    let initial = repo.list().expect("list initial");
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].name, "default");
    assert_eq!(initial[0].scope, HarnessScope::Builtin);

    // validate_only: true はファイルを作成せず正規化 TOML と警告を返す
    let mut custom = load_builtin_default_harness();
    custom.name = "custom_dev".to_owned();
    custom.display_name = "Custom Dev".to_owned();

    let preview = repo
        .save(
            "custom_dev",
            &HarnessSaveSource::Config {
                config: Box::new(custom.clone()),
            },
            true,
        )
        .expect("validate_only save");
    assert_eq!(preview.config.name, "custom_dev");
    assert!(!preview.raw_toml.contains('\r'));
    assert!(
        !workspace_harnesses_dir(ws.path())
            .join("custom_dev.toml")
            .exists()
    );

    // RawToml から実保存し、再度読み込んで一致を確認
    let saved = repo
        .save(
            "custom_dev",
            &HarnessSaveSource::RawToml {
                raw_toml: preview.raw_toml.clone(),
            },
            false,
        )
        .expect("persist custom_dev");
    assert_eq!(saved.summary.scope, HarnessScope::Workspace);
    assert!(
        saved
            .summary
            .file_path
            .as_deref()
            .expect("relative path")
            .starts_with(&workspace_config_dir_name())
    );
    assert!(
        workspace_harnesses_dir(ws.path())
            .join("custom_dev.toml")
            .exists()
    );

    let loaded = repo.get("custom_dev").expect("get custom_dev");
    assert_eq!(loaded.config, custom);

    // 組み込み default をワークスペースで上書き
    let mut overridden = load_builtin_default_harness();
    overridden.display_name = "Workspace Default Override".to_owned();
    repo.save(
        "default",
        &HarnessSaveSource::Config {
            config: Box::new(overridden),
        },
        false,
    )
    .expect("override default");

    let list_after = repo.list().expect("list after override");
    let default_entry = list_after
        .iter()
        .find(|h| h.name == "default")
        .expect("default");
    assert_eq!(default_entry.scope, HarnessScope::Workspace);
    assert_eq!(default_entry.display_name, "Workspace Default Override");

    // 削除: ワークスペース定義は true、組み込みのみに戻った後は false
    assert!(repo.delete("default").expect("delete workspace default"));
    assert!(
        !repo
            .delete("default")
            .expect("delete builtin-only default returns false")
    );
    assert!(repo.delete("custom_dev").expect("delete custom_dev"));
}

#[test]
fn ハーネス検証が名前トラバーサル予約名と不正正規表現と認証境界違反を拒否する() {
    for bad_name in [
        "../escape",
        "a/b",
        "a\\b",
        "con",
        "nul",
        "com1",
        "lpt9",
        "BadUpper",
    ] {
        assert!(
            validate_harness_name(bad_name).is_err(),
            "should reject {bad_name}"
        );
    }

    // 不正 regex
    let mut cfg = load_builtin_default_harness();
    cfg.policy.rules.push(PolicyRule {
        tool: "shell_exec".to_owned(),
        target_kind: PolicyTargetKind::Local,
        path_glob: None,
        command_regex: Some("[unclosed".to_owned()),
        decision: PolicyDecision::Deny,
        reason: None,
    });
    assert!(matches!(
        validate_harness_config(&cfg, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    // 負値・NaN 予算
    let mut cfg_budget = load_builtin_default_harness();
    cfg_budget.policy.budget.max_cost_usd = Some(-1.0);
    assert!(matches!(
        validate_harness_config(&cfg_budget, None),
        Err(HarnessError::InvalidConfig(_))
    ));
    cfg_budget.policy.budget.max_cost_usd = Some(f64::NAN);
    assert!(matches!(
        validate_harness_config(&cfg_budget, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    // プロンプト参照パストラバーサル
    let mut cfg_path = load_builtin_default_harness();
    cfg_path.prompt.base_prompt_file = Some("../secret.md".to_owned());
    assert!(matches!(
        validate_harness_config(&cfg_path, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    // フック timeout_ms == 0
    let mut cfg_hook = load_builtin_default_harness();
    cfg_hook.hooks.pre_tool_use = Some(HookSpec {
        executable: "hooks/check".to_owned(),
        args: Vec::new(),
        timeout_ms: 0,
        max_output_bytes: 1024,
        fail_closed: true,
    });
    assert!(matches!(
        validate_harness_config(&cfg_hook, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    // 認証境界違反: 外部 PlanCli ドライバーへ harness_name や role を混在指定
    let mut cfg_auth = load_builtin_default_harness();
    cfg_auth.workflow = Some(WorkflowAxisConfig {
        id: "auth_mix".to_owned(),
        display_name: "Auth Mix".to_owned(),
        fail_fast: true,
        stages: vec![WorkflowStageSpec {
            id: "ext_stage".to_owned(),
            display_name: "External".to_owned(),
            kind: WorkflowStageKind::Agent,
            driver_id: Some("acp:codex".to_owned()),
            harness_name: Some("default".to_owned()),
            role: Some("implementer".to_owned()),
            depends_on: Vec::new(),
            worktree: StageWorktreePolicy::Shared,
            lease: None,
            prompt_template: None,
            gate_prompt: None,
        }],
    });
    assert!(matches!(
        validate_harness_config(&cfg_auth, None),
        Err(HarnessError::AuthBoundaryViolation(_))
    ));
}

// =========================================================================
// 2. prompt.rs: 5 層プロンプト合成・AGENTS.md ON/OFF・トークン推定・モデル解決
// =========================================================================

#[test]
fn 五層プロンプト合成が順序とagents_md切替と役割置換と環境ファクト非漏洩を守る() {
    let ws = TempDir::new().expect("temp ws");
    let subdir = ws.path().join("crates").join("app");
    fs::create_dir_all(&subdir).expect("create subdir");
    fs::write(
        ws.path().join("AGENTS.md"),
        "# Global AGENTS Rule\nFollow MIT.",
    )
    .expect("write agents");
    fs::write(
        ws.path().join("rules.md"),
        "# Workspace Rule\nNo unwrap in prod.",
    )
    .expect("write rules");

    let mut cfg = load_builtin_default_harness();
    cfg.prompt.base_prompt = Some("BASE_PROMPT_CONTENT".to_owned());
    cfg.prompt.autoload_agents_md = true;
    cfg.prompt.workspace_rules_files = vec!["rules.md".to_owned()];
    cfg.prompt.workspace_rules_text = Some("INLINE_RULE_TEXT".to_owned());
    cfg.prompt.include_environment_facts = true;
    cfg.prompt.roles.insert(
        "reviewer".to_owned(),
        RolePromptOverride {
            system_replace: None,
            system_append: Some("REVIEWER_APPEND".to_owned()),
        },
    );
    cfg.prompt.roles.insert(
        "strict".to_owned(),
        RolePromptOverride {
            system_replace: Some("STRICT_REPLACE_BASE".to_owned()),
            system_append: None,
        },
    );

    let out = build_system_prompt(&PromptBuildInput {
        workspace_root: ws.path(),
        working_dir: &subdir,
        target: ExecutionTarget::Local {
            working_dir: subdir.to_string_lossy().into_owned(),
        },
        git_branch: Some("feature/issue-34".to_owned()),
        config: &cfg,
        role: Some("reviewer"),
        harness_scope: HarnessScope::Workspace,
    })
    .expect("build prompt");

    let kinds: Vec<PromptSectionKind> = out.sections.iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        vec![
            PromptSectionKind::Base,
            PromptSectionKind::GlobalRules,
            PromptSectionKind::WorkspaceRules,
            PromptSectionKind::WorkspaceRules,
            PromptSectionKind::EnvironmentFacts,
            PromptSectionKind::RoleOverride,
        ]
    );
    assert!(out.combined_prompt.contains("BASE_PROMPT_CONTENT"));
    assert!(out.combined_prompt.contains("Global AGENTS Rule"));
    assert!(out.combined_prompt.contains("Workspace Rule"));
    assert!(out.combined_prompt.contains("INLINE_RULE_TEXT"));
    assert!(out.combined_prompt.contains("working_dir: crates/app"));
    assert!(out.combined_prompt.contains("git_branch: feature/issue-34"));
    assert!(out.combined_prompt.contains("REVIEWER_APPEND"));
    // 絶対パスを環境ファクトへ漏洩しないこと
    assert!(
        !out.combined_prompt
            .contains(&ws.path().to_string_lossy().to_string())
    );
    assert_eq!(
        out.total_estimated_tokens,
        out.sections.iter().map(|s| s.estimated_tokens).sum::<u64>()
    );
    assert!(estimate_tokens("hello世界") > 0);

    // autoload_agents_md = false で GlobalRules をスキップ
    cfg.prompt.autoload_agents_md = false;
    let out_no_agents = build_system_prompt(&PromptBuildInput {
        workspace_root: ws.path(),
        working_dir: ws.path(),
        target: ExecutionTarget::Local {
            working_dir: ws.path().to_string_lossy().into_owned(),
        },
        git_branch: None,
        config: &cfg,
        role: Some("strict"),
        harness_scope: HarnessScope::Workspace,
    })
    .expect("build prompt without agents");

    assert!(
        !out_no_agents
            .sections
            .iter()
            .any(|s| s.kind == PromptSectionKind::GlobalRules)
    );
    assert!(
        !out_no_agents
            .sections
            .iter()
            .any(|s| s.kind == PromptSectionKind::Base)
    );
    assert!(
        out_no_agents
            .combined_prompt
            .contains("STRICT_REPLACE_BASE")
    );

    // モデルルート解決優先順: override > role > primary
    let r_primary = resolve_model_route(&cfg.models, None, None);
    assert_eq!(r_primary.provider_id, "openai");
    let r_role = resolve_model_route(&cfg.models, Some("architect"), None);
    assert_eq!(r_role.provider_id, "anthropic");
    let r_override = resolve_model_route(
        &cfg.models,
        Some("architect"),
        Some("gemini/gemini-2.5-pro"),
    );
    assert_eq!(r_override.provider_id, "gemini");
    assert_eq!(r_override.model_id, "gemini-2.5-pro");
    let r_compactor = resolve_compactor_route(&cfg.models);
    assert_eq!(r_compactor.model_id, "gpt-4.1-mini");
}

// =========================================================================
// 3. context.rs: スクラッチ退避（git 無汚染）・sliding_window / structured_summary・pinned_files
// =========================================================================

#[test]
fn 長大ツール出力がワークスペース外スクラッチへ退避されgit_statusを汚さない() {
    let ws = TempDir::new().expect("temp ws");
    let data_dir = TempDir::new().expect("temp data_dir");

    // ワークスペースを git 初期化して無汚染を検証
    let init = Command::new("git")
        .arg("init")
        .current_dir(ws.path())
        .output()
        .expect("git init");
    assert!(init.status.success(), "git init failed");

    let cfg = ContextAxisConfig {
        max_tool_output_bytes: 200,
        max_tool_output_lines: 10,
        scratch_offload_enabled: true,
        ..ContextAxisConfig::default()
    };

    // 上限内は退避しない
    let small = ScratchOffloader::offload_tool_output(
        data_dir.path(),
        "ses_001",
        "call_small",
        "shell_exec",
        "ok\nline2",
        &cfg,
    )
    .expect("small output");
    assert!(!small.truncated);
    assert!(small.offloaded.is_none());
    assert_eq!(small.model_content, "ok\nline2");

    // 上限超過は data_dir/scratch/<session>/<call>.txt へ退避
    let large_text = (0..50)
        .map(|i| format!("line-{i:03}: payload-data-0123456789"))
        .collect::<Vec<_>>()
        .join("\n");
    let offloaded = ScratchOffloader::offload_tool_output(
        data_dir.path(),
        "ses_001",
        "call_big",
        "shell_exec",
        &large_text,
        &cfg,
    )
    .expect("large output");
    assert!(offloaded.truncated);
    let scratch_ref = offloaded.offloaded.expect("scratch ref");
    assert_eq!(scratch_ref.call_id, "call_big");
    assert_eq!(scratch_ref.tool_name, "shell_exec");
    assert!(offloaded.model_content.contains(&scratch_ref.relative_path));

    let saved_file = data_dir.path().join(&scratch_ref.relative_path);
    assert!(saved_file.is_file());
    assert_eq!(
        fs::read_to_string(&saved_file).expect("read scratch"),
        large_text
    );

    // ワークスペースの git status --porcelain は完全に空
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(ws.path())
        .output()
        .expect("git status");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).trim().is_empty());

    // scratch_offload_enabled = false の場合はファイルを作成せず切り詰めのみ
    let mut cfg_no_offload = cfg;
    cfg_no_offload.scratch_offload_enabled = false;
    let truncated_only = ScratchOffloader::offload_tool_output(
        data_dir.path(),
        "ses_002",
        "call_trunc",
        "shell_exec",
        &large_text,
        &cfg_no_offload,
    )
    .expect("truncate only");
    assert!(truncated_only.truncated);
    assert!(truncated_only.offloaded.is_none());
    assert!(!ScratchOffloader::session_scratch_dir(data_dir.path(), "ses_002").exists());
}

#[tokio::test]
async fn コンパクションがsliding_windowとstructured_summaryとpinned_files保護を実行する() {
    let ws = TempDir::new().expect("temp ws");
    fs::write(ws.path().join("AGENTS.md"), "PINNED_AGENTS_SECRET_SPEC").expect("write agents");
    fs::create_dir_all(ws.path().join("docs")).expect("create docs");
    fs::write(ws.path().join("docs/arch.md"), "PINNED_ARCH_DOC").expect("write arch");

    let messages = vec![
        msg(ChatRole::User, "Turn 1: initial question with details"),
        msg(ChatRole::Assistant, "Turn 1: answer"),
        msg(ChatRole::User, "Turn 2: follow-up request"),
        msg(ChatRole::Assistant, "Turn 2: answer"),
        msg(ChatRole::User, "Turn 3: latest question"),
        msg(ChatRole::Assistant, "Turn 3: latest answer"),
    ];

    let route = ModelRouteSpec {
        provider_id: "openai".to_owned(),
        model_id: "gpt-4.1-mini".to_owned(),
        endpoint: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
    };

    // 1. SlidingWindow
    let sw_cfg = ContextAxisConfig {
        auto_compact_threshold_tokens: 10,
        strategy: CompactionStrategy::SlidingWindow,
        keep_recent_turns: 1,
        pinned_files: vec!["AGENTS.md".to_owned(), "docs/*.md".to_owned()],
        ..ContextAxisConfig::default()
    };
    assert!(ContextManager::should_auto_compact(&messages, 20, &sw_cfg));

    let sw_out = ContextManager::compact(CompactionInput {
        messages: &messages,
        system_prompt: "system",
        workspace_root: ws.path(),
        config: &sw_cfg,
        compactor_route: &route,
        summary_generator: None,
        custom_instructions: Some("keep decisions"),
        trigger_kind: CompactionTriggerKind::AutoThreshold,
        session_id: "ses_sw",
        turn_id: Some("turn_1"),
        seq_id: 10,
        scratch_files: Vec::new(),
    })
    .await
    .expect("sliding window compact");

    assert_eq!(sw_out.record.evicted_messages_count, 4);
    assert_eq!(sw_out.messages.len(), 3); // 1 summary + Turn 3 (user + assistant)
    assert_eq!(
        sw_out.record.pinned_files,
        vec!["AGENTS.md", "docs/arch.md"]
    );
    assert!(
        sw_out.messages[0]
            .content
            .contains("PINNED_AGENTS_SECRET_SPEC")
    );
    assert!(sw_out.messages[0].content.contains("PINNED_ARCH_DOC"));

    // 2. StructuredSummary
    let ss_cfg = ContextAxisConfig {
        strategy: CompactionStrategy::StructuredSummary,
        keep_recent_turns: 1,
        pinned_files: vec!["AGENTS.md".to_owned()],
        ..ContextAxisConfig::default()
    };
    let mock_gen = MockSummaryGenerator::new();
    let ss_out = ContextManager::compact(CompactionInput {
        messages: &messages,
        system_prompt: "system",
        workspace_root: ws.path(),
        config: &ss_cfg,
        compactor_route: &route,
        summary_generator: Some(&mock_gen),
        custom_instructions: Some("focus on architecture"),
        trigger_kind: CompactionTriggerKind::Manual,
        session_id: "ses_ss",
        turn_id: None,
        seq_id: 20,
        scratch_files: Vec::new(),
    })
    .await
    .expect("structured summary compact");

    assert_eq!(*mock_gen.captured_count.lock().expect("lock"), 4);
    assert!(
        mock_gen
            .captured_prompt
            .lock()
            .expect("lock")
            .as_deref()
            .expect("prompt")
            .contains("focus on architecture")
    );
    assert_eq!(
        ss_out.record.compactor_model.as_deref(),
        Some("openai/gpt-4.1-mini")
    );
    assert!(
        ss_out.messages[0]
            .content
            .contains("Structured summary of 4 evicted messages.")
    );
    assert!(
        ss_out.messages[0]
            .content
            .contains("PINNED_AGENTS_SECRET_SPEC")
    );
    assert!(ss_out.compactor_usage.is_some());
}

// =========================================================================
// 4. policy.rs: Deny 優先・ApproveAlways・予算延長/解除
// =========================================================================

#[test]
fn 承認ポリシーがdeny優先とapprove_alwaysキャッシュを厳守し予算サーキットブレーカーが動作する() {
    let policy_cfg = PolicyAxisConfig {
        default_decision: PolicyDecision::Ask,
        budget: BudgetPolicyConfig {
            max_turns: Some(2),
            max_input_tokens: Some(1_000),
            max_cost_usd: Some(0.25),
        },
        rules: vec![
            PolicyRule {
                tool: "shell_exec".to_owned(),
                target_kind: PolicyTargetKind::Local,
                path_glob: None,
                command_regex: Some("^git\\s+".to_owned()),
                decision: PolicyDecision::Allow,
                reason: Some("git read ok".to_owned()),
            },
            PolicyRule {
                tool: "shell_exec".to_owned(),
                target_kind: PolicyTargetKind::Any,
                path_glob: None,
                command_regex: Some("git\\s+push\\s+--force".to_owned()),
                decision: PolicyDecision::Deny,
                reason: Some("force push forbidden".to_owned()),
            },
            PolicyRule {
                tool: "fs_edit".to_owned(),
                target_kind: PolicyTargetKind::Local,
                path_glob: Some("src/**".to_owned()),
                command_regex: None,
                decision: PolicyDecision::Allow,
                reason: None,
            },
        ],
    };

    let mut evaluator = PolicyEvaluator::new(policy_cfg.clone()).expect("build evaluator");

    // 1. 後に宣言された Deny が先の Allow に勝つ（Deny-overrides-all）
    let denied = evaluator.evaluate(&PolicyEvaluationInput {
        tool: "shell_exec",
        target_kind: PolicyTargetKind::Local,
        command: Some("git push --force origin main"),
        path: None,
    });
    assert_eq!(denied.decision, PolicyDecision::Deny);
    assert_eq!(denied.reason.as_deref(), Some("force push forbidden"));

    // 2. ApproveAlways を登録しても Deny ルールは絶対に上書きされない
    evaluator.record_approve_always("shell_exec");
    assert!(evaluator.is_approved_always("shell_exec"));

    let still_denied = evaluator.evaluate(&PolicyEvaluationInput {
        tool: "shell_exec",
        target_kind: PolicyTargetKind::Local,
        command: Some("git push --force origin main"),
        path: None,
    });
    assert_eq!(still_denied.decision, PolicyDecision::Deny);

    // Deny に一致しないコマンドは ApproveAlways キャッシュで Allow
    let cached_allow = evaluator.evaluate(&PolicyEvaluationInput {
        tool: "shell_exec",
        target_kind: PolicyTargetKind::SshLease,
        command: Some("ls -la"),
        path: None,
    });
    assert_eq!(cached_allow.decision, PolicyDecision::Allow);
    assert!(cached_allow.via_approve_always);

    // 3. パス glob と target_kind と既定判定
    let edit_ok = evaluator.evaluate(&PolicyEvaluationInput {
        tool: "fs_edit",
        target_kind: PolicyTargetKind::Local,
        command: None,
        path: Some("src\\main.rs"),
    });
    assert_eq!(edit_ok.decision, PolicyDecision::Allow);

    let edit_ask = evaluator.evaluate(&PolicyEvaluationInput {
        tool: "fs_edit",
        target_kind: PolicyTargetKind::Local,
        command: None,
        path: Some("Cargo.toml"),
    });
    assert_eq!(edit_ask.decision, PolicyDecision::Ask);

    // 4. BudgetTracker: ターン・トークン・コスト超過 -> extend_window -> disable_limits
    let mut tracker = BudgetTracker::new(policy_cfg.budget);
    tracker.record_turn();
    tracker.record_turn();
    let exceeded = tracker
        .check_before_model_call()
        .expect("max_turns exceeded");
    assert_eq!(exceeded.kind, BudgetLimitKind::MaxTurns);

    tracker.extend_window();
    assert!(tracker.check_before_model_call().is_none());

    tracker.record_usage(500, 0.60);
    let cost_exceeded = tracker
        .check_before_model_call()
        .expect("max_cost_usd exceeded");
    assert_eq!(cost_exceeded.kind, BudgetLimitKind::MaxCostUsd);

    tracker.disable_limits();
    assert!(tracker.check_before_model_call().is_none());
}

// =========================================================================
// 5. hooks.rs: 6 フック実プロセス実行・環境サニタイズ・on_stop_check・タイムアウト・大出力
// =========================================================================

#[tokio::test]
async fn 六ライフサイクルフックが環境サニタイズと差し戻しとタイムアウトと大出力保護を満たす() {
    let _env_guard = ENV_MUTEX.lock().await;
    let ws = TempDir::new().expect("temp ws");
    let log_file = ws.path().join("hook_trace.log");
    let bin = mock_hooks_binary().to_string_lossy().into_owned();
    let executor = StdioHookExecutor::new(ws.path().to_path_buf());

    // 親環境へダミー秘密変数を一時セットし、フック子プロセスへ漏洩しないことを実証
    // SAFETY: ENV_MUTEX により並列テスト間の環境変数競合を排他制御している
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "sk-canary-must-not-leak");
        std::env::set_var("NEXUM_AUTH_TOKEN", "nexum-token-must-not-leak");
    }

    let all_events = [
        HookEventKind::OnSessionStart,
        HookEventKind::PreModelCall,
        HookEventKind::PreToolUse,
        HookEventKind::PostToolUse,
        HookEventKind::PreCompact,
        HookEventKind::OnStopCheck,
    ];

    let spec = HookSpec {
        executable: bin.clone(),
        args: vec![
            "verify_all".to_owned(),
            "--log".to_owned(),
            log_file.to_string_lossy().into_owned(),
        ],
        timeout_ms: 5_000,
        max_output_bytes: 4_096,
        fail_closed: true,
    };

    for event in all_events {
        let outcome = executor
            .run_hook(
                &spec,
                &HookInput {
                    event,
                    session_id: "ses_hooks_1".to_owned(),
                    turn_id: Some("turn_1".to_owned()),
                    role: Some("implementer".to_owned()),
                    payload: json!({ "check": true }),
                },
            )
            .await
            .expect("hook run");
        assert_eq!(outcome.action, HookAction::Continue);
        assert_eq!(outcome.exit_code, Some(0));
    }

    // SAFETY: ENV_MUTEX 保持下で復元
    unsafe {
        std::env::remove_var("OPENAI_API_KEY");
        std::env::remove_var("NEXUM_AUTH_TOKEN");
    }

    let trace = fs::read_to_string(&log_file).expect("read trace");
    let lines: Vec<&str> = trace.lines().collect();
    assert_eq!(
        lines,
        vec![
            "on_session_start",
            "pre_model_call",
            "pre_tool_use",
            "post_tool_use",
            "pre_compact",
            "on_stop_check",
        ]
    );

    // on_stop_check 差し戻し → [VERIFIED] 付与後に通過
    let stop_spec = HookSpec {
        executable: bin.clone(),
        args: vec!["stop_check".to_owned()],
        timeout_ms: 5_000,
        max_output_bytes: 4_096,
        fail_closed: true,
    };
    let mut stop_ctrl = StopCheckLoopController::new(3);

    let first_outcome = executor
        .run_hook(
            &stop_spec,
            &HookInput {
                event: HookEventKind::OnStopCheck,
                session_id: "ses_stop".to_owned(),
                turn_id: Some("turn_1".to_owned()),
                role: None,
                payload: json!({ "assistant_text": "Done without marker" }),
            },
        )
        .await
        .expect("stop check first");
    assert_eq!(first_outcome.action, HookAction::Reject);
    assert!(matches!(
        stop_ctrl.evaluate(&first_outcome),
        StopCheckDecision::RetryWithFeedback { attempt: 1, .. }
    ));

    let second_outcome = executor
        .run_hook(
            &stop_spec,
            &HookInput {
                event: HookEventKind::OnStopCheck,
                session_id: "ses_stop".to_owned(),
                turn_id: Some("turn_1".to_owned()),
                role: None,
                payload: json!({ "assistant_text": "All tests green [VERIFIED]" }),
            },
        )
        .await
        .expect("stop check second");
    assert_eq!(second_outcome.action, HookAction::Continue);
    assert_eq!(
        stop_ctrl.evaluate(&second_outcome),
        StopCheckDecision::AllowStop
    );

    // 非ゼロ終了: fail_closed = true -> Reject / fail_closed = false -> Continue
    let fail_closed_spec = HookSpec {
        executable: bin.clone(),
        args: vec!["fail_nonzero".to_owned()],
        timeout_ms: 5_000,
        max_output_bytes: 4_096,
        fail_closed: true,
    };
    let fail_closed_out = executor
        .run_hook(
            &fail_closed_spec,
            &HookInput {
                event: HookEventKind::PreToolUse,
                session_id: "ses_fail".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await
        .expect("fail_closed nonzero returns Reject");
    assert_eq!(fail_closed_out.action, HookAction::Reject);

    let mut fail_open_spec = fail_closed_spec;
    fail_open_spec.fail_closed = false;
    let fail_open_out = executor
        .run_hook(
            &fail_open_spec,
            &HookInput {
                event: HookEventKind::PreToolUse,
                session_id: "ses_fail".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await
        .expect("fail_open nonzero returns Continue");
    assert_eq!(fail_open_out.action, HookAction::Continue);

    // タイムアウト強制終了確認
    let hang_spec = HookSpec {
        executable: bin.clone(),
        args: vec!["hang".to_owned()],
        timeout_ms: 200,
        max_output_bytes: 4_096,
        fail_closed: true,
    };
    let timeout_err = executor
        .run_hook(
            &hang_spec,
            &HookInput {
                event: HookEventKind::PreModelCall,
                session_id: "ses_hang".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await
        .expect_err("hang must time out");
    assert!(matches!(timeout_err, HarnessError::HookExecutionFailed(_)));

    // 大量出力打ち切り保護（256 KiB 出力を 1024 バイト上限でデッドロックせず回収）
    let large_spec = HookSpec {
        executable: bin,
        args: vec!["large_output".to_owned()],
        timeout_ms: 5_000,
        max_output_bytes: 1_024,
        fail_closed: true,
    };
    let large_out = executor
        .run_hook(
            &large_spec,
            &HookInput {
                event: HookEventKind::PostToolUse,
                session_id: "ses_large".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await
        .expect("large output should not deadlock");
    assert!(large_out.stdout.len() <= 1_024);
    assert!(large_out.stderr.len() <= 1_024);

    // hook_spec_for_event ヘルパー確認
    let cfg = load_builtin_default_harness();
    assert!(hook_spec_for_event(&cfg.hooks, HookEventKind::OnStopCheck).is_none());
}

// =========================================================================
// 6. dag.rs: 循環検出・認証境界・テンプレート単一パス展開・並列解禁・human_gate 承認/拒否
// =========================================================================

#[test]
fn dag検証と単一パステンプレート展開と並列スケジューラとhuman_gate承認拒否が動作する() {
    let default_harness = load_builtin_default_harness();
    let wf = default_harness.workflow.expect("default workflow");
    let plan = DagPlan::validate(&wf).expect("valid default workflow DAG");
    assert!(!plan.topological_order.is_empty());
    if nexum_core::brand::BrandConfig::load().bundle_identifier == "dev.nexum.desktop" {
        assert_eq!(plan.topological_order.len(), 5);
        assert_eq!(plan.topological_order[0], "design");
        assert_eq!(plan.topological_order[4], "review");
    }

    // 循環 DAG 検出
    let cyclic = WorkflowAxisConfig {
        id: "cyclic_wf".to_owned(),
        display_name: "Cyclic".to_owned(),
        fail_fast: true,
        stages: vec![
            WorkflowStageSpec {
                id: "a".to_owned(),
                display_name: "A".to_owned(),
                kind: WorkflowStageKind::Agent,
                driver_id: Some(BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                harness_name: None,
                role: None,
                depends_on: vec!["b".to_owned()],
                worktree: StageWorktreePolicy::Shared,
                lease: None,
                prompt_template: None,
                gate_prompt: None,
            },
            WorkflowStageSpec {
                id: "b".to_owned(),
                display_name: "B".to_owned(),
                kind: WorkflowStageKind::Agent,
                driver_id: Some(BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                harness_name: None,
                role: None,
                depends_on: vec!["a".to_owned()],
                worktree: StageWorktreePolicy::Shared,
                lease: None,
                prompt_template: None,
                gate_prompt: None,
            },
        ],
    };
    assert!(matches!(
        DagPlan::validate(&cyclic),
        Err(HarnessError::InvalidWorkflowDag(_))
    ));

    // 単一パステンプレート展開
    let mut outputs = HashMap::new();
    outputs.insert(
        "design".to_owned(),
        "Design output with {{workflow_goal}}".to_owned(),
    );
    let rendered = render_stage_prompt_template(
        "Goal={{workflow_goal}}\nPlan={{stages.design.output}}",
        "Ship M3",
        &outputs,
    );
    assert_eq!(
        rendered,
        "Goal=Ship M3\nPlan=Design output with {{workflow_goal}}"
    );

    // 承認パス: design -> human_gate -> [impl_core, impl_ui] 並列解禁 -> review
    let mut sched = DagScheduler::new(plan.clone());
    assert_eq!(
        sched
            .ready_stages()
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["design"]
    );
    sched.mark_running("design").expect("run design");
    assert_eq!(sched.workflow_status(), WorkflowRunStatus::Running);
    sched
        .mark_completed("design", "design spec".to_owned())
        .expect("complete design");

    assert_eq!(
        sched
            .ready_stages()
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["human_gate"]
    );
    sched.mark_waiting_gate("human_gate").expect("wait gate");
    assert_eq!(sched.workflow_status(), WorkflowRunStatus::WaitingGate);

    sched
        .mark_gate_resolved("human_gate", true)
        .expect("approve gate");
    assert_eq!(
        sched
            .ready_stages()
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["impl_core", "impl_ui"]
    );

    sched.mark_running("impl_core").expect("run core");
    sched.mark_running("impl_ui").expect("run ui");
    sched
        .mark_completed("impl_core", "core ok".to_owned())
        .expect("done core");
    sched
        .mark_completed("impl_ui", "ui ok".to_owned())
        .expect("done ui");

    assert_eq!(
        sched
            .ready_stages()
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["review"]
    );
    sched.mark_running("review").expect("run review");
    sched
        .mark_completed("review", "lgtm".to_owned())
        .expect("done review");
    assert_eq!(sched.workflow_status(), WorkflowRunStatus::Completed);

    // 拒否パス: human_gate 拒否時は自身 Cancelled・全下流 Skipped
    let mut reject_sched = DagScheduler::new(plan);
    reject_sched
        .mark_completed("design", "spec".to_owned())
        .expect("done design");
    reject_sched
        .mark_waiting_gate("human_gate")
        .expect("wait gate");
    reject_sched
        .mark_gate_resolved("human_gate", false)
        .expect("reject gate");

    assert_eq!(
        reject_sched.stage_status("human_gate"),
        Some(WorkflowStageRunStatus::Cancelled)
    );
    assert_eq!(
        reject_sched.stage_status("impl_core"),
        Some(WorkflowStageRunStatus::Skipped)
    );
    assert_eq!(
        reject_sched.stage_status("impl_ui"),
        Some(WorkflowStageRunStatus::Skipped)
    );
    assert_eq!(
        reject_sched.stage_status("review"),
        Some(WorkflowStageRunStatus::Skipped)
    );
    assert!(reject_sched.ready_stages().is_empty());
    assert_eq!(reject_sched.workflow_status(), WorkflowRunStatus::Cancelled);
}

// =========================================================================
// 7. レビュー指摘修正の回帰テスト（ブロッカー 6 件 + 重要改善 7 件）
// =========================================================================

fn create_dir_link_for_test(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

#[test]
fn 既存ワークスペースtomlへの二回目上書き保存とシンボリックリンク境界脱出防御が機能する() {
    let ws = TempDir::new().expect("temp ws");
    let repo = HarnessRepository::new(Some(ws.path().to_path_buf()));

    // 既存ワークスペース .toml への 2 回目上書き保存が成功すること
    let mut cfg = load_builtin_default_harness();
    cfg.name = "overwrite_test".to_owned();
    cfg.display_name = "First Version".to_owned();
    repo.save(
        "overwrite_test",
        &HarnessSaveSource::Config {
            config: Box::new(cfg.clone()),
        },
        false,
    )
    .expect("first save");

    cfg.display_name = "Second Version".to_owned();
    repo.save(
        "overwrite_test",
        &HarnessSaveSource::Config {
            config: Box::new(cfg.clone()),
        },
        false,
    )
    .expect("second overwrite save");

    let reloaded = repo.get("overwrite_test").expect("reload overwritten");
    assert_eq!(reloaded.config.display_name, "Second Version");

    // シンボリックリンク / ジャンクションによるワークスペース境界脱出を Read / Write / Delete すべてで拒否
    let ws_escape = TempDir::new().expect("temp ws escape");
    let outside = TempDir::new().expect("temp outside dir");
    fs::write(
        outside.path().join("escaped.toml"),
        "schema_version = 1\nname = \"escaped\"\n",
    )
    .expect("write outside toml");
    fs::write(outside.path().join("base.md"), "OUTSIDE_PROMPT").expect("write outside prompt");

    let config_dir = ws_escape.path().join(workspace_config_dir_name());
    fs::create_dir_all(&config_dir).expect("create .nexum");
    let harnesses_link = config_dir.join("harnesses");
    assert!(
        create_dir_link_for_test(outside.path(), &harnesses_link),
        "failed to create directory link for symlink escape test"
    );

    let escape_repo = HarnessRepository::new(Some(ws_escape.path().to_path_buf()));
    assert!(matches!(
        escape_repo.list(),
        Err(HarnessError::PathDenied(_))
    ));
    assert!(matches!(
        escape_repo.get("escaped"),
        Err(HarnessError::PathDenied(_))
    ));
    assert!(matches!(
        escape_repo.delete("escaped"),
        Err(HarnessError::PathDenied(_))
    ));

    let mut evil_cfg = load_builtin_default_harness();
    evil_cfg.name = "evil_write".to_owned();
    assert!(matches!(
        escape_repo.save(
            "evil_write",
            &HarnessSaveSource::Config {
                config: Box::new(evil_cfg),
            },
            false,
        ),
        Err(HarnessError::PathDenied(_))
    ));

    // prompt.rs の resolve_base_prompt も境界脱出リンクを拒否する
    let mut prompt_cfg = load_builtin_default_harness();
    prompt_cfg.prompt.base_prompt = None;
    prompt_cfg.prompt.base_prompt_file = Some("base.md".to_owned());
    let prompt_err = build_system_prompt(&PromptBuildInput {
        workspace_root: ws_escape.path(),
        working_dir: ws_escape.path(),
        target: ExecutionTarget::Local {
            working_dir: ws_escape.path().to_string_lossy().into_owned(),
        },
        git_branch: None,
        config: &prompt_cfg,
        role: None,
        harness_scope: HarnessScope::Workspace,
    });
    assert!(matches!(prompt_err, Err(HarnessError::PathDenied(_))));
}

#[tokio::test]
async fn contextのシンボリックリンク防御とpinned上限読取とマルチバイト抜粋と重複防止が機能する() {
    let ws = TempDir::new().expect("temp ws");
    let data_dir = TempDir::new().expect("temp data dir");

    // 1. Windows 予約デバイス名のサニタイズ
    let con_dir = ScratchOffloader::session_scratch_dir(data_dir.path(), "CON");
    assert_eq!(con_dir.file_name().and_then(|s| s.to_str()), Some("_CON"));
    let nul_dir = ScratchOffloader::session_scratch_dir(data_dir.path(), "nul");
    assert_eq!(nul_dir.file_name().and_then(|s| s.to_str()), Some("_nul"));

    // マルチバイト UTF-8 のスクラッチ退避・抜粋がパニックせず安全に生成されること
    let ja_payload = "日本語テスト行データあいうえおかきくけこ\n".repeat(40);
    let offload_cfg = ContextAxisConfig {
        max_tool_output_bytes: 120,
        max_tool_output_lines: 6,
        scratch_offload_enabled: true,
        ..ContextAxisConfig::default()
    };
    let offload_res = ScratchOffloader::offload_tool_output(
        data_dir.path(),
        "CON",
        "NUL",
        "shell_exec",
        &ja_payload,
        &offload_cfg,
    )
    .expect("offload multibyte with reserved names");
    assert!(offload_res.truncated);
    let scratch_ref = offload_res.offloaded.expect("scratch ref");
    assert_eq!(scratch_ref.relative_path, "scratch/_CON/_NUL.txt");
    assert!(data_dir.path().join(&scratch_ref.relative_path).is_file());

    // 2. pinned_files 上限読取（16KiB 境界で 3 バイト UTF-8 が途中切断されても安全に抜粋）+ バイナリスキップ + \ glob 正規化
    fs::create_dir_all(ws.path().join("docs")).expect("create docs");
    let big_ja = "あ".repeat(10_000); // 30,000 bytes (> 16 KiB, 16384 % 3 == 1)
    fs::write(ws.path().join("docs/large_ja.md"), &big_ja).expect("write big ja");
    fs::write(ws.path().join("docs/binary.md"), [0xFF, 0xFE, 0x00, 0x80]).expect("write binary");

    let route = ModelRouteSpec {
        provider_id: "openai".to_owned(),
        model_id: "gpt-4.1-mini".to_owned(),
        endpoint: None,
        reasoning_effort: None,
        temperature: None,
        max_output_tokens: None,
    };

    let compact_cfg = ContextAxisConfig {
        strategy: CompactionStrategy::SlidingWindow,
        keep_recent_turns: 4,
        pinned_files: vec!["docs\\*.md".to_owned()],
        ..ContextAxisConfig::default()
    };
    let msgs = vec![
        msg(ChatRole::User, "hello"),
        msg(ChatRole::Assistant, "world"),
    ];

    let first = ContextManager::compact(CompactionInput {
        messages: &msgs,
        system_prompt: "sys",
        workspace_root: ws.path(),
        config: &compact_cfg,
        compactor_route: &route,
        summary_generator: None,
        custom_instructions: None,
        trigger_kind: CompactionTriggerKind::Manual,
        session_id: "ses_pin",
        turn_id: None,
        seq_id: 1,
        scratch_files: Vec::new(),
    })
    .await
    .expect("first compact");

    assert_eq!(first.record.pinned_files, vec!["docs/large_ja.md"]);
    assert!(first.messages[0].content.contains("あ"));
    assert!(first.messages[0].content.len() < 20_000);

    // evicted.is_empty() で再コンパクションしても先頭 context_compaction が重複追加されない
    let second = ContextManager::compact(CompactionInput {
        messages: &first.messages,
        system_prompt: "sys",
        workspace_root: ws.path(),
        config: &compact_cfg,
        compactor_route: &route,
        summary_generator: None,
        custom_instructions: None,
        trigger_kind: CompactionTriggerKind::Manual,
        session_id: "ses_pin",
        turn_id: None,
        seq_id: 2,
        scratch_files: Vec::new(),
    })
    .await
    .expect("second compact");

    let compaction_sys_count = second
        .messages
        .iter()
        .filter(|m| m.role == ChatRole::System && m.name.as_deref() == Some("context_compaction"))
        .count();
    assert_eq!(compaction_sys_count, 1);
    assert_eq!(second.messages.len(), first.messages.len());

    // 3. summary_prompt_file のシンボリックリンク境界脱出を拒否
    let ws_escape = TempDir::new().expect("temp ws escape");
    let outside = TempDir::new().expect("temp outside");
    fs::write(outside.path().join("summary.md"), "OUTSIDE_SUMMARY").expect("write outside summary");
    let config_dir = ws_escape.path().join(workspace_config_dir_name());
    fs::create_dir_all(&config_dir).expect("create .nexum");
    assert!(create_dir_link_for_test(
        outside.path(),
        &config_dir.join("harnesses")
    ));

    let mock_gen = MockSummaryGenerator::new();
    let escape_cfg = ContextAxisConfig {
        strategy: CompactionStrategy::StructuredSummary,
        keep_recent_turns: 1,
        summary_prompt_file: Some("summary.md".to_owned()),
        ..ContextAxisConfig::default()
    };
    let two_turns = vec![
        msg(ChatRole::User, "t1"),
        msg(ChatRole::Assistant, "a1"),
        msg(ChatRole::User, "t2"),
        msg(ChatRole::Assistant, "a2"),
    ];
    let escape_res = ContextManager::compact(CompactionInput {
        messages: &two_turns,
        system_prompt: "sys",
        workspace_root: ws_escape.path(),
        config: &escape_cfg,
        compactor_route: &route,
        summary_generator: Some(&mock_gen),
        custom_instructions: None,
        trigger_kind: CompactionTriggerKind::Manual,
        session_id: "ses_esc",
        turn_id: None,
        seq_id: 3,
        scratch_files: Vec::new(),
    })
    .await;
    assert!(matches!(escape_res, Err(HarnessError::PathDenied(_))));
}

#[test]
fn ポリシー評価と予算検証とモデルルート解決と構成検証の改善項目がすべて機能する() {
    // 1. ApproveAlways が default_decision == Deny をバイパスしないこと、かつ明示 Allow の matched_rule_index を保持すること
    let deny_default_cfg = PolicyAxisConfig {
        default_decision: PolicyDecision::Deny,
        budget: BudgetPolicyConfig::default(),
        rules: vec![
            PolicyRule {
                tool: "fs_read".to_owned(),
                target_kind: PolicyTargetKind::Any,
                path_glob: Some("src\\**".to_owned()),
                command_regex: None,
                decision: PolicyDecision::Allow,
                reason: Some("allow src".to_owned()),
            },
            PolicyRule {
                tool: "fs_edit".to_owned(),
                target_kind: PolicyTargetKind::Any,
                path_glob: Some(".git\\**".to_owned()),
                command_regex: None,
                decision: PolicyDecision::Deny,
                reason: Some("protect git".to_owned()),
            },
            PolicyRule {
                tool: "fs_edit".to_owned(),
                target_kind: PolicyTargetKind::Local,
                path_glob: Some("docs/**".to_owned()),
                command_regex: None,
                decision: PolicyDecision::Ask,
                reason: Some("ask docs".to_owned()),
            },
        ],
    };
    let mut eval = PolicyEvaluator::new(deny_default_cfg).expect("evaluator");
    eval.record_approve_always("shell_exec");
    eval.record_approve_always("fs_read");
    eval.record_approve_always("fs_edit");

    // 未一致 -> default_decision == Deny のため ApproveAlways でも Deny
    let default_denied = eval.evaluate(&PolicyEvaluationInput {
        tool: "shell_exec",
        target_kind: PolicyTargetKind::Local,
        command: Some("ls"),
        path: None,
    });
    assert_eq!(default_denied.decision, PolicyDecision::Deny);
    assert!(!default_denied.via_approve_always);

    // 明示 Allow -> ApproveAlways に上書きされず matched_rule_index = Some(0) を保持
    let explicit_allow = eval.evaluate(&PolicyEvaluationInput {
        tool: "fs_read",
        target_kind: PolicyTargetKind::Local,
        command: None,
        path: Some("./src/lib.rs"),
    });
    assert_eq!(explicit_allow.decision, PolicyDecision::Allow);
    assert_eq!(explicit_allow.matched_rule_index, Some(0));
    assert!(!explicit_allow.via_approve_always);

    // ./.git/config が .git\** ルールをすり抜けない
    let git_denied = eval.evaluate(&PolicyEvaluationInput {
        tool: "fs_edit",
        target_kind: PolicyTargetKind::Local,
        command: None,
        path: Some("././.git/config"),
    });
    assert_eq!(git_denied.decision, PolicyDecision::Deny);

    // 明示 Ask ルールのみ ApproveAlways で Allow へ昇格
    let ask_promoted = eval.evaluate(&PolicyEvaluationInput {
        tool: "fs_edit",
        target_kind: PolicyTargetKind::Local,
        command: None,
        path: Some("docs/readme.md"),
    });
    assert_eq!(ask_promoted.decision, PolicyDecision::Allow);
    assert!(ask_promoted.via_approve_always);
    assert_eq!(ask_promoted.matched_rule_index, Some(2));

    // 2. BudgetPolicyConfig 0 / <=0.0 拒否 + extend_window 現在値基準 + 非有限 fail-closed
    let mut zero_turns = load_builtin_default_harness();
    zero_turns.policy.budget.max_turns = Some(0);
    assert!(matches!(
        validate_harness_config(&zero_turns, None),
        Err(HarnessError::InvalidConfig(_))
    ));
    let mut zero_tokens = load_builtin_default_harness();
    zero_tokens.policy.budget.max_input_tokens = Some(0);
    assert!(matches!(
        validate_harness_config(&zero_tokens, None),
        Err(HarnessError::InvalidConfig(_))
    ));
    let mut zero_cost = load_builtin_default_harness();
    zero_cost.policy.budget.max_cost_usd = Some(0.0);
    assert!(matches!(
        validate_harness_config(&zero_cost, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    let mut tracker = BudgetTracker::new(BudgetPolicyConfig {
        max_turns: Some(2),
        max_input_tokens: Some(1_000),
        max_cost_usd: Some(0.5),
    });
    tracker.record_usage(5_000, 3.0);
    assert!(tracker.check_before_model_call().is_some());
    tracker.extend_window();
    assert_eq!(tracker.effective_limits().max_input_tokens, Some(6_000));
    assert_eq!(tracker.effective_limits().max_cost_usd, Some(3.5));
    assert!(tracker.check_before_model_call().is_none());

    let nan_tracker = BudgetTracker::new(BudgetPolicyConfig {
        max_turns: None,
        max_input_tokens: None,
        max_cost_usd: Some(f64::NAN),
    });
    let nan_exceeded = nan_tracker
        .check_before_model_call()
        .expect("non-finite cost must fail-closed");
    assert_eq!(nan_exceeded.kind, BudgetLimitKind::MaxCostUsd);

    // 3. resolve_model_route がプロバイダ変更時に旧 endpoint をクリアする
    let mut models = load_builtin_default_harness().models;
    models.primary.endpoint = Some("https://openai.example.test/v1".to_owned());
    let same_provider = resolve_model_route(&models, None, Some("openai/gpt-4.1-mini"));
    assert_eq!(
        same_provider.endpoint.as_deref(),
        Some("https://openai.example.test/v1")
    );
    let diff_provider = resolve_model_route(&models, None, Some("anthropic/claude-sonnet-4-5"));
    assert_eq!(diff_provider.provider_id, "anthropic");
    assert_eq!(diff_provider.model_id, "claude-sonnet-4-5");
    assert!(diff_provider.endpoint.is_none());

    // 4. validate_hook_spec 相対 .. / validate_relative_confined_path 予約名・\.. / DagPlan harness_name・branch_prefix
    let mut bad_hook = load_builtin_default_harness();
    bad_hook.hooks.pre_tool_use = Some(HookSpec {
        executable: "hooks/../evil".to_owned(),
        args: Vec::new(),
        timeout_ms: 1_000,
        max_output_bytes: 1_024,
        fail_closed: true,
    });
    assert!(matches!(
        validate_harness_config(&bad_hook, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    let mut bad_reserved = load_builtin_default_harness();
    bad_reserved.prompt.workspace_rules_files = vec!["docs/CON.md".to_owned()];
    assert!(matches!(
        validate_harness_config(&bad_reserved, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    let mut bad_backslash_dotdot = load_builtin_default_harness();
    bad_backslash_dotdot.context.pinned_files = vec!["docs\\..\\secret.md".to_owned()];
    assert!(matches!(
        validate_harness_config(&bad_backslash_dotdot, None),
        Err(HarnessError::InvalidConfig(_))
    ));

    let mut bad_wf = load_builtin_default_harness()
        .workflow
        .expect("default workflow");
    bad_wf.stages[0].harness_name = Some("../evil".to_owned());
    assert!(matches!(
        DagPlan::validate(&bad_wf),
        Err(HarnessError::InvalidWorkflowDag(_))
    ));

    let mut bad_branch = load_builtin_default_harness()
        .workflow
        .expect("default workflow");
    bad_branch.stages[0].worktree = StageWorktreePolicy::Isolated {
        branch_prefix: Some("../bad branch".to_owned()),
    };
    assert!(matches!(
        DagPlan::validate(&bad_branch),
        Err(HarnessError::InvalidWorkflowDag(_))
    ));
}

#[tokio::test]
async fn フック孫プロセス継承タイムアウト回収と相対パス不存在fail_openが一貫動作する() {
    let ws = TempDir::new().expect("temp ws");
    let executor = StdioHookExecutor::new(ws.path().to_path_buf());
    let bin = mock_hooks_binary().to_string_lossy().into_owned();

    // 孫プロセスが stdout/stderr ハンドルを継承し続けても timeout_ms で確実に回収して返る
    let leak_spec = HookSpec {
        executable: bin,
        args: vec!["grandchild_leak".to_owned()],
        timeout_ms: 300,
        max_output_bytes: 4_096,
        fail_closed: true,
    };
    let start = std::time::Instant::now();
    let leak_res = executor
        .run_hook(
            &leak_spec,
            &HookInput {
                event: HookEventKind::PreModelCall,
                session_id: "ses_leak".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await;
    assert!(matches!(
        leak_res,
        Err(HarnessError::HookExecutionFailed(_))
    ));
    assert!(
        start.elapsed() < std::time::Duration::from_millis(1_500),
        "grandchild pipe inheritance must not hang past timeout"
    );

    // 相対パス不存在: fail_closed = false -> Continue / fail_closed = true -> HookExecutionFailed
    let missing_open = HookSpec {
        executable: "hooks/not_found_bin".to_owned(),
        args: Vec::new(),
        timeout_ms: 1_000,
        max_output_bytes: 1_024,
        fail_closed: false,
    };
    let open_out = executor
        .run_hook(
            &missing_open,
            &HookInput {
                event: HookEventKind::OnSessionStart,
                session_id: "ses_missing".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await
        .expect("missing relative hook with fail_open should Continue");
    assert_eq!(open_out.action, HookAction::Continue);

    let mut missing_closed = missing_open;
    missing_closed.fail_closed = true;
    let closed_err = executor
        .run_hook(
            &missing_closed,
            &HookInput {
                event: HookEventKind::OnSessionStart,
                session_id: "ses_missing".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await;
    assert!(matches!(
        closed_err,
        Err(HarnessError::HookExecutionFailed(_))
    ));

    // パストラバーサルは fail_closed = false でも即座にエラー
    let traversal_open = HookSpec {
        executable: "../outside_bin".to_owned(),
        args: Vec::new(),
        timeout_ms: 1_000,
        max_output_bytes: 1_024,
        fail_closed: false,
    };
    let traversal_err = executor
        .run_hook(
            &traversal_open,
            &HookInput {
                event: HookEventKind::OnSessionStart,
                session_id: "ses_trav".to_owned(),
                turn_id: None,
                role: None,
                payload: json!({}),
            },
        )
        .await;
    assert!(matches!(traversal_err, Err(HarnessError::InvalidConfig(_))));
}

#[test]
fn dagスケジューラのfail_fast時waiting_gate解除とcancel_allレース防御が機能する() {
    let wf = WorkflowAxisConfig {
        id: "parallel_gate_wf".to_owned(),
        display_name: "Parallel Gate".to_owned(),
        fail_fast: true,
        stages: vec![
            WorkflowStageSpec {
                id: "worker".to_owned(),
                display_name: "Worker".to_owned(),
                kind: WorkflowStageKind::Agent,
                driver_id: Some(BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                harness_name: None,
                role: None,
                depends_on: Vec::new(),
                worktree: StageWorktreePolicy::Shared,
                lease: None,
                prompt_template: None,
                gate_prompt: None,
            },
            WorkflowStageSpec {
                id: "gate".to_owned(),
                display_name: "Gate".to_owned(),
                kind: WorkflowStageKind::HumanGate,
                driver_id: None,
                harness_name: None,
                role: None,
                depends_on: Vec::new(),
                worktree: StageWorktreePolicy::Shared,
                lease: None,
                prompt_template: None,
                gate_prompt: Some("approve?".to_owned()),
            },
            WorkflowStageSpec {
                id: "after_gate".to_owned(),
                display_name: "After Gate".to_owned(),
                kind: WorkflowStageKind::Agent,
                driver_id: Some(BUILTIN_HARNESS_DRIVER_ID.to_owned()),
                harness_name: None,
                role: None,
                depends_on: vec!["gate".to_owned()],
                worktree: StageWorktreePolicy::Shared,
                lease: None,
                prompt_template: None,
                gate_prompt: None,
            },
        ],
    };
    let plan = DagPlan::validate(&wf).expect("valid plan");

    // 1. fail_fast で worker が失敗すると WaitingGate の gate も Cancelled へ遷移する
    let mut sched = DagScheduler::new(plan.clone());
    sched.mark_running("worker").expect("run worker");
    sched.mark_waiting_gate("gate").expect("wait gate");
    sched
        .mark_failed("worker", "boom".to_owned())
        .expect("fail worker");

    assert_eq!(
        sched.stage_status("gate"),
        Some(WorkflowStageRunStatus::Cancelled)
    );
    assert_eq!(
        sched.stage_status("after_gate"),
        Some(WorkflowStageRunStatus::Cancelled)
    );
    assert_eq!(sched.workflow_status(), WorkflowRunStatus::Failed);
    // 終端状態となった gate への後続遷移は拒否される
    assert!(sched.mark_gate_resolved("gate", true).is_err());

    // 2. cancel_all() 後の状態逆戻り防御と workflow_status の Cancelled 優先
    let mut race_sched = DagScheduler::new(plan.clone());
    race_sched.mark_running("worker").expect("run worker");
    race_sched.cancel_all();
    assert_eq!(race_sched.workflow_status(), WorkflowRunStatus::Cancelled);
    assert!(
        race_sched
            .mark_completed("worker", "late output".to_owned())
            .is_err()
    );
    assert!(race_sched.mark_running("gate").is_err());
    assert!(race_sched.mark_waiting_gate("gate").is_err());
    assert_eq!(
        race_sched.stage_status("worker"),
        Some(WorkflowStageRunStatus::Cancelled)
    );
    assert_eq!(race_sched.workflow_status(), WorkflowRunStatus::Cancelled);

    // 全ステージ完了後に cancel_all() が呼ばれた場合も self.cancelled が all_completed より優先される
    let mut done_then_cancel = DagScheduler::new(plan);
    done_then_cancel
        .mark_completed("worker", "ok".to_owned())
        .expect("done worker");
    done_then_cancel
        .mark_gate_resolved("gate", true)
        .expect("approve gate");
    done_then_cancel
        .mark_completed("after_gate", "ok".to_owned())
        .expect("done after_gate");
    assert_eq!(
        done_then_cancel.workflow_status(),
        WorkflowRunStatus::Completed
    );
    done_then_cancel.cancel_all();
    assert_eq!(
        done_then_cancel.workflow_status(),
        WorkflowRunStatus::Cancelled
    );
}

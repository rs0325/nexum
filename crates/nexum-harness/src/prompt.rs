//! 軸 1: 5 層プロンプト合成パイプライン・決定論的トークン推定器・モデルルート解決。

use std::fs;
use std::path::Path;

use nexum_contracts::{
    ExecutionTarget, HarnessConfig, HarnessScope, ModelRouteSpec, ModelsAxisConfig,
    PromptSectionKind, PromptSectionPreview,
};
use nexum_core::presets::builtin_base_prompt;

use crate::config::{
    resolve_confined_existing_file, resolve_confined_existing_file_in_workspace,
    workspace_config_dir_name, workspace_harnesses_dir,
};
use crate::ports::HarnessError;

/// プロンプト合成パイプライン入力。
#[derive(Debug, Clone)]
pub struct PromptBuildInput<'a> {
    pub workspace_root: &'a Path,
    pub working_dir: &'a Path,
    pub target: ExecutionTarget,
    pub git_branch: Option<String>,
    pub config: &'a HarnessConfig,
    pub role: Option<&'a str>,
    pub harness_scope: HarnessScope,
}

/// プロンプト合成結果（`harness.inspect_prompt` およびランタイム共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptBuildOutput {
    pub combined_prompt: String,
    pub total_estimated_tokens: u64,
    pub sections: Vec<PromptSectionPreview>,
}

/// 決定論的 UTF-8 トークン推定器。
///
/// 空文字列は `0`。非空文字列は
/// `ceil(ascii_chars / 4.0) + ceil(non_ascii_chars / 1.5) + 4`（セクションオーバーヘッド）を返す。
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }

    let mut ascii_chars: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }

    let ascii_tokens = (ascii_chars as f64 / 4.0).ceil() as u64;
    let non_ascii_tokens = (non_ascii_chars as f64 / 1.5).ceil() as u64;
    ascii_tokens + non_ascii_tokens + 4
}

/// `model_override > models.roles.<role> > models.primary` の優先順でモデルルートを解決する。
///
/// `provider_id::model_id`（`llm::resolve_model_route` 標準形式）および `provider_id/model_id` 形式の
/// 双方をサポートし、プロバイダ切替時は旧 `endpoint` をクリアする。
pub fn resolve_model_route(
    models: &ModelsAxisConfig,
    role: Option<&str>,
    model_override: Option<&str>,
) -> ModelRouteSpec {
    let trimmed = model_override.map(str::trim).filter(|s| !s.is_empty());
    if let Some(override_raw) = trimmed
        && !override_raw.contains("::")
        && let Some((provider, model)) = override_raw.split_once('/')
        && !provider.trim().is_empty()
        && !model.trim().is_empty()
    {
        let mut route = crate::llm::resolve_model_route(models, role, None);
        let new_provider = provider.trim();
        if route.provider_id != new_provider {
            route.endpoint = None;
        }
        route.provider_id = new_provider.to_owned();
        route.model_id = model.trim().to_owned();
        return route;
    }

    crate::llm::resolve_model_route(models, role, trimmed)
}

/// コンパクション用モデルルートを解決する（未指定時は `models.primary` へフォールバック）。
pub fn resolve_compactor_route(models: &ModelsAxisConfig) -> ModelRouteSpec {
    crate::llm::resolve_compactor_route(models)
}

/// 固定 5 層順序でシステムプロンプトを合成し、セクション別プレビューと推定トークン数を返す。
///
/// 1. `Base`: `base_prompt` または `base_prompt_file`（ワークスペース閉じ込め読込・組み込みフォールバック）
/// 2. `GlobalRules`: `autoload_agents_md == true` 時のみ `<workspace_root>/AGENTS.md`
/// 3. `WorkspaceRules`: `workspace_rules_files` + `workspace_rules_text`
/// 4. `EnvironmentFacts`: ワークスペース相対作業ディレクトリ・OS・`ExecutionTarget` 種別・Git ブランチ
/// 5. `RoleOverride`: `[prompt.roles.<role>]` の `system_replace`（Base 置換）または `system_append`
pub fn build_system_prompt(
    input: &PromptBuildInput<'_>,
) -> Result<PromptBuildOutput, HarnessError> {
    let mut sections: Vec<PromptSectionPreview> = Vec::new();
    let role_override = input
        .role
        .and_then(|role_name| input.config.prompt.roles.get(role_name));
    let has_role_replace = role_override
        .and_then(|ov| ov.system_replace.as_deref())
        .is_some_and(|s| !s.trim().is_empty());

    // Layer 1: Base（RoleOverride に system_replace がある場合は後段で置換するためスキップ）
    if !has_role_replace {
        let (base_content, base_source) = resolve_base_prompt(input)?;
        if !base_content.trim().is_empty() {
            sections.push(make_section(
                PromptSectionKind::Base,
                "Base Prompt",
                base_source,
                base_content,
            ));
        }
    }

    // Layer 2: GlobalRules (AGENTS.md)
    if input.config.prompt.autoload_agents_md
        && let Some(agents_path) =
            resolve_confined_existing_file(input.workspace_root, "AGENTS.md", "AGENTS.md")?
    {
        let content = fs::read_to_string(&agents_path)
            .map_err(|err| HarnessError::Io(format!("failed to read AGENTS.md: {err}")))?;
        if !content.trim().is_empty() {
            sections.push(make_section(
                PromptSectionKind::GlobalRules,
                "Global Rules (AGENTS.md)",
                Some("AGENTS.md".to_owned()),
                content,
            ));
        }
    }

    // Layer 3: WorkspaceRules
    for (idx, rel_path) in input.config.prompt.workspace_rules_files.iter().enumerate() {
        let field = format!("prompt.workspace_rules_files[{idx}]");
        if let Some(abs_path) =
            resolve_confined_existing_file(input.workspace_root, rel_path, &field)?
        {
            let content = fs::read_to_string(&abs_path)
                .map_err(|err| HarnessError::Io(format!("failed to read {rel_path}: {err}")))?;
            if !content.trim().is_empty() {
                sections.push(make_section(
                    PromptSectionKind::WorkspaceRules,
                    &format!("Workspace Rules ({rel_path})"),
                    Some(rel_path.clone()),
                    content,
                ));
            }
        }
    }
    if let Some(inline_rules) = input.config.prompt.workspace_rules_text.as_deref()
        && !inline_rules.trim().is_empty()
    {
        sections.push(make_section(
            PromptSectionKind::WorkspaceRules,
            "Workspace Rules (inline)",
            None,
            inline_rules.to_owned(),
        ));
    }

    // Layer 4: EnvironmentFacts（ローカル OS ユーザー名や絶対パスは含めない）
    if input.config.prompt.include_environment_facts {
        let env_block = build_environment_facts(input);
        sections.push(make_section(
            PromptSectionKind::EnvironmentFacts,
            "Environment Facts",
            None,
            env_block,
        ));
    }

    // Layer 5: RoleOverride
    if let (Some(role_name), Some(ov)) = (input.role, role_override) {
        if let Some(replace_text) = ov
            .system_replace
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            sections.push(make_section(
                PromptSectionKind::RoleOverride,
                &format!("Role Override ({role_name}: replace)"),
                None,
                replace_text.to_owned(),
            ));
        }
        if let Some(append_text) = ov.system_append.as_deref().filter(|s| !s.trim().is_empty()) {
            sections.push(make_section(
                PromptSectionKind::RoleOverride,
                &format!("Role Override ({role_name}: append)"),
                None,
                append_text.to_owned(),
            ));
        }
    }

    let combined_prompt = sections
        .iter()
        .map(|s| s.content.trim_end())
        .collect::<Vec<_>>()
        .join("\n\n");
    let total_estimated_tokens = sections.iter().map(|s| s.estimated_tokens).sum();

    Ok(PromptBuildOutput {
        combined_prompt,
        total_estimated_tokens,
        sections,
    })
}

fn resolve_base_prompt(
    input: &PromptBuildInput<'_>,
) -> Result<(String, Option<String>), HarnessError> {
    if let Some(inline) = input
        .config
        .prompt
        .base_prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        return Ok((inline.to_owned(), None));
    }

    if let Some(rel_file) = input.config.prompt.base_prompt_file.as_deref() {
        let harnesses_dir = workspace_harnesses_dir(input.workspace_root);
        if let Some(file_path) = resolve_confined_existing_file_in_workspace(
            input.workspace_root,
            &harnesses_dir,
            rel_file,
            "prompt.base_prompt_file",
        )? {
            let content = fs::read_to_string(&file_path).map_err(|err| {
                HarnessError::Io(format!("failed to read base_prompt_file: {err}"))
            })?;
            let display_source = format!("{}/harnesses/{rel_file}", workspace_config_dir_name());
            return Ok((content, Some(display_source)));
        }

        // ワークスペースに未配置の場合は組み込み標準ベースプロンプトへフォールバック
        let _ = input.harness_scope;
        return Ok((
            builtin_base_prompt().to_owned(),
            Some("builtin:prompts/base.md".to_owned()),
        ));
    }

    Ok((
        builtin_base_prompt().to_owned(),
        Some("builtin:prompts/base.md".to_owned()),
    ))
}

fn build_environment_facts(input: &PromptBuildInput<'_>) -> String {
    let rel_workdir = relative_workdir_label(input.workspace_root, input.working_dir);
    let target_kind = match &input.target {
        ExecutionTarget::Local { .. } => "local",
        ExecutionTarget::SshLease { .. } => "ssh_lease",
    };
    let branch = input.git_branch.as_deref().unwrap_or("unknown");

    format!(
        "## Environment Facts\n- working_dir: {rel_workdir}\n- os: {}\n- execution_target: {target_kind}\n- git_branch: {branch}",
        std::env::consts::OS
    )
}

fn relative_workdir_label(workspace_root: &Path, working_dir: &Path) -> String {
    if let Ok(rel) = working_dir.strip_prefix(workspace_root) {
        return format_relative_path(rel);
    }

    if let (Ok(canon_ws), Ok(canon_wd)) = (
        fs::canonicalize(workspace_root),
        fs::canonicalize(working_dir),
    ) && let Ok(rel) = canon_wd.strip_prefix(&canon_ws)
    {
        return format_relative_path(rel);
    }

    ".".to_owned()
}

fn format_relative_path(rel: &Path) -> String {
    let text = rel.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_matches('/');
    if trimmed.is_empty() {
        ".".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn make_section(
    kind: PromptSectionKind,
    label: &str,
    source_path: Option<String>,
    content: String,
) -> PromptSectionPreview {
    let char_count = content.chars().count() as u64;
    let estimated_tokens = estimate_tokens(&content);
    PromptSectionPreview {
        kind,
        label: label.to_owned(),
        source_path,
        content,
        char_count,
        estimated_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn トークン推定が決定論的にasciiと非asciiを計算する() {
        assert_eq!(estimate_tokens(""), 0);
        // 8 ASCII chars -> ceil(8/4) = 2 + 4 = 6
        assert_eq!(estimate_tokens("abcdefgh"), 6);
        // 3 Japanese chars -> ceil(3/1.5) = 2 + 4 = 6
        assert_eq!(estimate_tokens("あいう"), 6);
        // 5 ASCII (ceil(1.25)=2) + 2 Japanese (ceil(1.33)=2) + 4 = 8
        assert_eq!(estimate_tokens("hello世界"), 8);
    }
}

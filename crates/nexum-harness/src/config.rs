//! ハーネス TOML 読込・正規化・ワークスペース永続化・包括バリデーション。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use nexum_contracts::{
    HarnessConfig, HarnessSaveSource, HarnessScope, HarnessSummary, HookSpec, ModelsAxisConfig,
};
use nexum_core::brand::BrandConfig;
use nexum_core::id::new_id;
use nexum_core::presets::{builtin_default_harness_toml, load_builtin_default_harness};
use nexum_core::security::strip_windows_verbatim_prefix;

use crate::dag::DagPlan;
use crate::ports::HarnessError;

/// サポートするハーネススキーマバージョン。
pub const SUPPORTED_HARNESS_SCHEMA_VERSION: u32 = 1;

/// 読み込まれたハーネス定義一式。
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedHarness {
    pub summary: HarnessSummary,
    pub config: HarnessConfig,
    pub raw_toml: String,
}

/// 保存（または `validate_only` 検証）結果一式。
#[derive(Debug, Clone, PartialEq)]
pub struct SavedHarness {
    pub summary: HarnessSummary,
    pub config: HarnessConfig,
    pub raw_toml: String,
    pub warnings: Vec<String>,
}

/// フォーク境界 #1 (`BrandConfig`) からワークスペース設定ディレクトリ名（例: `.nexum`）を導出する。
pub fn workspace_config_dir_name() -> String {
    format!(".{}", BrandConfig::load().data_dir_name)
}

/// ワークスペース固有ハーネス格納ディレクトリ（`<workspace>/.<data_dir>/harnesses`）を返す。
pub fn workspace_harnesses_dir(workspace_root: &Path) -> PathBuf {
    workspace_root
        .join(workspace_config_dir_name())
        .join("harnesses")
}

/// ハーネス識別子（`^[a-z0-9][a-z0-9_-]{0,62}$`）および Windows 予約デバイス名を検証する。
pub fn validate_harness_name(name: &str) -> Result<(), HarnessError> {
    if name.is_empty() || name.len() > 63 {
        return Err(HarnessError::InvalidConfig(format!(
            "harness name must be 1..=63 characters: {name:?}"
        )));
    }

    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return Err(HarnessError::InvalidConfig(format!(
            "harness name must not contain path separators or traversal: {name:?}"
        )));
    }

    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(HarnessError::InvalidConfig(format!(
            "harness name must start with [a-z0-9]: {name:?}"
        )));
    }

    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err(HarnessError::InvalidConfig(format!(
            "harness name contains disallowed characters (allowed: [a-z0-9_-]): {name:?}"
        )));
    }

    if is_windows_reserved_device_name(name) {
        return Err(HarnessError::InvalidConfig(format!(
            "harness name is a reserved device name: {name:?}"
        )));
    }

    Ok(())
}

/// 相対パスがパストラバーサル（`..`）、絶対パス、または Windows 予約デバイス名を含まないことを検証する。
pub(crate) fn validate_relative_confined_path(
    raw: &str,
    field_name: &str,
) -> Result<(), HarnessError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HarnessError::InvalidConfig(format!(
            "{field_name} must not be empty"
        )));
    }

    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || has_windows_drive_prefix(trimmed)
        || Path::new(trimmed).is_absolute()
    {
        return Err(HarnessError::InvalidConfig(format!(
            "{field_name} must be a relative path inside the workspace: {raw:?}"
        )));
    }

    for segment in trimmed.split(['/', '\\']) {
        if segment == ".." {
            return Err(HarnessError::InvalidConfig(format!(
                "{field_name} must not escape boundary: {raw:?}"
            )));
        }
        if !segment.is_empty() && segment != "." && is_windows_reserved_device_name(segment) {
            return Err(HarnessError::InvalidConfig(format!(
                "{field_name} contains a reserved Windows device name ({segment:?}): {raw:?}"
            )));
        }
    }

    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(HarnessError::InvalidConfig(format!(
                    "{field_name} must not escape boundary: {raw:?}"
                )));
            }
        }
    }

    Ok(())
}

/// ワークスペースルートを正規化し、対象パスの最も近い実在祖先（または対象自身）が
/// `canonicalize(workspace_root)` 配下に閉じ込められていることを検証する。
fn verify_nearest_existing_ancestor_in_workspace(
    canonical_ws: &Path,
    target: &Path,
    field_name: &str,
) -> Result<bool, HarnessError> {
    let mut current = target;
    let mut is_exact = true;
    loop {
        match fs::symlink_metadata(current) {
            Ok(_) => {
                let canonical = fs::canonicalize(current).map_err(|err| {
                    HarnessError::PathDenied(format!(
                        "{field_name} failed to resolve path {}: {err}",
                        current.display()
                    ))
                })?;
                if !canonical.starts_with(canonical_ws) {
                    return Err(HarnessError::PathDenied(format!(
                        "{field_name} escapes workspace boundary via symlink"
                    )));
                }
                return Ok(is_exact);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                is_exact = false;
                let Some(parent) = current.parent() else {
                    return Err(HarnessError::PathDenied(format!(
                        "{field_name} has no existing ancestor inside workspace"
                    )));
                };
                current = parent;
            }
            Err(err) => {
                return Err(HarnessError::Io(format!(
                    "failed to inspect {field_name} ancestor {}: {err}",
                    current.display()
                )));
            }
        }
    }
}

/// ワークスペース固有ハーネス格納ディレクトリが `canonicalize(workspace_root)` 配下であることを
/// 検証し、実在する場合は正規化済みパスを返す（シンボリックリンクによる境界脱出は `PathDenied`）。
pub(crate) fn resolve_confined_harnesses_dir(
    workspace_root: &Path,
) -> Result<Option<PathBuf>, HarnessError> {
    if !workspace_root.exists() {
        return Ok(None);
    }

    let canonical_ws = fs::canonicalize(workspace_root).map_err(|err| {
        HarnessError::Io(format!(
            "failed to canonicalize workspace_root {}: {err}",
            workspace_root.display()
        ))
    })?;
    let dir = workspace_harnesses_dir(workspace_root);
    let exists = verify_nearest_existing_ancestor_in_workspace(
        &canonical_ws,
        &dir,
        "workspace harnesses directory",
    )?;
    if !exists {
        return Ok(None);
    }

    let canonical_dir = fs::canonicalize(&dir).map_err(|err| {
        HarnessError::PathDenied(format!(
            "failed to canonicalize harnesses dir {}: {err}",
            dir.display()
        ))
    })?;
    if !canonical_dir.starts_with(&canonical_ws) {
        return Err(HarnessError::PathDenied(
            "workspace harnesses directory escapes workspace boundary".to_owned(),
        ));
    }
    if !canonical_dir.is_dir() {
        return Err(HarnessError::InvalidConfig(
            "workspace harnesses path is not a directory".to_owned(),
        ));
    }

    Ok(Some(strip_windows_verbatim_prefix(canonical_dir)))
}

/// 書き込み用にワークスペース固有ハーネス格納ディレクトリを安全に作成・検証する。
fn ensure_confined_harnesses_dir(workspace_root: &Path) -> Result<PathBuf, HarnessError> {
    let canonical_ws = fs::canonicalize(workspace_root).map_err(|err| {
        HarnessError::Io(format!(
            "failed to canonicalize workspace_root {}: {err}",
            workspace_root.display()
        ))
    })?;
    let dir = workspace_harnesses_dir(workspace_root);
    let _ = verify_nearest_existing_ancestor_in_workspace(
        &canonical_ws,
        &dir,
        "workspace harnesses directory",
    )?;

    fs::create_dir_all(&dir)
        .map_err(|err| HarnessError::Io(format!("failed to create harnesses directory: {err}")))?;

    let canonical_dir = fs::canonicalize(&dir).map_err(|err| {
        HarnessError::Io(format!(
            "failed to canonicalize harnesses dir {}: {err}",
            dir.display()
        ))
    })?;
    if !canonical_dir.starts_with(&canonical_ws) {
        return Err(HarnessError::PathDenied(
            "workspace harnesses directory escapes workspace boundary".to_owned(),
        ));
    }
    if !canonical_dir.is_dir() {
        return Err(HarnessError::InvalidConfig(
            "workspace harnesses path is not a directory".to_owned(),
        ));
    }

    Ok(strip_windows_verbatim_prefix(canonical_dir))
}

/// ワークスペース配下のサブディレクトリ基準で実在ファイルを解決する。
///
/// サブディレクトリ自身および対象ファイルの双方が `canonicalize(workspace_root)` 配下に
/// 閉じ込められていることを強制検証する（シンボリックリンク脱出を拒否）。
pub(crate) fn resolve_confined_existing_file_in_workspace(
    workspace_root: &Path,
    sub_dir: &Path,
    rel_path: &str,
    field_name: &str,
) -> Result<Option<PathBuf>, HarnessError> {
    validate_relative_confined_path(rel_path, field_name)?;

    if !workspace_root.exists() {
        return Ok(None);
    }

    let canonical_ws = fs::canonicalize(workspace_root).map_err(|err| {
        HarnessError::Io(format!(
            "failed to canonicalize workspace_root {}: {err}",
            workspace_root.display()
        ))
    })?;

    let base_dir = if sub_dir.is_absolute() {
        sub_dir.to_path_buf()
    } else {
        workspace_root.join(sub_dir)
    };
    let base_exists =
        verify_nearest_existing_ancestor_in_workspace(&canonical_ws, &base_dir, field_name)?;
    if !base_exists {
        return Ok(None);
    }

    let canonical_base = fs::canonicalize(&base_dir).map_err(|err| {
        HarnessError::PathDenied(format!(
            "failed to canonicalize base dir for {field_name}: {err}"
        ))
    })?;
    if !canonical_base.starts_with(&canonical_ws) {
        return Err(HarnessError::PathDenied(format!(
            "{field_name} base directory escapes workspace boundary"
        )));
    }

    let candidate = canonical_base.join(rel_path);
    match fs::symlink_metadata(&candidate) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(HarnessError::Io(format!(
                "failed to inspect {field_name} {}: {err}",
                candidate.display()
            )));
        }
    }

    let canonical_candidate = fs::canonicalize(&candidate).map_err(|err| {
        HarnessError::PathDenied(format!(
            "failed to canonicalize {field_name} {}: {err}",
            candidate.display()
        ))
    })?;

    if !canonical_candidate.starts_with(&canonical_base)
        || !canonical_candidate.starts_with(&canonical_ws)
    {
        return Err(HarnessError::PathDenied(format!(
            "{field_name} escapes allowed directory: {rel_path:?}"
        )));
    }

    if !canonical_candidate.is_file() {
        return Err(HarnessError::InvalidConfig(format!(
            "{field_name} is not a regular file: {rel_path:?}"
        )));
    }

    Ok(Some(strip_windows_verbatim_prefix(canonical_candidate)))
}

/// ベースディレクトリ配下へ閉じ込めた実在ファイルパスを解決する（シンボリックリンク脱出も拒否）。
pub(crate) fn resolve_confined_existing_file(
    base_dir: &Path,
    rel_path: &str,
    field_name: &str,
) -> Result<Option<PathBuf>, HarnessError> {
    resolve_confined_existing_file_in_workspace(base_dir, base_dir, rel_path, field_name)
}

/// ハーネス設定の包括バリデーションを行い、非致命的警告一覧を返す。
pub fn validate_harness_config(
    config: &HarnessConfig,
    workspace_root: Option<&Path>,
) -> Result<Vec<String>, HarnessError> {
    let mut warnings = Vec::new();

    if config.schema_version != SUPPORTED_HARNESS_SCHEMA_VERSION {
        return Err(HarnessError::InvalidConfig(format!(
            "unsupported schema_version {} (expected {})",
            config.schema_version, SUPPORTED_HARNESS_SCHEMA_VERSION
        )));
    }

    validate_harness_name(&config.name)?;

    // 軸 1: プロンプト参照ファイル閉じ込め検査
    if let Some(base_file) = config.prompt.base_prompt_file.as_deref() {
        validate_relative_confined_path(base_file, "prompt.base_prompt_file")?;
    }
    for (idx, rule_file) in config.prompt.workspace_rules_files.iter().enumerate() {
        let field = format!("prompt.workspace_rules_files[{idx}]");
        validate_relative_confined_path(rule_file, &field)?;
        if let Some(ws) = workspace_root
            && resolve_confined_existing_file(ws, rule_file, &field)?.is_none()
        {
            warnings.push(format!(
                "workspace rules file does not exist yet: {rule_file}"
            ));
        }
    }

    // 軸 2: コンテキスト設定検査
    if let Some(summary_file) = config.context.summary_prompt_file.as_deref() {
        validate_relative_confined_path(summary_file, "context.summary_prompt_file")?;
    }
    for (idx, pinned) in config.context.pinned_files.iter().enumerate() {
        let field = format!("context.pinned_files[{idx}]");
        validate_relative_confined_path(pinned, &field)?;
        glob::Pattern::new(pinned).map_err(|err| {
            HarnessError::InvalidConfig(format!("invalid glob in {field} ({pinned:?}): {err}"))
        })?;
    }

    // 軸 4: 承認ポリシー・予算検査
    if config.policy.budget.max_turns == Some(0) {
        return Err(HarnessError::InvalidConfig(
            "policy.budget.max_turns must be greater than 0".to_owned(),
        ));
    }
    if config.policy.budget.max_input_tokens == Some(0) {
        return Err(HarnessError::InvalidConfig(
            "policy.budget.max_input_tokens must be greater than 0".to_owned(),
        ));
    }
    if let Some(max_cost) = config.policy.budget.max_cost_usd
        && (!max_cost.is_finite() || max_cost <= 0.0)
    {
        return Err(HarnessError::InvalidConfig(format!(
            "policy.budget.max_cost_usd must be a finite positive number: {max_cost}"
        )));
    }

    for (idx, rule) in config.policy.rules.iter().enumerate() {
        if rule.tool.trim().is_empty() {
            return Err(HarnessError::InvalidConfig(format!(
                "policy.rules[{idx}].tool must not be empty"
            )));
        }
        glob::Pattern::new(&rule.tool).map_err(|err| {
            HarnessError::InvalidConfig(format!(
                "invalid tool pattern in policy.rules[{idx}].tool ({:?}): {err}",
                rule.tool
            ))
        })?;
        if let Some(re) = rule.command_regex.as_deref() {
            regex::Regex::new(re).map_err(|err| {
                HarnessError::InvalidConfig(format!(
                    "invalid regex in policy.rules[{idx}].command_regex ({re:?}): {err}"
                ))
            })?;
        }
        if let Some(pat) = rule.path_glob.as_deref() {
            glob::Pattern::new(pat).map_err(|err| {
                HarnessError::InvalidConfig(format!(
                    "invalid glob in policy.rules[{idx}].path_glob ({pat:?}): {err}"
                ))
            })?;
        }
    }

    // 軸 5: 6 ライフサイクルフック検査
    let hook_entries: [(&str, Option<&HookSpec>); 6] = [
        (
            "hooks.on_session_start",
            config.hooks.on_session_start.as_ref(),
        ),
        ("hooks.pre_model_call", config.hooks.pre_model_call.as_ref()),
        ("hooks.pre_tool_use", config.hooks.pre_tool_use.as_ref()),
        ("hooks.post_tool_use", config.hooks.post_tool_use.as_ref()),
        ("hooks.pre_compact", config.hooks.pre_compact.as_ref()),
        ("hooks.on_stop_check", config.hooks.on_stop_check.as_ref()),
    ];
    for (field, spec_opt) in hook_entries {
        if let Some(spec) = spec_opt {
            validate_hook_spec(spec, field)?;
        }
    }

    // 軸 6: モデルルート検査
    validate_models_axis(&config.models)?;

    // 軸 7: ワークフロー DAG・認証境界検査
    if let Some(workflow) = config.workflow.as_ref() {
        DagPlan::validate(workflow)?;
    }

    Ok(warnings)
}

fn validate_hook_spec(spec: &HookSpec, field: &str) -> Result<(), HarnessError> {
    let trimmed = spec.executable.trim();
    if trimmed.is_empty() {
        return Err(HarnessError::InvalidConfig(format!(
            "{field}.executable must not be empty"
        )));
    }
    let exec_path = Path::new(trimmed);
    if exec_path.is_absolute()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || has_windows_drive_prefix(trimmed)
    {
        if trimmed.split(['/', '\\']).any(|seg| seg == "..")
            || exec_path
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(HarnessError::InvalidConfig(format!(
                "{field}.executable must not contain parent directory traversal: {:?}",
                spec.executable
            )));
        }
    } else {
        validate_relative_confined_path(trimmed, &format!("{field}.executable"))?;
    }
    if spec.timeout_ms == 0 {
        return Err(HarnessError::InvalidConfig(format!(
            "{field}.timeout_ms must be greater than 0"
        )));
    }
    if spec.max_output_bytes == 0 {
        return Err(HarnessError::InvalidConfig(format!(
            "{field}.max_output_bytes must be greater than 0"
        )));
    }
    Ok(())
}

fn validate_models_axis(models: &ModelsAxisConfig) -> Result<(), HarnessError> {
    validate_model_route(&models.primary, "models.primary")?;
    if let Some(compactor) = models.compactor.as_ref() {
        validate_model_route(compactor, "models.compactor")?;
    }
    for (role, route) in &models.roles {
        if role.trim().is_empty() {
            return Err(HarnessError::InvalidConfig(
                "models.roles key must not be empty".to_owned(),
            ));
        }
        validate_model_route(route, &format!("models.roles.{role}"))?;
    }
    Ok(())
}

fn validate_model_route(
    route: &nexum_contracts::ModelRouteSpec,
    field: &str,
) -> Result<(), HarnessError> {
    if route.provider_id.trim().is_empty() {
        return Err(HarnessError::InvalidConfig(format!(
            "{field}.provider_id must not be empty"
        )));
    }
    if route.model_id.trim().is_empty() {
        return Err(HarnessError::InvalidConfig(format!(
            "{field}.model_id must not be empty"
        )));
    }
    if let Some(temp) = route.temperature
        && (!temp.is_finite() || temp < 0.0)
    {
        return Err(HarnessError::InvalidConfig(format!(
            "{field}.temperature must be a finite non-negative number: {temp}"
        )));
    }
    Ok(())
}

/// ハーネス設定から `HarnessSummary` を生成する。
pub fn build_harness_summary(
    config: &HarnessConfig,
    scope: HarnessScope,
    file_path: Option<String>,
    updated_at_ms: Option<u64>,
) -> HarnessSummary {
    let mut roles = BTreeSet::new();
    for role in config.prompt.roles.keys() {
        roles.insert(role.clone());
    }
    for role in config.tools.roles.keys() {
        roles.insert(role.clone());
    }
    for role in config.models.roles.keys() {
        roles.insert(role.clone());
    }

    HarnessSummary {
        name: config.name.clone(),
        display_name: if config.display_name.trim().is_empty() {
            config.name.clone()
        } else {
            config.display_name.clone()
        },
        description: config.description.clone(),
        scope,
        has_workflow: config.workflow.is_some(),
        roles: roles.into_iter().collect(),
        file_path,
        updated_at_ms,
    }
}

/// 組み込みプリセットとワークスペース固有ハーネス定義を統合管理するリポジトリ。
#[derive(Debug, Clone)]
pub struct HarnessRepository {
    workspace_root: Option<PathBuf>,
}

impl HarnessRepository {
    /// 新しいリポジトリインスタンスを生成する。
    pub fn new(workspace_root: Option<PathBuf>) -> Self {
        Self { workspace_root }
    }

    /// 組み込み + ワークスペース固有ハーネス一覧を返す（同名ワークスペース定義が組み込みを上書き）。
    pub fn list(&self) -> Result<Vec<HarnessSummary>, HarnessError> {
        let mut by_name: BTreeMap<String, HarnessSummary> = BTreeMap::new();

        let builtin = load_builtin_default_harness();
        by_name.insert(
            builtin.name.clone(),
            build_harness_summary(&builtin, HarnessScope::Builtin, None, None),
        );

        if let Some(ws_root) = self.workspace_root.as_deref()
            && let Some(dir) = resolve_confined_harnesses_dir(ws_root)?
        {
            let entries = fs::read_dir(&dir)
                .map_err(|err| HarnessError::Io(format!("failed to read harnesses dir: {err}")))?;
            for entry in entries {
                let entry = entry.map_err(|err| {
                    HarnessError::Io(format!("failed to read harness dir entry: {err}"))
                })?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if validate_harness_name(stem).is_err() {
                    continue;
                }
                let rel_in_dir = format!("{stem}.toml");
                let safe_path = match resolve_confined_existing_file_in_workspace(
                    ws_root,
                    &dir,
                    &rel_in_dir,
                    "harness",
                ) {
                    Ok(Some(p)) => p,
                    Ok(None) | Err(HarnessError::InvalidConfig(_)) => continue,
                    Err(err) => return Err(err),
                };
                let raw = fs::read_to_string(&safe_path).map_err(|err| {
                    HarnessError::Io(format!("failed to read harness {stem}: {err}"))
                })?;
                let mut config: HarnessConfig = toml::from_str(&raw).map_err(|err| {
                    HarnessError::InvalidConfig(format!(
                        "failed to parse workspace harness {stem}.toml: {err}"
                    ))
                })?;
                if config.name.is_empty() {
                    config.name = stem.to_owned();
                }
                let rel_path = format!("{}/harnesses/{stem}.toml", workspace_config_dir_name());
                let updated_at_ms = file_mtime_ms(&safe_path);
                by_name.insert(
                    stem.to_owned(),
                    build_harness_summary(
                        &config,
                        HarnessScope::Workspace,
                        Some(rel_path),
                        updated_at_ms,
                    ),
                );
            }
        }

        Ok(by_name.into_values().collect())
    }

    /// 指定名のハーネスを読み込む（ワークスペース定義を優先し、無ければ組み込みへフォールバック）。
    pub fn get(&self, name: &str) -> Result<LoadedHarness, HarnessError> {
        validate_harness_name(name)?;

        if let Some(ws_root) = self.workspace_root.as_deref() {
            let dir = workspace_harnesses_dir(ws_root);
            let rel_in_dir = format!("{name}.toml");
            if let Some(file_path) =
                resolve_confined_existing_file_in_workspace(ws_root, &dir, &rel_in_dir, "harness")?
            {
                let raw_toml = fs::read_to_string(&file_path)
                    .map_err(|err| HarnessError::Io(format!("failed to read harness: {err}")))?;
                let mut config: HarnessConfig = toml::from_str(&raw_toml).map_err(|err| {
                    HarnessError::InvalidConfig(format!("invalid harness TOML ({name}): {err}"))
                })?;
                if config.name.is_empty() {
                    config.name = name.to_owned();
                }
                let rel_display = format!("{}/harnesses/{name}.toml", workspace_config_dir_name());
                let updated_at_ms = file_mtime_ms(&file_path);
                let summary = build_harness_summary(
                    &config,
                    HarnessScope::Workspace,
                    Some(rel_display),
                    updated_at_ms,
                );
                return Ok(LoadedHarness {
                    summary,
                    config,
                    raw_toml,
                });
            }
        }

        let builtin = load_builtin_default_harness();
        if builtin.name == name {
            let summary = build_harness_summary(&builtin, HarnessScope::Builtin, None, None);
            return Ok(LoadedHarness {
                summary,
                config: builtin,
                raw_toml: builtin_default_harness_toml().to_owned(),
            });
        }

        Err(HarnessError::InvalidConfig(format!(
            "harness not found: {name}"
        )))
    }

    /// ハーネス定義を検証・正規化し、`validate_only == false` の場合はワークスペースへアトミック保存する。
    pub fn save(
        &self,
        name: &str,
        source: &HarnessSaveSource,
        validate_only: bool,
    ) -> Result<SavedHarness, HarnessError> {
        validate_harness_name(name)?;

        let mut config = match source {
            HarnessSaveSource::Config { config } => (**config).clone(),
            HarnessSaveSource::RawToml { raw_toml } => toml::from_str::<HarnessConfig>(raw_toml)
                .map_err(|err| {
                    HarnessError::InvalidConfig(format!("failed to parse harness TOML: {err}"))
                })?,
        };

        if config.name.trim().is_empty() {
            config.name = name.to_owned();
        } else if config.name != name {
            return Err(HarnessError::InvalidConfig(format!(
                "harness name mismatch: parameter is {name:?}, config.name is {:?}",
                config.name
            )));
        }

        let warnings = validate_harness_config(&config, self.workspace_root.as_deref())?;
        let normalized_toml = toml::to_string_pretty(&config)
            .map_err(|err| {
                HarnessError::InvalidConfig(format!("failed to serialize harness TOML: {err}"))
            })?
            .replace("\r\n", "\n");

        let rel_display = format!("{}/harnesses/{name}.toml", workspace_config_dir_name());

        let updated_at_ms = if validate_only {
            None
        } else {
            let ws_root = self.workspace_root.as_deref().ok_or_else(|| {
                HarnessError::InvalidConfig(
                    "workspace_root is required to save a workspace harness".to_owned(),
                )
            })?;
            let dir = ensure_confined_harnesses_dir(ws_root)?;

            let target_path = dir.join(format!("{name}.toml"));
            if let Ok(meta) = fs::symlink_metadata(&target_path)
                && meta.file_type().is_symlink()
            {
                return Err(HarnessError::PathDenied(format!(
                    "harness target path must not be a symlink: {name}.toml"
                )));
            }
            let tmp_path = dir.join(format!(".{name}.{}.tmp", new_id("tmp")));
            fs::write(&tmp_path, normalized_toml.as_bytes()).map_err(|err| {
                HarnessError::Io(format!("failed to write temporary harness file: {err}"))
            })?;
            if let Err(err) = fs::rename(&tmp_path, &target_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(HarnessError::Io(format!(
                    "failed to atomically replace harness file: {err}"
                )));
            }
            file_mtime_ms(&target_path)
        };

        let summary = build_harness_summary(
            &config,
            HarnessScope::Workspace,
            Some(rel_display),
            updated_at_ms,
        );

        Ok(SavedHarness {
            summary,
            config,
            raw_toml: normalized_toml,
            warnings,
        })
    }

    /// ワークスペース固有のハーネス定義を削除する（組み込みのみの場合は削除不可として `Ok(false)`）。
    pub fn delete(&self, name: &str) -> Result<bool, HarnessError> {
        validate_harness_name(name)?;

        let ws_root = self.workspace_root.as_deref().ok_or_else(|| {
            HarnessError::InvalidConfig(
                "workspace_root is required to delete a workspace harness".to_owned(),
            )
        })?;
        let dir = workspace_harnesses_dir(ws_root);
        let rel_in_dir = format!("{name}.toml");
        let Some(file_path) =
            resolve_confined_existing_file_in_workspace(ws_root, &dir, &rel_in_dir, "harness")?
        else {
            return Ok(false);
        };

        fs::remove_file(&file_path)
            .map_err(|err| HarnessError::Io(format!("failed to delete harness file: {err}")))?;
        Ok(true)
    }
}

fn file_mtime_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .and_then(|dur| u64::try_from(dur.as_millis()).ok())
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

pub(crate) fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ハーネス名検証が安全な名前のみ許可しトラバーサルと予約名を拒否する() {
        for ok in ["default", "a", "my-harness_01", "x0"] {
            assert!(validate_harness_name(ok).is_ok(), "expected ok: {ok}");
        }
        for bad in [
            "",
            "-leading",
            "_leading",
            "Upper",
            "../evil",
            "a/b",
            "a\\b",
            "con",
            "nul",
            "com1",
            "lpt9",
            &"a".repeat(64),
        ] {
            assert!(validate_harness_name(bad).is_err(), "expected err: {bad}");
        }
    }
}

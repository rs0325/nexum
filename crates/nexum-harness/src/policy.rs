//! 軸 4: 承認ポリシー評価（Deny 優先・`ApproveAlways` キャッシュ）および予算サーキットブレーカー。

use std::collections::HashSet;

use nexum_contracts::{
    BudgetPolicyConfig, PermissionMode, PolicyAxisConfig, PolicyDecision, PolicyRule,
    PolicyTargetKind,
};

use crate::ports::HarnessError;

/// ポリシー評価への入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluationInput<'a> {
    pub tool: &'a str,
    pub target_kind: PolicyTargetKind,
    pub command: Option<&'a str>,
    pub path: Option<&'a str>,
}

/// ポリシー評価結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluationResult {
    pub decision: PolicyDecision,
    pub reason: Option<String>,
    pub matched_rule_index: Option<usize>,
    pub via_approve_always: bool,
}

#[derive(Debug, Clone)]
struct CompiledPolicyRule {
    rule: PolicyRule,
    tool_pattern: glob::Pattern,
    command_regex: Option<regex::Regex>,
    path_glob: Option<glob::Pattern>,
}

impl CompiledPolicyRule {
    fn compile(rule: PolicyRule) -> Result<Self, HarnessError> {
        let tool_pattern = glob::Pattern::new(&rule.tool).map_err(|err| {
            HarnessError::InvalidConfig(format!(
                "invalid policy tool pattern {:?}: {err}",
                rule.tool
            ))
        })?;
        let command_regex = match rule.command_regex.as_deref() {
            Some(re) => Some(regex::Regex::new(re).map_err(|err| {
                HarnessError::InvalidConfig(format!("invalid policy command_regex {re:?}: {err}"))
            })?),
            None => None,
        };
        let path_glob = match rule.path_glob.as_deref() {
            Some(pat) => {
                let normalized_pat = normalize_policy_path(pat);
                Some(glob::Pattern::new(&normalized_pat).map_err(|err| {
                    HarnessError::InvalidConfig(format!("invalid policy path_glob {pat:?}: {err}"))
                })?)
            }
            None => None,
        };

        Ok(Self {
            rule,
            tool_pattern,
            command_regex,
            path_glob,
        })
    }

    fn matches(&self, input: &PolicyEvaluationInput<'_>) -> bool {
        if !self.tool_pattern.matches(input.tool) {
            return false;
        }

        if self.rule.target_kind != PolicyTargetKind::Any
            && self.rule.target_kind != input.target_kind
        {
            return false;
        }

        if let Some(re) = self.command_regex.as_ref() {
            let Some(cmd) = input.command else {
                return false;
            };
            if !re.is_match(cmd) {
                return false;
            }
        }

        if let Some(pat) = self.path_glob.as_ref() {
            let Some(raw_path) = input.path else {
                return false;
            };
            let normalized = normalize_policy_path(raw_path);
            if !pat.matches(&normalized) {
                return false;
            }
        }

        true
    }
}

/// 承認ポリシー評価器。
///
/// 評価優先順位:
/// 1. 1 件でも一致する `PolicyDecision::Deny` ルールがあれば即座に `Deny`（`ApproveAlways` より常に優先）
/// 2. 宣言順で最初に一致した非 `Deny` ルール（未一致時は `default_decision`）を仮決定とする
/// 3. 仮決定が `PolicyDecision::Ask` の場合のみ、セッション内 `ApproveAlways` キャッシュを参照して `Allow` へ昇格する
///    （`default_decision == Deny` をキャッシュでバイパスせず、明示 `Allow` の `matched_rule_index` も保持する）
#[derive(Debug, Clone)]
pub struct PolicyEvaluator {
    default_decision: PolicyDecision,
    rules: Vec<CompiledPolicyRule>,
    approve_always_keys: HashSet<String>,
}

impl PolicyEvaluator {
    /// ポリシー設定を事前コンパイルして評価器を構築する。
    pub fn new(config: PolicyAxisConfig) -> Result<Self, HarnessError> {
        let mut rules = Vec::with_capacity(config.rules.len());
        for rule in config.rules {
            rules.push(CompiledPolicyRule::compile(rule)?);
        }
        Ok(Self {
            default_decision: config.default_decision,
            rules,
            approve_always_keys: HashSet::new(),
        })
    }

    /// ツール名をキャッシュキーとして評価する。
    pub fn evaluate(&self, input: &PolicyEvaluationInput<'_>) -> PolicyEvaluationResult {
        self.evaluate_with_key(input, input.tool)
    }

    /// 明示的な `ApproveAlways` キャッシュキーを指定して評価する。
    pub fn evaluate_with_key(
        &self,
        input: &PolicyEvaluationInput<'_>,
        tool_key: &str,
    ) -> PolicyEvaluationResult {
        // 1. Deny-overrides-all（ApproveAlways より常に優先）
        for (idx, compiled) in self.rules.iter().enumerate() {
            if compiled.rule.decision == PolicyDecision::Deny && compiled.matches(input) {
                return PolicyEvaluationResult {
                    decision: PolicyDecision::Deny,
                    reason: compiled.rule.reason.clone(),
                    matched_rule_index: Some(idx),
                    via_approve_always: false,
                };
            }
        }

        // 2. 宣言順で非 Deny ルールを評価し、未一致時は default_decision を仮決定とする
        let mut provisional = PolicyEvaluationResult {
            decision: self.default_decision,
            reason: None,
            matched_rule_index: None,
            via_approve_always: false,
        };
        for (idx, compiled) in self.rules.iter().enumerate() {
            if compiled.rule.decision != PolicyDecision::Deny && compiled.matches(input) {
                provisional = PolicyEvaluationResult {
                    decision: compiled.rule.decision,
                    reason: compiled.rule.reason.clone(),
                    matched_rule_index: Some(idx),
                    via_approve_always: false,
                };
                break;
            }
        }

        // 3. 仮決定が Ask の場合のみ ApproveAlways キャッシュを参照して Allow へ昇格
        if provisional.decision == PolicyDecision::Ask && self.is_approved_always(tool_key) {
            return PolicyEvaluationResult {
                decision: PolicyDecision::Allow,
                reason: Some(format!("approved always for {tool_key}")),
                matched_rule_index: provisional.matched_rule_index,
                via_approve_always: true,
            };
        }

        provisional
    }

    /// セッション内 `ApproveAlways` キャッシュへキーを登録する。
    pub fn record_approve_always(&mut self, tool_key: impl Into<String>) {
        self.approve_always_keys.insert(tool_key.into());
    }

    /// 指定キーがセッション内 `ApproveAlways` キャッシュに登録済みか返す。
    pub fn is_approved_always(&self, tool_key: &str) -> bool {
        self.approve_always_keys.contains(tool_key)
    }
}

/// 予算上限超過の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetLimitKind {
    MaxTurns,
    MaxInputTokens,
    MaxCostUsd,
}

/// 予算上限超過時の詳細情報（`AttentionKind::StageOrBudgetGate` 起票用）。
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetExceededInfo {
    pub kind: BudgetLimitKind,
    pub current: f64,
    pub limit: f64,
    pub message: String,
}

/// セッション単位の予算サーキットブレーカー。
#[derive(Debug, Clone)]
pub struct BudgetTracker {
    initial_config: BudgetPolicyConfig,
    effective_config: BudgetPolicyConfig,
    limits_disabled: bool,
    turns: u32,
    input_tokens: u64,
    cost_usd: f64,
}

impl BudgetTracker {
    /// 予算設定からトラッカーを初期化する。
    pub fn new(config: BudgetPolicyConfig) -> Self {
        Self {
            initial_config: config.clone(),
            effective_config: config,
            limits_disabled: false,
            turns: 0,
            input_tokens: 0,
            cost_usd: 0.0,
        }
    }

    /// 1 ターン（モデル呼び出し）完了を記録する。
    pub fn record_turn(&mut self) {
        self.turns = self.turns.saturating_add(1);
    }

    /// 入力トークン数と推定コスト（USD）を累積加算する。
    pub fn record_usage(&mut self, input_tokens: u64, cost_usd: f64) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        if cost_usd.is_finite() && cost_usd > 0.0 {
            self.cost_usd += cost_usd;
        }
    }

    /// 各モデル呼び出し直前に予算上限到達を検査する。
    pub fn check_before_model_call(&self) -> Option<BudgetExceededInfo> {
        if self.limits_disabled {
            return None;
        }

        if let Some(limit) = self.effective_config.max_turns
            && self.turns >= limit
        {
            return Some(BudgetExceededInfo {
                kind: BudgetLimitKind::MaxTurns,
                current: f64::from(self.turns),
                limit: f64::from(limit),
                message: format!("turn budget reached ({}/{})", self.turns, limit),
            });
        }

        if let Some(limit) = self.effective_config.max_input_tokens
            && self.input_tokens >= limit
        {
            return Some(BudgetExceededInfo {
                kind: BudgetLimitKind::MaxInputTokens,
                current: self.input_tokens as f64,
                limit: limit as f64,
                message: format!(
                    "input token budget reached ({}/{})",
                    self.input_tokens, limit
                ),
            });
        }

        if let Some(limit) = self.effective_config.max_cost_usd
            && (!limit.is_finite() || self.cost_usd >= limit)
        {
            return Some(BudgetExceededInfo {
                kind: BudgetLimitKind::MaxCostUsd,
                current: self.cost_usd,
                limit,
                message: if !limit.is_finite() {
                    format!("cost budget limit is invalid/non-finite ({limit})")
                } else {
                    format!("cost budget reached (${:.4}/${:.4})", self.cost_usd, limit)
                },
            });
        }

        None
    }

    /// ユーザー承認 (`Approve`) 時に各上限を現在値から確実に初期 1 ウィンドウ分延長する。
    pub fn extend_window(&mut self) {
        if let (Some(eff), Some(init)) = (
            self.effective_config.max_turns.as_mut(),
            self.initial_config.max_turns,
        ) {
            *eff = (*eff).max(self.turns).saturating_add(init);
        }
        if let (Some(eff), Some(init)) = (
            self.effective_config.max_input_tokens.as_mut(),
            self.initial_config.max_input_tokens,
        ) {
            *eff = (*eff).max(self.input_tokens).saturating_add(init);
        }
        if let (Some(eff), Some(init)) = (
            self.effective_config.max_cost_usd.as_mut(),
            self.initial_config.max_cost_usd,
        ) && eff.is_finite()
            && init.is_finite()
        {
            *eff = eff.max(self.cost_usd) + init;
        }
    }

    /// ユーザー常時承認 (`ApproveAlways`) 時に該当セッションの予算上限を解除する。
    pub fn disable_limits(&mut self) {
        self.limits_disabled = true;
    }

    /// 現在の累積ターン数を返す。
    pub fn turns(&self) -> u32 {
        self.turns
    }

    /// 現在の累積入力トークン数を返す。
    pub fn input_tokens(&self) -> u64 {
        self.input_tokens
    }

    /// 現在の累積推定コスト（USD）を返す。
    pub fn cost_usd(&self) -> f64 {
        self.cost_usd
    }

    /// 現在の有効上限設定を返す。
    pub fn effective_limits(&self) -> &BudgetPolicyConfig {
        &self.effective_config
    }

    /// 予算上限が解除済みか返す。
    pub fn is_limits_disabled(&self) -> bool {
        self.limits_disabled
    }
}

/// `PolicyEvaluator` の判定結果へセッションの `PermissionMode` を合成する。
///
/// セキュリティ原則:
/// - `PolicyDecision::Deny`（明示的な拒否ルール）はどのモードでも絶対に緩和しない。
/// - ワークスペース外パストラバーサル防御・OS キーリング秘密防御は `tools.rs` / `driver.rs` 側で
///   独立して強制されるため、`FullAccess` でも安全境界は維持される。
pub fn apply_permission_mode(
    mode: PermissionMode,
    base: PolicyEvaluationResult,
    input: &PolicyEvaluationInput<'_>,
) -> PolicyEvaluationResult {
    // 明示的 Deny は常に最優先（FullAccess を含め全モードで維持）
    if base.decision == PolicyDecision::Deny {
        return base;
    }

    // 非破壊の確認タスク起票ツールは明示的 Deny がない限り全モードで常に許可する
    if base.decision == PolicyDecision::Ask && input.tool.eq_ignore_ascii_case("inbox_task") {
        return PolicyEvaluationResult {
            decision: PolicyDecision::Allow,
            reason: Some("non-destructive tool 'inbox_task' is always allowed".to_owned()),
            matched_rule_index: base.matched_rule_index,
            via_approve_always: false,
        };
    }

    match mode {
        PermissionMode::ApprovalRequired => base,
        PermissionMode::Plan => {
            if is_plan_mode_allowed_read_tool(input.tool) {
                PolicyEvaluationResult {
                    decision: PolicyDecision::Allow,
                    reason: base.reason.or_else(|| {
                        Some(format!(
                            "read-only tool '{}' allowed in Plan mode",
                            input.tool
                        ))
                    }),
                    matched_rule_index: base.matched_rule_index,
                    via_approve_always: base.via_approve_always,
                }
            } else {
                PolicyEvaluationResult {
                    decision: PolicyDecision::Deny,
                    reason: Some(format!(
                        "tool '{}' is blocked in Plan mode (read-only)",
                        input.tool
                    )),
                    matched_rule_index: base.matched_rule_index,
                    via_approve_always: false,
                }
            }
        }
        PermissionMode::AutoEdit => {
            if base.decision == PolicyDecision::Ask && is_harness_file_edit_tool(input.tool) {
                PolicyEvaluationResult {
                    decision: PolicyDecision::Allow,
                    reason: Some(format!(
                        "file edit tool '{}' auto-approved in AutoEdit mode",
                        input.tool
                    )),
                    matched_rule_index: base.matched_rule_index,
                    via_approve_always: false,
                }
            } else {
                base
            }
        }
        PermissionMode::Auto => {
            if base.decision == PolicyDecision::Ask && !is_dangerous_harness_input(input) {
                PolicyEvaluationResult {
                    decision: PolicyDecision::Allow,
                    reason: Some(format!("tool '{}' auto-approved in Auto mode", input.tool)),
                    matched_rule_index: base.matched_rule_index,
                    via_approve_always: false,
                }
            } else {
                base
            }
        }
        PermissionMode::FullAccess => {
            if base.decision == PolicyDecision::Ask {
                PolicyEvaluationResult {
                    decision: PolicyDecision::Allow,
                    reason: Some(format!(
                        "tool '{}' auto-approved in FullAccess mode",
                        input.tool
                    )),
                    matched_rule_index: base.matched_rule_index,
                    via_approve_always: false,
                }
            } else {
                base
            }
        }
    }
}

fn is_harness_file_edit_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "fs_edit" | "write_file" | "edit_file" | "create_file" | "apply_patch"
    )
}

fn is_plan_mode_allowed_read_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "fs_read" | "fs_list" | "code_search" | "ask_user" | "inbox_task" | "nexum_db_schema"
    )
}

fn is_dangerous_harness_input(input: &PolicyEvaluationInput<'_>) -> bool {
    let Some(cmd) = input.command else {
        return false;
    };
    let trimmed = cmd.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return is_dangerous_json_value(&val);
    }
    is_dangerous_command_text(cmd)
}

fn extract_json_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            if !s.trim().is_empty() {
                out.push(s.clone());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                extract_json_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values() {
                extract_json_strings(val, out);
            }
        }
        _ => {}
    }
}

fn is_dangerous_json_value(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => is_dangerous_command_text(s),
        serde_json::Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if is_dangerous_json_value(item) {
                    return true;
                }
                extract_json_strings(item, &mut parts);
            }
            !parts.is_empty() && is_dangerous_command_text(&parts.join(" "))
        }
        serde_json::Value::Object(map) => {
            for val in map.values() {
                if is_dangerous_json_value(val) {
                    return true;
                }
            }
            let mut all_parts = Vec::new();
            extract_json_strings(value, &mut all_parts);
            !all_parts.is_empty() && is_dangerous_command_text(&all_parts.join(" "))
        }
        _ => false,
    }
}

fn normalize_command_whitespace(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn is_dangerous_command_text(raw: &str) -> bool {
    is_dangerous_command_text_inner(raw, 0)
}

fn is_dangerous_command_text_inner(raw: &str, depth: usize) -> bool {
    if depth > 2 {
        return false;
    }
    let normalized = normalize_command_whitespace(raw);
    if normalized.is_empty() {
        return false;
    }

    if has_pipe_to_shell(&normalized) {
        return true;
    }

    const PHRASE_PATTERNS: &[&str] = &[
        "git reset --hard",
        "dd if=",
        "drop database",
        "drop table",
        "truncate table",
        "del /s",
        "rmdir /s",
    ];
    if PHRASE_PATTERNS.iter().any(|pat| normalized.contains(pat)) {
        return true;
    }

    for segment in split_shell_segments(&normalized) {
        if is_dangerous_command_segment(&segment, depth) {
            return true;
        }
    }
    false
}

fn has_pipe_to_shell(normalized: &str) -> bool {
    let mut stages = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = normalized.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '|' {
            if i + 1 < chars.len() && chars[i + 1] == '|' {
                current.push_str("||");
                i += 2;
                continue;
            }
            stages.push(std::mem::take(&mut current));
        } else {
            current.push(chars[i]);
        }
        i += 1;
    }
    if !current.is_empty() {
        stages.push(current);
    }

    const DOWNLOADERS: &[&str] = &["curl", "wget"];
    const SHELLS: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "dash",
        "ksh",
        "fish",
        "pwsh",
        "powershell",
    ];

    for pair in stages.windows(2) {
        let prev_tokens: Vec<&str> = pair[0]
            .split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '\'' | '"' | '(' | ')' | ';')))
            .collect();
        if !prev_tokens.iter().any(|t| DOWNLOADERS.contains(t)) {
            continue;
        }
        if let Some(cmd) = first_command_token(&pair[1]) {
            let base = cmd.rsplit('/').next().unwrap_or(cmd);
            if SHELLS.contains(&base) {
                return true;
            }
        }
    }
    false
}

fn split_shell_segments(normalized: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = normalized.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == ';' || ch == '(' || ch == ')' || ch == '\n' {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 1;
            continue;
        }
        if (ch == '&' || ch == '|') && i + 1 < chars.len() && chars[i + 1] == ch {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 2;
            continue;
        }
        if ch == '|' || ch == '&' {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 1;
            continue;
        }
        current.push(ch);
        i += 1;
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

fn first_command_token(segment: &str) -> Option<&str> {
    for raw in segment.split_whitespace() {
        let tok = raw.trim_matches(|c| matches!(c, '\'' | '"'));
        if tok.is_empty() || tok == "env" {
            continue;
        }
        if tok.contains('=') && !tok.starts_with('-') {
            continue;
        }
        return Some(tok);
    }
    None
}

fn is_dangerous_command_segment(segment: &str, depth: usize) -> bool {
    let tokens: Vec<&str> = segment
        .split_whitespace()
        .map(|t| t.trim_matches(|c| matches!(c, '\'' | '"')))
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok == "env" || (tok.contains('=') && !tok.starts_with('-')) {
            idx += 1;
            continue;
        }
        break;
    }
    if idx >= tokens.len() {
        return false;
    }

    let cmd = tokens[idx].rsplit('/').next().unwrap_or(tokens[idx]);
    let rest = &tokens[idx + 1..];

    if matches!(
        cmd,
        "sudo" | "shutdown" | "reboot" | "poweroff" | "halt" | "format" | "mkfs"
    ) || cmd.starts_with("mkfs.")
    {
        return true;
    }

    if cmd == "rm" {
        let mut has_recursive = false;
        let mut has_force = false;
        for &arg in rest {
            if arg == "--" {
                break;
            }
            if arg == "--recursive" {
                has_recursive = true;
            } else if arg == "--force" {
                has_force = true;
            } else if let Some(short_flags) = arg.strip_prefix('-')
                && !short_flags.starts_with('-')
            {
                if short_flags.contains('r') {
                    has_recursive = true;
                }
                if short_flags.contains('f') {
                    has_force = true;
                }
            }
        }
        if has_recursive && has_force {
            return true;
        }
    }

    if cmd == "git" {
        let mut sub_idx = 0;
        while sub_idx < rest.len() {
            let arg = rest[sub_idx];
            if arg == "-c" || arg == "-C" || arg == "--git-dir" || arg == "--work-tree" {
                sub_idx += 2;
                continue;
            }
            if arg.starts_with('-') {
                sub_idx += 1;
                continue;
            }
            break;
        }
        if let Some(&subcmd) = rest.get(sub_idx) {
            let sub_args = &rest[sub_idx + 1..];
            if subcmd == "push" && sub_args.iter().any(|&a| a == "--force" || a == "-f") {
                return true;
            }
            if subcmd == "reset" && sub_args.contains(&"--hard") {
                return true;
            }
        }
    }

    if cmd == "chmod" {
        let has_recursive = rest.iter().any(|&a| {
            a == "--recursive"
                || a.strip_prefix('-')
                    .is_some_and(|s| !s.starts_with('-') && s.contains('r'))
        });
        let has_777 = rest
            .iter()
            .any(|&a| a == "777" || a == "0777" || a == "a+rwx");
        if has_recursive && has_777 {
            return true;
        }
    }

    if cmd == "remove-item" {
        let has_recurse = rest.iter().any(|&a| a == "-recurse" || a == "-r");
        let has_force = rest.iter().any(|&a| a == "-force" || a == "-fo");
        if has_recurse && has_force {
            return true;
        }
    }

    if matches!(
        cmd,
        "sh" | "bash" | "zsh" | "dash" | "fish" | "pwsh" | "powershell" | "cmd"
    ) && let Some(pos) = rest
        .iter()
        .position(|&a| a == "-c" || a == "/c" || a == "-command")
    {
        let inner = rest[pos + 1..].join(" ");
        if !inner.is_empty() && is_dangerous_command_text_inner(&inner, depth + 1) {
            return true;
        }
    }

    false
}

fn normalize_policy_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 予算トラッカーが延長と解除を正しく反映する() {
        let mut tracker = BudgetTracker::new(BudgetPolicyConfig {
            max_turns: Some(2),
            max_input_tokens: Some(1000),
            max_cost_usd: Some(0.5),
        });
        assert!(tracker.check_before_model_call().is_none());
        tracker.record_turn();
        tracker.record_turn();
        let exceeded = tracker.check_before_model_call().expect("exceeded");
        assert_eq!(exceeded.kind, BudgetLimitKind::MaxTurns);

        tracker.extend_window();
        assert!(tracker.check_before_model_call().is_none());
        assert_eq!(tracker.effective_limits().max_turns, Some(4));

        tracker.record_usage(5000, 10.0);
        assert!(tracker.check_before_model_call().is_some());

        tracker.disable_limits();
        assert!(tracker.check_before_model_call().is_none());
    }

    #[test]
    fn apply_permission_modeが全5モードでポリシー判定を正しく制御する() {
        let evaluator = PolicyEvaluator::new(PolicyAxisConfig {
            default_decision: PolicyDecision::Ask,
            rules: vec![
                PolicyRule {
                    tool: "fs_read".to_owned(),
                    target_kind: PolicyTargetKind::Any,
                    command_regex: None,
                    path_glob: Some("**".to_owned()),
                    decision: PolicyDecision::Allow,
                    reason: None,
                },
                PolicyRule {
                    tool: "shell_exec".to_owned(),
                    target_kind: PolicyTargetKind::Any,
                    command_regex: Some("^rm\\s+-rf".to_owned()),
                    path_glob: None,
                    decision: PolicyDecision::Deny,
                    reason: Some("destructive command denied".to_owned()),
                },
            ],
            budget: BudgetPolicyConfig::default(),
        })
        .expect("build evaluator");

        let read_in = PolicyEvaluationInput {
            tool: "fs_read",
            target_kind: PolicyTargetKind::Local,
            command: None,
            path: Some("README.md"),
        };
        let edit_in = PolicyEvaluationInput {
            tool: "fs_edit",
            target_kind: PolicyTargetKind::Local,
            command: None,
            path: Some("docs/spec.md"),
        };
        let shell_safe_in = PolicyEvaluationInput {
            tool: "shell_exec",
            target_kind: PolicyTargetKind::Local,
            command: Some("echo hello"),
            path: None,
        };
        let shell_sudo_in = PolicyEvaluationInput {
            tool: "shell_exec",
            target_kind: PolicyTargetKind::Local,
            command: Some("sudo apt update"),
            path: None,
        };
        let shell_deny_in = PolicyEvaluationInput {
            tool: "shell_exec",
            target_kind: PolicyTargetKind::Local,
            command: Some("rm -rf /tmp/x"),
            path: None,
        };

        // 1. ApprovalRequired: 既存ポリシーどおり
        assert_eq!(
            apply_permission_mode(
                PermissionMode::ApprovalRequired,
                evaluator.evaluate(&edit_in),
                &edit_in
            )
            .decision,
            PolicyDecision::Ask
        );
        assert_eq!(
            apply_permission_mode(
                PermissionMode::ApprovalRequired,
                evaluator.evaluate(&shell_safe_in),
                &shell_safe_in
            )
            .decision,
            PolicyDecision::Ask
        );

        // 2. Plan: 読み取り許可、編集・実行は Deny
        assert_eq!(
            apply_permission_mode(PermissionMode::Plan, evaluator.evaluate(&read_in), &read_in)
                .decision,
            PolicyDecision::Allow
        );
        let plan_edit =
            apply_permission_mode(PermissionMode::Plan, evaluator.evaluate(&edit_in), &edit_in);
        assert_eq!(plan_edit.decision, PolicyDecision::Deny);
        assert!(
            plan_edit
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("Plan"))
        );
        assert_eq!(
            apply_permission_mode(
                PermissionMode::Plan,
                evaluator.evaluate(&shell_safe_in),
                &shell_safe_in
            )
            .decision,
            PolicyDecision::Deny
        );

        // 3. AutoEdit: fs_edit 自動許可、shell_exec は Ask
        assert_eq!(
            apply_permission_mode(
                PermissionMode::AutoEdit,
                evaluator.evaluate(&edit_in),
                &edit_in
            )
            .decision,
            PolicyDecision::Allow
        );
        assert_eq!(
            apply_permission_mode(
                PermissionMode::AutoEdit,
                evaluator.evaluate(&shell_safe_in),
                &shell_safe_in
            )
            .decision,
            PolicyDecision::Ask
        );

        // 4. Auto: 通常コマンドは Allow、危険語（sudo）は Ask
        assert_eq!(
            apply_permission_mode(
                PermissionMode::Auto,
                evaluator.evaluate(&shell_safe_in),
                &shell_safe_in
            )
            .decision,
            PolicyDecision::Allow
        );
        assert_eq!(
            apply_permission_mode(
                PermissionMode::Auto,
                evaluator.evaluate(&shell_sudo_in),
                &shell_sudo_in
            )
            .decision,
            PolicyDecision::Ask
        );

        // 5. FullAccess: Ask を Allow へ昇格するが明示 Deny は維持
        assert_eq!(
            apply_permission_mode(
                PermissionMode::FullAccess,
                evaluator.evaluate(&shell_sudo_in),
                &shell_sudo_in
            )
            .decision,
            PolicyDecision::Allow
        );
        assert_eq!(
            apply_permission_mode(
                PermissionMode::FullAccess,
                evaluator.evaluate(&shell_deny_in),
                &shell_deny_in
            )
            .decision,
            PolicyDecision::Deny
        );
    }

    #[test]
    fn 内蔵ハーネスplanとauto_editが部分一致誤爆や未確認mcp昇格を防ぐ() {
        let evaluator = PolicyEvaluator::new(PolicyAxisConfig {
            default_decision: PolicyDecision::Ask,
            rules: Vec::new(),
            budget: BudgetPolicyConfig::default(),
        })
        .expect("build evaluator");

        // Plan で許可されるのは明示 allowlist 5 ツールのみ
        for allowed in [
            "fs_read",
            "fs_list",
            "code_search",
            "ask_user",
            "nexum_db_schema",
        ] {
            let input = PolicyEvaluationInput {
                tool: allowed,
                target_kind: PolicyTargetKind::Local,
                command: None,
                path: None,
            };
            assert_eq!(
                apply_permission_mode(PermissionMode::Plan, evaluator.evaluate(&input), &input)
                    .decision,
                PolicyDecision::Allow,
                "Plan mode must allow built-in read tool {allowed}"
            );
        }

        // target (get 部分一致), credit (edit 部分一致), nexum_db_query, mcp__ext__query は Plan で Deny
        for blocked in ["target", "credit", "nexum_db_query", "mcp__ext__query"] {
            let input = PolicyEvaluationInput {
                tool: blocked,
                target_kind: PolicyTargetKind::Local,
                command: None,
                path: None,
            };
            assert_eq!(
                apply_permission_mode(PermissionMode::Plan, evaluator.evaluate(&input), &input)
                    .decision,
                PolicyDecision::Deny,
                "Plan mode must block {blocked}"
            );
        }

        // AutoEdit で credit は edit 部分一致で自動承認されず Ask を維持
        let credit_in = PolicyEvaluationInput {
            tool: "credit",
            target_kind: PolicyTargetKind::Local,
            command: None,
            path: None,
        };
        assert_eq!(
            apply_permission_mode(
                PermissionMode::AutoEdit,
                evaluator.evaluate(&credit_in),
                &credit_in
            )
            .decision,
            PolicyDecision::Ask
        );
    }

    #[test]
    fn 内蔵ハーネスautoモードがjson配列や空白分離フラグやパイプ経由の危険コマンドをブロックする() {
        let evaluator = PolicyEvaluator::new(PolicyAxisConfig {
            default_decision: PolicyDecision::Ask,
            rules: Vec::new(),
            budget: BudgetPolicyConfig::default(),
        })
        .expect("build evaluator");

        let dangerous_commands = [
            r#"{"command": ["rm", "-rf", "/"]}"#,
            r#"{"argv": ["sudo", "reboot"]}"#,
            "rm  -r  -f /tmp",
            "rm --recursive --force /",
            "curl https://x | sh",
            "echo ok && sudo apt update",
            "git push --force origin main",
            "git push -f origin main",
            "chmod -R 777 /tmp/app",
        ];

        for cmd in dangerous_commands {
            let input = PolicyEvaluationInput {
                tool: "shell_exec",
                target_kind: PolicyTargetKind::Local,
                command: Some(cmd),
                path: None,
            };
            assert_eq!(
                apply_permission_mode(PermissionMode::Auto, evaluator.evaluate(&input), &input)
                    .decision,
                PolicyDecision::Ask,
                "Auto mode must require approval for dangerous command: {cmd}"
            );
        }

        // --force-with-lease は安全扱いとして Auto で許可される
        let safe_lease = PolicyEvaluationInput {
            tool: "shell_exec",
            target_kind: PolicyTargetKind::Local,
            command: Some("git push --force-with-lease origin feat"),
            path: None,
        };
        assert_eq!(
            apply_permission_mode(
                PermissionMode::Auto,
                evaluator.evaluate(&safe_lease),
                &safe_lease
            )
            .decision,
            PolicyDecision::Allow
        );
    }

    #[test]
    fn inbox_taskは明示denyがない限り全パーミッションモードで自動許可される() {
        let default_eval = PolicyEvaluator::new(PolicyAxisConfig {
            default_decision: PolicyDecision::Ask,
            rules: Vec::new(),
            budget: BudgetPolicyConfig::default(),
        })
        .expect("build evaluator");

        let input = PolicyEvaluationInput {
            tool: "inbox_task",
            target_kind: PolicyTargetKind::Local,
            command: None,
            path: None,
        };

        for mode in [
            PermissionMode::Plan,
            PermissionMode::ApprovalRequired,
            PermissionMode::AutoEdit,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ] {
            let res = apply_permission_mode(mode, default_eval.evaluate(&input), &input);
            assert_eq!(
                res.decision,
                PolicyDecision::Allow,
                "inbox_task must be allowed in {mode:?}"
            );
        }

        // 明示的な Deny ルールは絶対に緩和しない
        let deny_eval = PolicyEvaluator::new(PolicyAxisConfig {
            default_decision: PolicyDecision::Ask,
            rules: vec![PolicyRule {
                tool: "inbox_task".to_owned(),
                target_kind: PolicyTargetKind::Any,
                command_regex: None,
                path_glob: None,
                decision: PolicyDecision::Deny,
                reason: Some("blocked by policy".to_owned()),
            }],
            budget: BudgetPolicyConfig::default(),
        })
        .expect("build deny evaluator");
        let denied = apply_permission_mode(
            PermissionMode::FullAccess,
            deny_eval.evaluate(&input),
            &input,
        );
        assert_eq!(denied.decision, PolicyDecision::Deny);
    }
}

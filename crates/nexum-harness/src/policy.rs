//! 軸 4: 承認ポリシー評価（Deny 優先・`ApproveAlways` キャッシュ）および予算サーキットブレーカー。

use std::collections::HashSet;

use nexum_contracts::{
    BudgetPolicyConfig, PolicyAxisConfig, PolicyDecision, PolicyRule, PolicyTargetKind,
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
}

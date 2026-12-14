//! `v1.5` 共有契約: 右ペイン（GitHub Issue/マイルストーン読み取り専用サマリ・使用量/コスト/残り利用枠集計）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::AuthLayer;

/// 右ペインインスペクタ関連の JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const GITHUB_SUMMARY: &str = "github.summary";
    pub const USAGE_SUMMARY: &str = "usage.summary";
}

/// GitHub Issue 状態フィルタ。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GithubIssueStateFilter {
    #[default]
    Open,
    Closed,
    All,
}

/// `github.summary` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GithubSummaryParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub state_filter: Option<GithubIssueStateFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub milestone: Option<String>,
    #[serde(default)]
    pub force_refresh: bool,
}

/// GitHub 連携の利用可否ステータス（未導入・未認証等も非エラー案内として返却）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GithubAvailabilityStatus {
    Ready,
    NotGitRepo,
    NoGithubRemote,
    GhCliMissing,
    GhUnauthenticated,
    CommandFailed,
}

/// GitHub ラベルチップ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GithubLabelChip {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub color: Option<String>,
}

/// GitHub Issue サマリ項目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GithubIssueItem {
    #[ts(type = "number")]
    pub number: u64,
    pub title: String,
    pub state: String,
    pub url: String,
    #[serde(default)]
    pub labels: Vec<GithubLabelChip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub milestone_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub author_login: Option<String>,
    pub updated_at: String,
}

/// GitHub マイルストーン進捗項目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GithubMilestoneItem {
    #[ts(type = "number")]
    pub number: u64,
    pub title: String,
    pub state: String,
    pub open_issues: u32,
    pub closed_issues: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub due_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub url: Option<String>,
}

/// `github.summary` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GithubSummaryResult {
    pub status: GithubAvailabilityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub repo_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub remote_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub guidance_message: Option<String>,
    #[serde(default)]
    pub issues: Vec<GithubIssueItem>,
    #[serde(default)]
    pub milestones: Vec<GithubMilestoneItem>,
    #[serde(default)]
    pub available_labels: Vec<String>,
    pub cached: bool,
    #[ts(type = "number")]
    pub fetched_at_ms: u64,
}

/// `usage.summary` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct UsageSummaryParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub today_start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub month_start_ms: Option<u64>,
}

/// 単一期間の使用量・コスト集計バケット。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
pub struct UsageMetricsBucket {
    #[ts(type = "number")]
    pub turn_count: u64,
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub cached_input_tokens: u64,
    #[ts(type = "number")]
    pub cache_creation_input_tokens: u64,
    pub estimated_cost_usd: f64,
    #[ts(type = "number")]
    pub unpriced_tokens: u64,
}

/// 今日・今月・累計の 3 期間集計。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
pub struct UsagePeriodSummary {
    pub today: UsageMetricsBucket,
    pub this_month: UsageMetricsBucket,
    pub all_time: UsageMetricsBucket,
}

/// 単一予算上限に対する残枠ゲージ項目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct BudgetGaugeItem {
    pub used: f64,
    pub limit: f64,
    pub remaining: f64,
    pub ratio: f64,
}

/// ハーネス `Policy & Budget` 残り利用枠ゲージ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SessionBudgetGauge {
    pub harness_name: String,
    pub limits_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turns: Option<BudgetGaugeItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub input_tokens: Option<BudgetGaugeItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost_usd: Option<BudgetGaugeItem>,
}

/// セッション単位の使用量・コスト内訳。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SessionUsageBreakdown {
    pub session_id: String,
    pub workspace_id: String,
    pub title: String,
    pub driver_id: String,
    pub auth_layer: AuthLayer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_label: Option<String>,
    pub metrics: UsageMetricsBucket,
    pub compaction_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub budget_gauge: Option<SessionBudgetGauge>,
}

/// プロバイダ・ドライバーごとの課金・利用枠注記種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum QuotaNoteKind {
    HarnessBudgeted,
    ApiPayAsYouGo,
    PlanCliManaged,
    LocalFree,
}

/// プロバイダ・ドライバー単位の課金形態・利用枠注記。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderQuotaNote {
    pub driver_or_provider_id: String,
    pub display_name: String,
    pub auth_layer: AuthLayer,
    pub configured: bool,
    pub pricing_available: bool,
    pub quota_note_kind: QuotaNoteKind,
}

/// `usage.summary` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct UsageSummaryResult {
    #[ts(type = "number")]
    pub captured_at_ms: u64,
    pub global: UsagePeriodSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace: Option<UsagePeriodSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub active_session: Option<SessionUsageBreakdown>,
    #[serde(default)]
    pub top_sessions: Vec<SessionUsageBreakdown>,
    #[serde(default)]
    pub quota_notes: Vec<ProviderQuotaNote>,
}

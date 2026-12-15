#![forbid(unsafe_code)]
//! ネイティブ子 WebView 統合ブラウザー（Tauri v2 `Window::add_child`）。
//!
//! 5 重セキュリティ防御:
//! 1. `validate_browser_url`: `http://` / `https://` のみ許可し、制御文字・空白・userinfo・危険スキームを拒否。
//! 2. `daemon_port` 自己 SSRF 遮断: `localhost` / `127.0.0.1` / `[::1]` への開発サーバー接続は許可しつつ、
//!    Nexum 自身の `nexumd` 管理ポート宛てアクセスを厳格拒否。
//! 3. `data_directory(<data_dir>/browser-profile)` により Nexum 本体と Cookie / Storage を完全分離。
//! 4. `on_new_window` でポップアップ OS ウィンドウ生成を抑止し、許可済み `http(s)` のみ同一子 WebView へリダイレクト。
//! 5. `on_navigation` / `on_page_load` で遷移先再検証と履歴・読込状態・現在 URL のメイン WebView 同期を実施。

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tauri::webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder};
use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, Position, Rect, Size, State, Webview,
    WebviewUrl,
};

use crate::state::AppRuntimeState;
use crate::window::{
    MAIN_WINDOW_LABEL, ensure_authorized_main_webview, escape_json_for_js, is_allowed_webview_url,
};

/// 統合ブラウザー用子 WebView の固定ラベル。
pub const INTEGRATED_BROWSER_LABEL: &str = "nx-integrated-browser";

/// 統合ブラウザー子 WebView のプロファイル分離識別子（macOS WKWebView / Windows WebView2 向け固定 16 バイト ID）。
pub const INTEGRATED_BROWSER_PROFILE_ID: [u8; 16] = [
    0x6e, 0x78, 0x69, 0x62, 0x2d, 0x70, 0x72, 0x6f, 0x66, 0x69, 0x6c, 0x65, 0x2d, 0x76, 0x30, 0x31,
];

/// 論理ピクセル座標・サイズの最大クランプ上限。
pub const MAX_BOUNDS_PX: f64 = 16_384.0;

/// 論理ピクセル幅・高さの最小クランプ下限。
pub const MIN_BOUNDS_SIZE_PX: f64 = 1.0;

/// 子 WebView 履歴スタックの最大保持件数。
pub const MAX_HISTORY_ENTRIES: usize = 200;

/// ネイティブ統合ブラウザー子 WebView の論理ピクセル矩形（`env.d.ts` の `NexumBrowserBounds` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// 統合ブラウザーの URL ブロック理由（`env.d.ts` の `NexumBrowserEvent["reason"]` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserBlockedReason {
    InvalidScheme,
    DaemonPortBlocked,
    CredentialsNotAllowed,
}

impl BrowserBlockedReason {
    /// フロントエンドおよびコマンドエラー向けの安全なコード文字列を返す。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::InvalidScheme => "invalid_scheme",
            Self::DaemonPortBlocked => "daemon_port_blocked",
            Self::CredentialsNotAllowed => "credentials_not_allowed",
        }
    }
}

/// 統合ブラウザー子 WebView からメイン WebView へ配信するイベント（`env.d.ts` の `NexumBrowserEvent` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserEvent {
    Navigated {
        url: String,
        #[serde(rename = "canGoBack")]
        can_go_back: bool,
        #[serde(rename = "canGoForward")]
        can_go_forward: bool,
    },
    Loading {
        loading: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    Blocked {
        reason: BrowserBlockedReason,
    },
}

/// 戻る / 進む操作が検証または遷移失敗した場合に履歴カーソルを復元するためのスナップショット。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryStepRollback {
    prev_cursor: Option<usize>,
    prev_pending_history_url: Option<String>,
    prev_in_flight_committed: bool,
}

/// 統合ブラウザー子 WebView の希望ライフサイクル状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DesiredLifecycle {
    #[default]
    Closed,
    OpenVisible,
    OpenHiddenUser,
    OpenHiddenTray,
}

/// `add_child` や再表示の完了直後に世代変化を検知した際の後処理アクション。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostOpenAction {
    KeepVisible,
    Hide,
    Close,
}

#[derive(Debug, Default)]
struct BrowserHistoryInner {
    entries: Vec<String>,
    cursor: Option<usize>,
    pending_history_url: Option<String>,
    in_flight_committed: bool,
}

impl BrowserHistoryInner {
    fn reset_with(&mut self, url: String) -> (bool, bool) {
        self.entries.clear();
        self.entries.push(url);
        self.cursor = Some(0);
        self.pending_history_url = None;
        self.in_flight_committed = false;
        (false, false)
    }

    fn reset_with_provisional(&mut self, url: String) -> (bool, bool) {
        let state = self.reset_with(url);
        self.in_flight_committed = true;
        state
    }

    fn record_navigation(&mut self, url: String) -> (bool, bool) {
        self.in_flight_committed = false;
        if self.pending_history_url.as_deref() == Some(url.as_str()) {
            self.pending_history_url = None;
            return (self.can_go_back(), self.can_go_forward());
        }
        self.pending_history_url = None;

        if let Some(cur) = self.cursor {
            if self.entries.get(cur).map(String::as_str) == Some(url.as_str()) {
                return (self.can_go_back(), self.can_go_forward());
            }
            self.entries.truncate(cur + 1);
        }

        self.entries.push(url);
        if self.entries.len() > MAX_HISTORY_ENTRIES {
            let overflow = self.entries.len() - MAX_HISTORY_ENTRIES;
            self.entries.drain(0..overflow);
        }
        self.cursor = Some(self.entries.len() - 1);
        (self.can_go_back(), self.can_go_forward())
    }

    fn record_provisional_navigation(&mut self, url: String) -> (bool, bool) {
        let state = self.record_navigation(url);
        self.in_flight_committed = true;
        state
    }

    /// `PageLoadEvent::Finished` 到着時の履歴確定処理。
    ///
    /// - 戻る / 進む遷移先がリダイレクトされた場合は現在カーソル位置の URL を置換し、前進履歴を維持する。
    /// - `open` / `navigate` 直後の未完了ナビゲーション中にリダイレクトが発生した場合は
    ///   中間 URL を最終 URL で置換（直前ページへ戻った場合は重複除去）し、戻る無限ループを防ぐ。
    fn finish_navigation(&mut self, url: String) -> (bool, bool) {
        if self.pending_history_url.take().is_some() {
            self.in_flight_committed = false;
            if let Some(cur) = self.cursor
                && let Some(slot) = self.entries.get_mut(cur)
            {
                *slot = url;
            }
            return (self.can_go_back(), self.can_go_forward());
        }

        if self.in_flight_committed {
            self.in_flight_committed = false;
            if let Some(cur) = self.cursor {
                if cur > 0 && self.entries.get(cur - 1).map(String::as_str) == Some(url.as_str()) {
                    self.entries.truncate(cur);
                    self.cursor = Some(cur - 1);
                    return (self.can_go_back(), self.can_go_forward());
                }
                if let Some(slot) = self.entries.get_mut(cur) {
                    *slot = url;
                    return (self.can_go_back(), self.can_go_forward());
                }
            }
        }

        self.record_navigation(url)
    }

    fn current_nav_state(&mut self, fallback_url: &str) -> (bool, bool) {
        if self.cursor.is_some() {
            (self.can_go_back(), self.can_go_forward())
        } else {
            self.reset_with(fallback_url.to_owned())
        }
    }

    fn can_go_back(&self) -> bool {
        self.cursor.is_some_and(|c| c > 0)
    }

    fn can_go_forward(&self) -> bool {
        self.cursor.is_some_and(|c| c + 1 < self.entries.len())
    }

    fn step_back_with_rollback(&mut self) -> Option<(String, bool, bool, HistoryStepRollback)> {
        let cur = self.cursor?;
        if cur == 0 {
            return None;
        }
        let next = cur - 1;
        let target = self.entries.get(next)?.clone();
        let rollback = HistoryStepRollback {
            prev_cursor: self.cursor,
            prev_pending_history_url: self.pending_history_url.clone(),
            prev_in_flight_committed: self.in_flight_committed,
        };
        self.cursor = Some(next);
        self.pending_history_url = Some(target.clone());
        self.in_flight_committed = false;
        Some((target, self.can_go_back(), self.can_go_forward(), rollback))
    }

    fn step_forward_with_rollback(&mut self) -> Option<(String, bool, bool, HistoryStepRollback)> {
        let cur = self.cursor?;
        let next = cur + 1;
        if next >= self.entries.len() {
            return None;
        }
        let target = self.entries.get(next)?.clone();
        let rollback = HistoryStepRollback {
            prev_cursor: self.cursor,
            prev_pending_history_url: self.pending_history_url.clone(),
            prev_in_flight_committed: self.in_flight_committed,
        };
        self.cursor = Some(next);
        self.pending_history_url = Some(target.clone());
        self.in_flight_committed = false;
        Some((target, self.can_go_back(), self.can_go_forward(), rollback))
    }

    fn rollback_step(&mut self, snapshot: HistoryStepRollback) {
        self.cursor = snapshot.prev_cursor;
        self.pending_history_url = snapshot.prev_pending_history_url;
        self.in_flight_committed = snapshot.prev_in_flight_committed;
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.cursor = None;
        self.pending_history_url = None;
        self.in_flight_committed = false;
    }
}

#[derive(Debug, Default)]
struct BrowserStateInner {
    history: BrowserHistoryInner,
    desired_lifecycle: DesiredLifecycle,
}

/// 統合ブラウザー子 WebView の直列化ロック・ライフサイクル世代・履歴状態を保持する Tauri マネージド状態。
#[derive(Debug, Default)]
pub struct IntegratedBrowserState {
    op_lock: tokio::sync::Mutex<()>,
    lifecycle_gen: AtomicU64,
    inner: Mutex<BrowserStateInner>,
}

impl IntegratedBrowserState {
    fn bump_generation(&self) -> u64 {
        self.lifecycle_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// `open` 開始時に希望状態を可視へ更新し、世代番号を発行する。
    pub fn begin_open(&self) -> u64 {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        inner.desired_lifecycle = DesiredLifecycle::OpenVisible;
        self.bump_generation()
    }

    /// `add_child` 失敗時に世代が未変化であれば希望状態を `Closed` へ戻す。
    pub fn abort_open(&self, expected_gen: u64) {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        if self.lifecycle_gen.load(Ordering::Acquire) == expected_gen {
            inner.desired_lifecycle = DesiredLifecycle::Closed;
        }
    }

    /// `add_child` / `show` 完了直後に、並行する非表示・トレイ格納・閉鎖要求との競合を判定する。
    pub fn post_open_action(&self, expected_gen: u64) -> PostOpenAction {
        let inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        if self.lifecycle_gen.load(Ordering::Acquire) == expected_gen {
            return PostOpenAction::KeepVisible;
        }
        match inner.desired_lifecycle {
            DesiredLifecycle::OpenVisible => PostOpenAction::KeepVisible,
            DesiredLifecycle::OpenHiddenUser | DesiredLifecycle::OpenHiddenTray => {
                PostOpenAction::Hide
            }
            DesiredLifecycle::Closed => PostOpenAction::Close,
        }
    }

    /// ユーザー操作による明示的な表示を記録する。
    pub fn mark_visible_by_user(&self) -> u64 {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        inner.desired_lifecycle = DesiredLifecycle::OpenVisible;
        self.bump_generation()
    }

    /// ユーザー操作による明示的な非表示（最小化等）を記録する。
    pub fn mark_hidden_by_user(&self) -> u64 {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        inner.desired_lifecycle = DesiredLifecycle::OpenHiddenUser;
        self.bump_generation()
    }

    /// Stage 1 トレイ格納時に、直前まで可視だった場合のみトレイ退避フラグを記録する。
    pub fn mark_hidden_for_tray(&self) -> bool {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        if inner.desired_lifecycle == DesiredLifecycle::OpenVisible {
            inner.desired_lifecycle = DesiredLifecycle::OpenHiddenTray;
            let _ = self.bump_generation();
            true
        } else {
            false
        }
    }

    /// Stage 1 Warm 復帰時に、トレイ格納により一時非表示化されていた場合のみ再表示許可を返す。
    pub fn take_restore_after_tray(&self) -> bool {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        if inner.desired_lifecycle == DesiredLifecycle::OpenHiddenTray {
            inner.desired_lifecycle = DesiredLifecycle::OpenVisible;
            let _ = self.bump_generation();
            true
        } else {
            false
        }
    }

    /// 閉鎖要求を記録し、世代を進めて履歴を消去する。
    pub fn mark_closed_and_clear(&self) -> u64 {
        let mut inner = self
            .inner
            .lock()
            .expect("integrated_browser_state mutex poisoned");
        inner.desired_lifecycle = DesiredLifecycle::Closed;
        inner.history.clear();
        self.bump_generation()
    }

    /// 履歴を初期 URL でリセットし、`(can_go_back, can_go_forward)` を返す。
    pub fn reset_with(&self, url: String) -> (bool, bool) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .reset_with(url)
    }

    /// `open` 時の未完了ナビゲーションとして履歴をリセットする。
    pub fn reset_with_provisional(&self, url: String) -> (bool, bool) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .reset_with_provisional(url)
    }

    /// 新規遷移を記録し、`(can_go_back, can_go_forward)` を返す。
    pub fn record_navigation(&self, url: String) -> (bool, bool) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .record_navigation(url)
    }

    /// `navigate` 呼び出し時の未完了ナビゲーションを記録する（リダイレクト時の置換対象）。
    pub fn record_provisional_navigation(&self, url: String) -> (bool, bool) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .record_provisional_navigation(url)
    }

    /// `PageLoadEvent::Finished` 到着時に最終 URL で履歴を確定する。
    pub fn finish_navigation(&self, url: String) -> (bool, bool) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .finish_navigation(url)
    }

    /// 現在の履歴状態を返す（履歴が空の場合のみ `fallback_url` で初期化する）。
    pub fn current_nav_state(&self, fallback_url: &str) -> (bool, bool) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .current_nav_state(fallback_url)
    }

    /// 履歴を 1 つ戻る。遷移先があれば `(url, can_go_back, can_go_forward)` を返す。
    pub fn step_back(&self) -> Option<(String, bool, bool)> {
        self.step_back_with_rollback()
            .map(|(url, back, fwd, _)| (url, back, fwd))
    }

    /// 履歴を 1 つ戻る（失敗時ロールバック用スナップショット付き）。
    pub fn step_back_with_rollback(&self) -> Option<(String, bool, bool, HistoryStepRollback)> {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .step_back_with_rollback()
    }

    /// 履歴を 1 つ進む。遷移先があれば `(url, can_go_back, can_go_forward)` を返す。
    pub fn step_forward(&self) -> Option<(String, bool, bool)> {
        self.step_forward_with_rollback()
            .map(|(url, back, fwd, _)| (url, back, fwd))
    }

    /// 履歴を 1 つ進む（失敗時ロールバック用スナップショット付き）。
    pub fn step_forward_with_rollback(&self) -> Option<(String, bool, bool, HistoryStepRollback)> {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .step_forward_with_rollback()
    }

    /// 戻る / 進むの遷移失敗時に履歴カーソルと `pending_history_url` をロールバックする。
    pub fn rollback_step(&self, snapshot: HistoryStepRollback) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .rollback_step(snapshot);
    }

    /// 履歴をすべて消去する。
    pub fn clear(&self) {
        self.inner
            .lock()
            .expect("integrated_browser_state mutex poisoned")
            .history
            .clear();
    }
}

fn is_loopback_or_unspecified_v4(v4: std::net::Ipv4Addr) -> bool {
    v4.is_loopback() || v4.is_unspecified() || v4.octets()[0] == 0
}

/// URL のホスト部がループバックまたは未指定アドレス
/// （`localhost` / `127.0.0.0/8` / `0.0.0.0/8` / `::1` / `::` / `::ffff:127.x.x.x` / `::127.x.x.x`）か判定する。
fn is_loopback_host(url: &tauri::Url) -> bool {
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);

    if let Ok(v4) = unbracketed.parse::<std::net::Ipv4Addr>() {
        return is_loopback_or_unspecified_v4(v4);
    }
    if let Ok(v6) = unbracketed.parse::<std::net::Ipv6Addr>() {
        return v6.is_loopback()
            || v6.is_unspecified()
            || v6
                .to_ipv4_mapped()
                .is_some_and(is_loopback_or_unspecified_v4)
            || v6.to_ipv4().is_some_and(is_loopback_or_unspecified_v4);
    }

    let lower = unbracketed.trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost")
}

/// 統合ブラウザーでナビゲーションを許可する URL を 5 重防御基準で厳格検証する。
///
/// - 明示的な `http://` / `https://` スキームのみ許可（`javascript:`, `data:`, `file:`, `blob:`, `tauri:`, `ipc:` 等は拒否）
/// - 制御文字・NUL・空白文字を拒否
/// - `user:pass@` 等の埋め込み認証情報を拒否
/// - `daemon_port` が指定されている場合、ループバック宛ての当該ポートのみ自己 SSRF 対策として拒否
///   （別ポートのユーザー開発サーバー `http://localhost:5173` 等は許可）
pub fn validate_browser_url(
    raw: &str,
    daemon_port: Option<u16>,
) -> Result<tauri::Url, BrowserBlockedReason> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BrowserBlockedReason::InvalidScheme);
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || ch.is_control() || ch.is_whitespace())
    {
        return Err(BrowserBlockedReason::InvalidScheme);
    }

    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .ok_or(BrowserBlockedReason::InvalidScheme)?;
    if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
        return Err(BrowserBlockedReason::InvalidScheme);
    }

    let parsed = tauri::Url::parse(trimmed).map_err(|_| BrowserBlockedReason::InvalidScheme)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(BrowserBlockedReason::InvalidScheme);
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(BrowserBlockedReason::CredentialsNotAllowed);
    }

    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(BrowserBlockedReason::InvalidScheme);
    }

    if let Some(blocked_port) = daemon_port
        && is_loopback_host(&parsed)
        && parsed.port_or_known_default() == Some(blocked_port)
    {
        return Err(BrowserBlockedReason::DaemonPortBlocked);
    }

    let canonical = parsed.as_str();
    if canonical
        .chars()
        .any(|ch| ch == '\0' || ch.is_control() || ch.is_whitespace() || ch == '"')
    {
        return Err(BrowserBlockedReason::InvalidScheme);
    }

    Ok(parsed)
}

/// 子 WebView の論理ピクセル矩形を検証し、非有限値を拒否した上で安全範囲へクランプする。
pub fn validate_and_clamp_bounds(bounds: BrowserBounds) -> Result<BrowserBounds, String> {
    if !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
    {
        return Err("browser bounds must be finite numbers".to_owned());
    }

    Ok(BrowserBounds {
        x: bounds.x.clamp(0.0, MAX_BOUNDS_PX),
        y: bounds.y.clamp(0.0, MAX_BOUNDS_PX),
        width: bounds.width.clamp(MIN_BOUNDS_SIZE_PX, MAX_BOUNDS_PX),
        height: bounds.height.clamp(MIN_BOUNDS_SIZE_PX, MAX_BOUNDS_PX),
    })
}

/// 統合ブラウザーイベントをメイン WebView へ安全にプッシュする JS 文を生成する。
pub fn build_browser_event_push_script(event: &BrowserEvent) -> Option<String> {
    let raw_json = serde_json::to_string(event).ok()?;
    let safe_json = escape_json_for_js(&raw_json);
    Some(format!(
        "window.__NEXUM_TRIGGER_BROWSER_EVENT__ && window.__NEXUM_TRIGGER_BROWSER_EVENT__({safe_json});"
    ))
}

/// メイン WebView が存在し許可オリジンにいる場合のみ、統合ブラウザーイベントを配信する。
pub fn emit_browser_event(app: &AppHandle, event: &BrowserEvent) -> bool {
    let Some(webview) = app.get_webview(MAIN_WINDOW_LABEL) else {
        return false;
    };
    if !webview
        .url()
        .ok()
        .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return false;
    }
    if let Some(script) = build_browser_event_push_script(event) {
        return webview.eval(script).is_ok();
    }
    false
}

/// 稼働中 `nexumd` の HTTP ポート番号をランタイム状態から解決する。
fn resolve_daemon_port(state: &AppRuntimeState) -> Option<u16> {
    state
        .bootstrap_snapshot()
        .and_then(|cfg| tauri::Url::parse(&cfg.daemon_http_url).ok())
        .and_then(|url| url.port_or_known_default())
}

fn to_tauri_rect(bounds: BrowserBounds) -> Rect {
    Rect {
        position: Position::Logical(LogicalPosition::new(bounds.x, bounds.y)),
        size: Size::Logical(LogicalSize::new(bounds.width, bounds.height)),
    }
}

/// トレイ格納時に統合ブラウザー子 WebView を即座に非表示化し、直前まで可視だった場合は復帰対象として記録する。
pub fn hide_integrated_browser(app: &AppHandle) {
    if let Some(browser_state) = app.try_state::<IntegratedBrowserState>() {
        let _ = browser_state.mark_hidden_for_tray();
    }
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        let _ = child.hide();
    }
}

/// Stage 1 トレイ格納からの Warm 復帰時に、トレイ格納直前まで可視だった統合ブラウザー子 WebView を自動再表示する。
pub fn restore_integrated_browser_after_tray(app: &AppHandle) {
    let Some(browser_state) = app.try_state::<IntegratedBrowserState>() else {
        return;
    };
    if !browser_state.take_restore_after_tray() {
        return;
    }
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        let _ = child.show();
    }
}

/// Stage 2 WebView 破棄や終了時に統合ブラウザー子 WebView を確実に閉鎖・履歴クリアする。
pub fn close_integrated_browser(app: &AppHandle) {
    if let Some(browser_state) = app.try_state::<IntegratedBrowserState>() {
        let _ = browser_state.mark_closed_and_clear();
    }
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        let _ = child.close();
    }
}

/// ネイティブ子 WebView 統合ブラウザーを開く（既存の場合は矩形更新＋必要時のみナビゲーション＋表示）。
#[tauri::command]
pub async fn desktop_browser_open(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
    browser_state: State<'_, IntegratedBrowserState>,
    url: String,
    bounds: BrowserBounds,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let safe_bounds = validate_and_clamp_bounds(bounds)?;
    let daemon_port = resolve_daemon_port(&state);

    let validated_url = match validate_browser_url(&url, daemon_port) {
        Ok(u) => u,
        Err(reason) => {
            emit_browser_event(&app, &BrowserEvent::Blocked { reason });
            return Err(reason.as_code().to_owned());
        }
    };

    let _op_guard = browser_state.op_lock.lock().await;

    if let Some(existing) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        let my_gen = browser_state.begin_open();
        existing
            .set_bounds(to_tauri_rect(safe_bounds))
            .map_err(|err| format!("failed to resize integrated browser: {err}"))?;

        let same_url = existing
            .url()
            .ok()
            .is_some_and(|u| u.as_str() == validated_url.as_str());
        let (can_go_back, can_go_forward) = if same_url {
            browser_state.current_nav_state(validated_url.as_str())
        } else {
            existing
                .navigate(validated_url.clone())
                .map_err(|err| format!("failed to navigate integrated browser: {err}"))?;
            browser_state.record_provisional_navigation(validated_url.as_str().to_owned())
        };

        match browser_state.post_open_action(my_gen) {
            PostOpenAction::Close => {
                let _ = existing.close();
                browser_state.clear();
                return Ok(());
            }
            PostOpenAction::Hide => {
                let _ = existing.hide();
                return Ok(());
            }
            PostOpenAction::KeepVisible => {}
        }

        existing
            .show()
            .map_err(|err| format!("failed to show integrated browser: {err}"))?;

        match browser_state.post_open_action(my_gen) {
            PostOpenAction::Close => {
                let _ = existing.close();
                browser_state.clear();
                return Ok(());
            }
            PostOpenAction::Hide => {
                let _ = existing.hide();
                return Ok(());
            }
            PostOpenAction::KeepVisible => {}
        }

        emit_browser_event(
            &app,
            &BrowserEvent::Navigated {
                url: validated_url.as_str().to_owned(),
                can_go_back,
                can_go_forward,
            },
        );
        return Ok(());
    }

    let main_window = app
        .get_window(MAIN_WINDOW_LABEL)
        .ok_or_else(|| "main window is not available".to_owned())?;

    let profile_dir = state.data_dir().join("browser-profile");
    std::fs::create_dir_all(&profile_dir)
        .map_err(|err| format!("failed to create integrated browser profile directory: {err}"))?;

    let my_gen = browser_state.begin_open();
    let app_for_nav = app.clone();
    let app_for_new_win = app.clone();
    let app_for_load = app.clone();

    let builder = WebviewBuilder::new(
        INTEGRATED_BROWSER_LABEL,
        WebviewUrl::External(validated_url.clone()),
    )
    .data_directory(profile_dir)
    .profile_identifier(INTEGRATED_BROWSER_PROFILE_ID)
    .on_navigation(move |target_url| {
        let current_port = app_for_nav
            .try_state::<AppRuntimeState>()
            .and_then(|st| resolve_daemon_port(&st));
        match validate_browser_url(target_url.as_str(), current_port) {
            Ok(_) => true,
            Err(reason) => {
                emit_browser_event(&app_for_nav, &BrowserEvent::Blocked { reason });
                false
            }
        }
    })
    .on_new_window(move |target_url, _features| {
        let current_port = app_for_new_win
            .try_state::<AppRuntimeState>()
            .and_then(|st| resolve_daemon_port(&st));
        match validate_browser_url(target_url.as_str(), current_port) {
            Ok(safe_url) => {
                if let Some(child) = app_for_new_win.get_webview(INTEGRATED_BROWSER_LABEL) {
                    let _ = child.navigate(safe_url);
                }
            }
            Err(reason) => {
                emit_browser_event(&app_for_new_win, &BrowserEvent::Blocked { reason });
            }
        }
        NewWindowResponse::Deny
    })
    .on_page_load(move |_child_webview, payload| {
        let url_str = payload.url().as_str().to_owned();
        match payload.event() {
            PageLoadEvent::Started => {
                emit_browser_event(
                    &app_for_load,
                    &BrowserEvent::Loading {
                        loading: true,
                        url: Some(url_str),
                    },
                );
            }
            PageLoadEvent::Finished => {
                let (can_go_back, can_go_forward) = app_for_load
                    .try_state::<IntegratedBrowserState>()
                    .map(|st| st.finish_navigation(url_str.clone()))
                    .unwrap_or((false, false));
                emit_browser_event(
                    &app_for_load,
                    &BrowserEvent::Loading {
                        loading: false,
                        url: Some(url_str.clone()),
                    },
                );
                emit_browser_event(
                    &app_for_load,
                    &BrowserEvent::Navigated {
                        url: url_str,
                        can_go_back,
                        can_go_forward,
                    },
                );
            }
        }
    });

    let child = match main_window.add_child(
        builder,
        LogicalPosition::new(safe_bounds.x, safe_bounds.y),
        LogicalSize::new(safe_bounds.width, safe_bounds.height),
    ) {
        Ok(c) => c,
        Err(err) => {
            browser_state.abort_open(my_gen);
            return Err(format!(
                "failed to create integrated browser webview: {err}"
            ));
        }
    };

    match browser_state.post_open_action(my_gen) {
        PostOpenAction::Close => {
            let _ = child.close();
            browser_state.clear();
            return Ok(());
        }
        PostOpenAction::Hide => {
            let _ = child.hide();
            let _ = browser_state.reset_with_provisional(validated_url.as_str().to_owned());
            return Ok(());
        }
        PostOpenAction::KeepVisible => {}
    }

    let (can_go_back, can_go_forward) =
        browser_state.reset_with_provisional(validated_url.as_str().to_owned());
    emit_browser_event(
        &app,
        &BrowserEvent::Navigated {
            url: validated_url.as_str().to_owned(),
            can_go_back,
            can_go_forward,
        },
    );
    Ok(())
}

/// 開いている統合ブラウザー子 WebView を指定 URL へ遷移させる。
#[tauri::command]
pub async fn desktop_browser_navigate(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
    browser_state: State<'_, IntegratedBrowserState>,
    url: String,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let daemon_port = resolve_daemon_port(&state);
    let validated_url = match validate_browser_url(&url, daemon_port) {
        Ok(u) => u,
        Err(reason) => {
            emit_browser_event(&app, &BrowserEvent::Blocked { reason });
            return Err(reason.as_code().to_owned());
        }
    };

    let _op_guard = browser_state.op_lock.lock().await;
    let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) else {
        return Err("integrated browser is not open".to_owned());
    };
    child
        .navigate(validated_url.clone())
        .map_err(|err| format!("failed to navigate integrated browser: {err}"))?;
    let (can_go_back, can_go_forward) =
        browser_state.record_provisional_navigation(validated_url.as_str().to_owned());
    emit_browser_event(
        &app,
        &BrowserEvent::Navigated {
            url: validated_url.as_str().to_owned(),
            can_go_back,
            can_go_forward,
        },
    );
    Ok(())
}

/// 統合ブラウザー子 WebView の論理ピクセル矩形を更新する。
#[tauri::command]
pub async fn desktop_browser_set_bounds(
    webview: Webview,
    app: AppHandle,
    browser_state: State<'_, IntegratedBrowserState>,
    bounds: BrowserBounds,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let safe_bounds = validate_and_clamp_bounds(bounds)?;
    let _op_guard = browser_state.op_lock.lock().await;
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        child
            .set_bounds(to_tauri_rect(safe_bounds))
            .map_err(|err| format!("failed to set integrated browser bounds: {err}"))?;
    }
    Ok(())
}

/// 統合ブラウザー子 WebView の表示 / 非表示を切り替える。
#[tauri::command]
pub async fn desktop_browser_set_visible(
    webview: Webview,
    app: AppHandle,
    browser_state: State<'_, IntegratedBrowserState>,
    visible: bool,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let _op_guard = browser_state.op_lock.lock().await;
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        if visible {
            let _ = browser_state.mark_visible_by_user();
            child
                .show()
                .map_err(|err| format!("failed to show integrated browser: {err}"))?;
        } else {
            let _ = browser_state.mark_hidden_by_user();
            child
                .hide()
                .map_err(|err| format!("failed to hide integrated browser: {err}"))?;
        }
    }
    Ok(())
}

/// 統合ブラウザー子 WebView の履歴を 1 つ戻る。
#[tauri::command]
pub async fn desktop_browser_go_back(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
    browser_state: State<'_, IntegratedBrowserState>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let _op_guard = browser_state.op_lock.lock().await;
    let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) else {
        return Ok(());
    };
    let Some((target, can_go_back, can_go_forward, rollback)) =
        browser_state.step_back_with_rollback()
    else {
        return Ok(());
    };
    let daemon_port = resolve_daemon_port(&state);
    let validated = match validate_browser_url(&target, daemon_port) {
        Ok(u) => u,
        Err(reason) => {
            browser_state.rollback_step(rollback);
            emit_browser_event(&app, &BrowserEvent::Blocked { reason });
            return Err(reason.as_code().to_owned());
        }
    };
    if let Err(err) = child.navigate(validated) {
        browser_state.rollback_step(rollback);
        return Err(format!("failed to navigate back: {err}"));
    }
    emit_browser_event(
        &app,
        &BrowserEvent::Navigated {
            url: target,
            can_go_back,
            can_go_forward,
        },
    );
    Ok(())
}

/// 統合ブラウザー子 WebView の履歴を 1 つ進む。
#[tauri::command]
pub async fn desktop_browser_go_forward(
    webview: Webview,
    app: AppHandle,
    state: State<'_, AppRuntimeState>,
    browser_state: State<'_, IntegratedBrowserState>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let _op_guard = browser_state.op_lock.lock().await;
    let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) else {
        return Ok(());
    };
    let Some((target, can_go_back, can_go_forward, rollback)) =
        browser_state.step_forward_with_rollback()
    else {
        return Ok(());
    };
    let daemon_port = resolve_daemon_port(&state);
    let validated = match validate_browser_url(&target, daemon_port) {
        Ok(u) => u,
        Err(reason) => {
            browser_state.rollback_step(rollback);
            emit_browser_event(&app, &BrowserEvent::Blocked { reason });
            return Err(reason.as_code().to_owned());
        }
    };
    if let Err(err) = child.navigate(validated) {
        browser_state.rollback_step(rollback);
        return Err(format!("failed to navigate forward: {err}"));
    }
    emit_browser_event(
        &app,
        &BrowserEvent::Navigated {
            url: target,
            can_go_back,
            can_go_forward,
        },
    );
    Ok(())
}

/// 統合ブラウザー子 WebView の現在のページを再読込する。
#[tauri::command]
pub async fn desktop_browser_reload(
    webview: Webview,
    app: AppHandle,
    browser_state: State<'_, IntegratedBrowserState>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let _op_guard = browser_state.op_lock.lock().await;
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        child
            .reload()
            .map_err(|err| format!("failed to reload integrated browser: {err}"))?;
    }
    Ok(())
}

/// 統合ブラウザー子 WebView を閉鎖し、履歴を消去する。
#[tauri::command]
pub async fn desktop_browser_close(
    webview: Webview,
    app: AppHandle,
    browser_state: State<'_, IntegratedBrowserState>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    let _op_guard = browser_state.op_lock.lock().await;
    let _ = browser_state.mark_closed_and_clear();
    if let Some(child) = app.get_webview(INTEGRATED_BROWSER_LABEL) {
        let _ = child.close();
    }
    Ok(())
}

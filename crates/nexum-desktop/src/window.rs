//! メインウィンドウの動的生成・ブートストラップ注入・2 段階トレイ常駐制御。

use std::path::{Path, PathBuf};
use std::time::Duration;

use nexum_contracts::NexumBootstrapConfig;
use tauri::{
    AppHandle, DragDropEvent, Manager, Webview, WebviewUrl, WebviewWindowBuilder, Window,
    WindowEvent,
};

use crate::brand::BrandConfig;
use crate::close_behavior::{CloseAction, CloseRequestDecision, decide_close_request};
use crate::daemon;
use crate::drag_drop::{
    DesktopFileDropPayload, DesktopFileDropPhase, RecentDroppedPaths, inspect_drag_enter_entries,
    physical_to_logical,
};
use crate::state::{AppRuntimeState, MainWindowPhase, ShowAction, is_isolated_data_dir};
use crate::updater::UpdaterStateSnapshot;

/// メインウィンドウの固定ラベル。
pub const MAIN_WINDOW_LABEL: &str = "main";

/// 隔離データディレクトリ起動時に WebView プロファイル（`localStorage`・IndexedDB 等）を
/// 本番環境から完全分離するための専用ディレクトリを返す。
pub fn isolated_webview_data_dir(data_dir: &Path, brand: &BrandConfig) -> Option<PathBuf> {
    if is_isolated_data_dir(data_dir, brand) {
        Some(data_dir.join("webview"))
    } else {
        None
    }
}

/// 現在の実行 OS に応じたプラットフォーム識別子（`env.d.ts` の `NexumWindowBridge["platform"]` と一致）。
pub const fn desktop_platform_name() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "linux"
    }
}

/// 現在の実行 OS でカスタム統合タイトルバーが有効かを返す。
pub const fn uses_custom_titlebar() -> bool {
    cfg!(any(target_os = "windows", target_os = "macos"))
}

#[cfg(target_os = "windows")]
fn apply_platform_window_chrome<'a, R: tauri::Runtime, M: Manager<R>>(
    builder: WebviewWindowBuilder<'a, R, M>,
) -> WebviewWindowBuilder<'a, R, M> {
    builder.decorations(false).shadow(true).resizable(true)
}

#[cfg(target_os = "macos")]
fn apply_platform_window_chrome<'a, R: tauri::Runtime, M: Manager<R>>(
    builder: WebviewWindowBuilder<'a, R, M>,
) -> WebviewWindowBuilder<'a, R, M> {
    builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn apply_platform_window_chrome<'a, R: tauri::Runtime, M: Manager<R>>(
    builder: WebviewWindowBuilder<'a, R, M>,
) -> WebviewWindowBuilder<'a, R, M> {
    builder
}

/// Tauri アプリオリジンとして許可する URL のみ `true` を返す。
pub fn is_allowed_webview_url(url: &tauri::Url) -> bool {
    matches!(
        (url.scheme(), url.host_str(), url.port()),
        ("tauri", Some("localhost"), None)
            | ("http", Some("tauri.localhost"), None)
            | ("https", Some("tauri.localhost"), None)
    )
}

/// 許可オリジンのメイン WebView からの呼び出しのみを通過させる共通検証ヘルパー。
///
/// 子 WebView（統合ブラウザー等）共存中は親ウィンドウに対して `is_webview_window()` が `false` に
/// 変化するため、全コマンドで `tauri::Webview` を受け取り本関数でラベル・親ウィンドウ・オリジンを検証する。
pub fn ensure_authorized_main_webview(webview: &Webview) -> Result<(), String> {
    if webview.label() != MAIN_WINDOW_LABEL
        || webview.window().label() != MAIN_WINDOW_LABEL
        || !webview
            .url()
            .ok()
            .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return Err("unauthorized webview origin".to_owned());
    }
    Ok(())
}

/// JS 文字列内へ安全に埋め込むため `<`, `>`, `\u{2028}`, `\u{2029}` をエスケープする。
pub(crate) fn escape_json_for_js(raw_json: &str) -> String {
    raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// ブートストラップ・Warm 再表示・アップデータ・閉鎖制御・カスタムタイトルバーブリッジを
/// Tauri 許可オリジン限定で注入する JS を生成する。
pub fn build_initialization_script(config: Option<&NexumBootstrapConfig>) -> String {
    let safe_json = match config {
        Some(cfg) => {
            let raw_json = serde_json::to_string(cfg).expect("NexumBootstrapConfig must serialize");
            escape_json_for_js(&raw_json)
        }
        None => "null".to_owned(),
    };
    let platform = desktop_platform_name();
    let custom_titlebar = uses_custom_titlebar();

    format!(
        "(function() {{\n\
var o = window.location && window.location.origin;\n\
if (o !== \"tauri://localhost\" && o !== \"http://tauri.localhost\" && o !== \"https://tauri.localhost\") {{ return; }}\n\
window.__NEXUM_BOOTSTRAP__ = {safe_json};\n\
var warmListeners = [];\n\
var updaterListeners = [];\n\
var closeListeners = [];\n\
var maximizeListeners = [];\n\
var fileDropListeners = [];\n\
var browserListeners = [];\n\
var speechListeners = [];\n\
window.__NEXUM_GET_BOOTSTRAP__ = function(opts) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"get_bootstrap_config\", {{ refresh: !!(opts && opts.refresh) }}).then(function(cfg) {{ window.__NEXUM_BOOTSTRAP__ = cfg; return cfg; }}); \
}} \
return Promise.resolve(window.__NEXUM_BOOTSTRAP__ || null); \
}};\n\
window.__NEXUM_ON_UI_READY__ = function(detail) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
window.__TAURI_INTERNALS__.invoke(\"report_ui_ready\", {{ uiReadyEpochMs: (detail && detail.uiReadyEpochMs) || Date.now() }}).catch(function(){{}}); \
}} \
}};\n\
window.__NEXUM_ON_WARM_SHOWN__ = function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
warmListeners.push(cb); \
return function() {{ var idx = warmListeners.indexOf(cb); if (idx >= 0) {{ warmListeners.splice(idx, 1); }} }}; \
}};\n\
window.__NEXUM_TRIGGER_WARM_SHOWN__ = function(reopenSeq, isHiddenBench) {{ \
var list = warmListeners.slice(); \
for (var i = 0; i < list.length; i++) {{ try {{ list[i]({{ reopenSeq: reopenSeq, hiddenBench: !!isHiddenBench }}); }} catch (_) {{}} }} \
}};\n\
window.__NEXUM_REPORT_WARM_READY__ = function(detail) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
window.__TAURI_INTERNALS__.invoke(\"report_warm_ready\", {{ reopenSeq: detail && detail.reopenSeq, warmReadyEpochMs: (detail && detail.warmReadyEpochMs) || Date.now() }}).catch(function(){{}}); \
}} \
}};\n\
window.__NEXUM_TRIGGER_UPDATER_STATE__ = function(snapshot) {{ \
var list = updaterListeners.slice(); \
for (var i = 0; i < list.length; i++) {{ try {{ list[i](snapshot); }} catch (_) {{}} }} \
}};\n\
window.__NEXUM_UPDATER__ = {{ \
getState: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"updater_get_state\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
check: function(opts) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"updater_check\", {{ silent: !!(opts && opts.silent) }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
downloadAndInstall: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"updater_download_and_install\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
onStateChange: function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
updaterListeners.push(cb); \
return function() {{ var idx = updaterListeners.indexOf(cb); if (idx >= 0) {{ updaterListeners.splice(idx, 1); }} }}; \
}} \
}};\n\
window.__NEXUM_TRIGGER_CLOSE_REQUESTED__ = function() {{ \
var list = closeListeners.slice(); \
var delivered = false; \
for (var i = 0; i < list.length; i++) {{ try {{ list[i](); delivered = true; }} catch (_) {{}} }} \
if (!delivered) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
window.__TAURI_INTERNALS__.invoke(\"desktop_close_fallback_tray\").catch(function(){{}}); \
}} \
return; \
}} \
try {{ window.dispatchEvent(new CustomEvent(\"nexum:close-requested\")); }} catch (_) {{}} \
}};\n\
window.__NEXUM_CLOSE__ = {{ \
getBehavior: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_get_close_behavior\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
setBehavior: function(behavior) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_set_close_behavior\", {{ behavior: behavior }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
executeAction: function(opts) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_execute_close_action\", {{ action: opts && opts.action, remember: !!(opts && opts.remember) }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
onCloseRequested: function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
closeListeners.push(cb); \
return function() {{ var idx = closeListeners.indexOf(cb); if (idx >= 0) {{ closeListeners.splice(idx, 1); }} }}; \
}} \
}};\n\
window.__NEXUM_TRIGGER_MAXIMIZE_CHANGED__ = function(maximized) {{ \
var list = maximizeListeners.slice(); \
for (var i = 0; i < list.length; i++) {{ try {{ list[i](!!maximized); }} catch (_) {{}} }} \
}};\n\
window.__NEXUM_WINDOW__ = {{ \
minimize: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_window_minimize\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
toggleMaximize: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_window_toggle_maximize\").then(function(){{}}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
isMaximized: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_window_is_maximized\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
startDragging: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_window_start_dragging\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
requestClose: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_window_request_close\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
platform: \"{platform}\", \
customTitlebar: {custom_titlebar}, \
onMaximizeChanged: function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
maximizeListeners.push(cb); \
return function() {{ var idx = maximizeListeners.indexOf(cb); if (idx >= 0) {{ maximizeListeners.splice(idx, 1); }} }}; \
}} \
}};\n\
window.__NEXUM_TRIGGER_FILE_DROP__ = function(payload) {{ \
var list = fileDropListeners.slice(); \
for (var i = 0; i < list.length; i++) {{ try {{ list[i](payload); }} catch (_) {{}} }} \
}};\n\
window.__NEXUM_FILE_DROP__ = {{ \
onDropEvent: function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
fileDropListeners.push(cb); \
return function() {{ var idx = fileDropListeners.indexOf(cb); if (idx >= 0) {{ fileDropListeners.splice(idx, 1); }} }}; \
}} \
}};\n\
window.__NEXUM_DESKTOP_SHELL__ = {{ \
platform: \"{platform}\", \
detectEditors: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_detect_editors\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
getFileIcon: function(pathOrName, isDirectory) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_get_file_icon\", {{ pathOrName, isDirectory }}); \
}}, \
openFileWith: function(opts) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_open_file_with\", {{ \
workspaceId: opts && opts.workspaceId, \
sessionId: opts && opts.sessionId, \
path: opts && opts.path, \
editor: opts && opts.editor, \
line: opts && opts.line, \
column: opts && opts.column \
}}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
openImageInViewer: function(opts) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_open_image_in_viewer\", {{ \
workspaceId: opts.workspaceId, sessionId: opts.sessionId, path: opts.path \
}}); \
}}, \
executeFile: function(opts) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_execute_file\", {{ \
workspaceId: opts.workspaceId, sessionId: opts.sessionId, path: opts.path \
}}); \
}}, \
copyFileToClipboard: function(opts) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_copy_file_to_clipboard\", {{ \
workspaceId: opts.workspaceId, sessionId: opts.sessionId, path: opts.path \
}}); \
}}, \
revealInExplorer: function(opts) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_reveal_in_explorer\", {{ \
workspaceId: opts && opts.workspaceId, \
sessionId: opts && opts.sessionId, \
path: opts && opts.path \
}}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
openExternalUrl: function(url) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_open_external_url\", {{ url: url }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
openLocalHtmlInBrowser: function(opts) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_open_local_html_in_browser\", {{ \
workspaceId: opts && opts.workspaceId, \
sessionId: opts && opts.sessionId, \
path: opts && opts.path \
}}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
readDroppedFile: function(path) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_read_dropped_file\", {{ path: path }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}} \
}};\n\
window.__NEXUM_TRIGGER_BROWSER_EVENT__ = function(event) {{ \
var list = browserListeners.slice(); \
for (var i = 0; i < list.length; i++) {{ try {{ list[i](event); }} catch (_) {{}} }} \
}};\n\
window.__NEXUM_BROWSER__ = {{ \
open: function(url, bounds) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_open\", {{ url: url, bounds: bounds }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
navigate: function(url) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_navigate\", {{ url: url }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
setBounds: function(bounds) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_set_bounds\", {{ bounds: bounds }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
setVisible: function(visible) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_set_visible\", {{ visible: !!visible }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
goBack: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_go_back\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
goForward: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_go_forward\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
reload: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_reload\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
close: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_browser_close\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
onEvent: function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
browserListeners.push(cb); \
return function() {{ var idx = browserListeners.indexOf(cb); if (idx >= 0) {{ browserListeners.splice(idx, 1); }} }}; \
}} \
}};\n\
window.__NEXUM_TRIGGER_SPEECH_EVENT__ = function(event) {{ \
var list = speechListeners.slice(); \
for (var i = 0; i < list.length; i++) {{ try {{ list[i](event); }} catch (_) {{}} }} \
}};\n\
window.__NEXUM_SPEECH__ = {{ \
status: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_speech_status\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
start: function(lang) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_speech_start\", {{ lang: lang === undefined ? null : lang }}); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
stop: function() {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
return window.__TAURI_INTERNALS__.invoke(\"desktop_speech_stop\"); \
}} \
return Promise.reject(new Error(\"tauri invoke unavailable\")); \
}}, \
onEvent: function(cb) {{ \
if (typeof cb !== \"function\") {{ return function(){{}}; }} \
speechListeners.push(cb); \
return function() {{ var idx = speechListeners.indexOf(cb); if (idx >= 0) {{ speechListeners.splice(idx, 1); }} }}; \
}} \
}};\n\
}})();"
    )
}

/// アップデータ状態スナップショットを WebView へ安全にプッシュする JS 文を生成する。
pub fn build_updater_state_push_script(snapshot: &UpdaterStateSnapshot) -> Option<String> {
    let raw_json = serde_json::to_string(snapshot).ok()?;
    let safe_json = escape_json_for_js(&raw_json);
    Some(format!(
        "window.__NEXUM_TRIGGER_UPDATER_STATE__ && window.__NEXUM_TRIGGER_UPDATER_STATE__({safe_json});"
    ))
}

/// メイン WebView が存在し許可オリジンにいる場合のみ、アップデータ状態スナップショットを WebView へ通知する。
pub fn emit_updater_state(app: &AppHandle, snapshot: &UpdaterStateSnapshot) {
    let Some(webview) = app.get_webview(MAIN_WINDOW_LABEL) else {
        return;
    };
    if !webview
        .url()
        .ok()
        .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return;
    }
    if let Some(script) = build_updater_state_push_script(snapshot) {
        let _ = webview.eval(script);
    }
}

/// ウィンドウ閉鎖確認イベントを WebView へ安全にプッシュする JS 文を生成する。
pub fn build_close_requested_push_script() -> &'static str {
    "window.__NEXUM_TRIGGER_CLOSE_REQUESTED__ && window.__NEXUM_TRIGGER_CLOSE_REQUESTED__();"
}

/// メイン WebView が存在し許可オリジンにいる場合のみ、閉鎖確認イベントを WebView へ通知する。
pub fn emit_close_requested(app: &AppHandle) -> bool {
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
    webview.eval(build_close_requested_push_script()).is_ok()
}

/// 最大化状態の変化を WebView へ安全にプッシュする JS 文を生成する。
pub fn build_maximize_changed_push_script(maximized: bool) -> String {
    format!(
        "window.__NEXUM_TRIGGER_MAXIMIZE_CHANGED__ && window.__NEXUM_TRIGGER_MAXIMIZE_CHANGED__({maximized});"
    )
}

/// メイン WebView が存在し許可オリジンにいる場合のみ、最大化状態変化を WebView へ通知する。
pub fn emit_maximize_changed(app: &AppHandle, maximized: bool) {
    let Some(webview) = app.get_webview(MAIN_WINDOW_LABEL) else {
        return;
    };
    if !webview
        .url()
        .ok()
        .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return;
    }
    let _ = webview.eval(build_maximize_changed_push_script(maximized));
}

/// ファイル D&D ペイロードを WebView へ安全にプッシュする JS 文を生成する。
pub fn build_file_drop_push_script(payload: &DesktopFileDropPayload) -> Option<String> {
    let raw_json = serde_json::to_string(payload).ok()?;
    let safe_json = escape_json_for_js(&raw_json);
    Some(format!(
        "window.__NEXUM_TRIGGER_FILE_DROP__ && window.__NEXUM_TRIGGER_FILE_DROP__({safe_json});"
    ))
}

/// メイン WebView が存在し許可オリジンにいる場合のみ、ファイル D&D イベントを WebView へ通知する。
pub fn emit_file_drop(app: &AppHandle, payload: &DesktopFileDropPayload) -> bool {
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
    if let Some(script) = build_file_drop_push_script(payload) {
        return webview.eval(script).is_ok();
    }
    false
}

/// 選択された閉鎖アクション（トレイ常駐 / アプリのみ終了 / デーモン含め完全終了）を実行する。
pub fn execute_close_action(app: &AppHandle, action: CloseAction) {
    match action {
        CloseAction::Tray => {
            if app.state::<AppRuntimeState>().is_shutting_down() {
                return;
            }
            hide_main_window_to_tray(app);
        }
        CloseAction::QuitApp => {
            let state = app.state::<AppRuntimeState>();
            if !state.try_begin_shutdown() {
                return;
            }
            crate::speech::stop_active_recognition(app);
            crate::browser::close_integrated_browser(app);
            state.request_explicit_exit();
            app.exit(0);
        }
        CloseAction::QuitAll => {
            let state = app.state::<AppRuntimeState>();
            if !state.try_begin_shutdown() {
                return;
            }
            crate::speech::stop_active_recognition(app);
            crate::browser::close_integrated_browser(app);
            // 体感応答としてメインウィンドウを即座に非表示化するが、
            // explicit_exit はデーモン停止完了後の app_handle.exit(0) 直前まで立てない。
            if let Some(window) = app.get_window(MAIN_WINDOW_LABEL) {
                let _ = window.hide();
            }
            let app_handle = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = app_handle.state::<AppRuntimeState>();
                // ユーザー明示の完全終了のため、稼働中ワーカーも含めてクリーン停止する。
                if let Some(bootstrap) = state.latest_bootstrap_for_shutdown().await
                    && let Err(err) = daemon::shutdown_daemon(&bootstrap, false).await
                {
                    eprintln!("failed to shutdown daemon: {err}");
                }
                state.request_explicit_exit();
                app_handle.exit(0);
            });
        }
    }
}

/// `WindowEvent::CloseRequested` およびカスタムタイトルバーの `×` ボタンからの共通閉鎖ハンドラ。
///
/// OS のウィンドウ閉鎖をそのまま通過させるべき場合は `true`、
/// アプリ側で処理済み（`api.prevent_close()` が必要）の場合は `false` を返す。
pub fn handle_main_window_close_request(app: &AppHandle) -> bool {
    let state = app.state::<AppRuntimeState>();
    let allowed_origin = app
        .get_webview(MAIN_WINDOW_LABEL)
        .and_then(|w| w.url().ok())
        .is_some_and(|u| is_allowed_webview_url(&u));

    let decision = decide_close_request(
        state.close_behavior(),
        state.is_explicit_exit(),
        state.is_shutting_down(),
        state.residency.phase() == MainWindowPhase::Releasing,
        state.bench.is_enabled(),
        state.is_close_dialog_ready(),
        allowed_origin,
    );

    match decision {
        CloseRequestDecision::AllowClose => true,
        CloseRequestDecision::IgnoreWhileShuttingDown => false,
        CloseRequestDecision::HideToTray => {
            hide_main_window_to_tray(app);
            false
        }
        CloseRequestDecision::QuitApp => {
            execute_close_action(app, CloseAction::QuitApp);
            false
        }
        CloseRequestDecision::QuitAll => {
            execute_close_action(app, CloseAction::QuitAll);
            false
        }
        CloseRequestDecision::PromptWebview => {
            if !emit_close_requested(app) {
                hide_main_window_to_tray(app);
            }
            false
        }
    }
}

/// メインウィンドウを表示する。Stage 1 非表示時は即時 Warm 復帰、Stage 2 破棄済みなら動的再生成する。
pub fn show_or_create_main_window(
    app: &AppHandle,
    brand: &BrandConfig,
    visible: bool,
) -> tauri::Result<Option<Window>> {
    let state = app.state::<AppRuntimeState>();
    match state.residency.begin_show_or_reopen(visible) {
        ShowAction::QueuedAfterRelease | ShowAction::AlreadyCreating => {
            return Ok(None);
        }
        ShowAction::ReuseExisting {
            was_hidden,
            reopen_seq,
        } => {
            if let Some(window) = app.get_window(MAIN_WINDOW_LABEL) {
                if visible {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                    crate::browser::restore_integrated_browser_after_tray(app);
                }
                if (was_hidden || state.bench.is_enabled())
                    && let Some(webview) = app.get_webview(MAIN_WINDOW_LABEL)
                {
                    let hidden_bench = !visible;
                    let _ = webview.eval(format!(
                        "window.__NEXUM_TRIGGER_WARM_SHOWN__ && window.__NEXUM_TRIGGER_WARM_SHOWN__({reopen_seq}, {hidden_bench});"
                    ));
                }
                return Ok(Some(window));
            }
            return Ok(None);
        }
        ShowAction::CreateNew => {}
    }

    state.set_close_dialog_ready(false);
    let cached_bootstrap = state.cached_bootstrap_if_disk_matches();
    let init_script = build_initialization_script(cached_bootstrap.as_ref());

    let mut builder = apply_platform_window_chrome(
        WebviewWindowBuilder::new(app, MAIN_WINDOW_LABEL, WebviewUrl::App("index.html".into()))
            .title(&brand.app_name)
            .inner_size(1280.0, 820.0)
            .min_inner_size(800.0, 560.0)
            .visible(visible)
            .on_navigation(is_allowed_webview_url)
            .initialization_script(&init_script),
    );
    if let Some(webview_data_dir) = isolated_webview_data_dir(state.data_dir(), brand) {
        builder = builder.data_directory(webview_data_dir);
    }

    let window = match builder.build() {
        Ok(win) => win,
        Err(err) => {
            state.residency.abort_create();
            return Err(err);
        }
    };
    let (_reopen_seq, promote_visible) = state.residency.complete_create();
    state.set_maximized_state(window.is_maximized().unwrap_or(false));

    // unstable 有効時は子 WebView に届くため、ウィンドウ側では購読しない。
    let app_for_drop = app.clone();
    window.on_webview_event(move |event| {
        if let tauri::WebviewEvent::DragDrop(event) = event {
            handle_drag_drop_event(&app_for_drop, event);
        }
    });
    let app_for_event = app.clone();
    let brand_for_event = brand.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            if !handle_main_window_close_request(&app_for_event) {
                api.prevent_close();
            }
        }
        WindowEvent::Resized(_) => {
            if let Some(win) = app_for_event.get_window(MAIN_WINDOW_LABEL)
                && let Ok(maximized) = win.is_maximized()
            {
                let st = app_for_event.state::<AppRuntimeState>();
                if st.update_maximized_state(maximized) {
                    emit_maximize_changed(&app_for_event, maximized);
                }
            }
        }
        WindowEvent::Destroyed => {
            crate::speech::stop_active_recognition(&app_for_event);
            crate::browser::close_integrated_browser(&app_for_event);
            let st = app_for_event.state::<AppRuntimeState>();
            st.set_close_dialog_ready(false);
            let pending = st.residency.complete_release();
            if let Some(reopen_visible) = pending
                && !st.is_explicit_exit()
                && !st.is_shutting_down()
            {
                let app_reopen = app_for_event.clone();
                let brand_reopen = brand_for_event.clone();
                let _ = app_for_event.run_on_main_thread(move || {
                    if let Err(err) =
                        show_or_create_main_window(&app_reopen, &brand_reopen, reopen_visible)
                    {
                        eprintln!("failed to recreate main window after release: {err}");
                    }
                });
            }
        }
        _ => {}
    });

    if visible || promote_visible {
        if promote_visible && !visible {
            let _ = window.show();
        }
        let _ = window.set_focus();
    }
    Ok(app.get_window(MAIN_WINDOW_LABEL))
}

fn handle_drag_drop_event(app: &AppHandle, drag_event: &DragDropEvent) {
    let Some(webview) = app.get_webview(MAIN_WINDOW_LABEL) else {
        return;
    };
    if !webview
        .url()
        .ok()
        .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return;
    }
    let scale_factor = app
        .get_window(MAIN_WINDOW_LABEL)
        .and_then(|win| win.scale_factor().ok())
        .unwrap_or(1.0);
    let runtime_state = app.state::<AppRuntimeState>();
    let payload = match drag_event {
        DragDropEvent::Enter { paths, position } => {
            let (x, y) = physical_to_logical(position.x, position.y, scale_factor);
            let items = inspect_drag_enter_entries(paths, runtime_state.data_dir());
            DesktopFileDropPayload {
                phase: DesktopFileDropPhase::Enter,
                x: Some(x),
                y: Some(y),
                items: Some(items),
            }
        }
        DragDropEvent::Over { position } => {
            let (x, y) = physical_to_logical(position.x, position.y, scale_factor);
            DesktopFileDropPayload {
                phase: DesktopFileDropPhase::Over,
                x: Some(x),
                y: Some(y),
                items: None,
            }
        }
        DragDropEvent::Drop { paths, position } => {
            let (x, y) = physical_to_logical(position.x, position.y, scale_factor);
            let dropped_registry = app.state::<RecentDroppedPaths>();
            let items = dropped_registry.record_dropped_paths(paths, runtime_state.data_dir());
            DesktopFileDropPayload {
                phase: DesktopFileDropPhase::Drop,
                x: Some(x),
                y: Some(y),
                items: Some(items),
            }
        }
        DragDropEvent::Leave => DesktopFileDropPayload {
            phase: DesktopFileDropPhase::Leave,
            x: None,
            y: None,
            items: None,
        },
        _ => return,
    };
    let _ = emit_file_drop(app, &payload);
}

/// Stage 1: メインウィンドウを即座に非表示化し、アイドル解放タイマーを開始する（`0` 秒時は即 Stage 2）。
pub fn hide_main_window_to_tray(app: &AppHandle) -> bool {
    crate::speech::stop_active_recognition(app);
    crate::browser::hide_integrated_browser(app);

    let state = app.state::<AppRuntimeState>();
    let idle_secs = state.residency.idle_release_secs();
    if idle_secs == 0 {
        return release_main_window_webview(app);
    }

    if let Some(window) = app.get_window(MAIN_WINDOW_LABEL) {
        let Some(expected_gen) = state.residency.enter_hidden_warm() else {
            return false;
        };
        let _ = window.hide();

        let app_handle = app.clone();
        let brand = state.brand().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(idle_secs)).await;
            let st = app_handle.state::<AppRuntimeState>();
            if st.is_explicit_exit() || st.is_shutting_down() {
                return;
            }
            if let Some(release_gen) = st.residency.try_begin_idle_release(expected_gen) {
                destroy_main_window_on_main_thread(&app_handle, &brand, release_gen);
            }
        });
        return true;
    }
    false
}

/// Stage 2: メインウィンドウの WebView を明示的に完全破棄し、OS へメモリを返却する。
pub fn release_main_window_webview(app: &AppHandle) -> bool {
    crate::speech::stop_active_recognition(app);
    crate::browser::close_integrated_browser(app);

    if app.get_window(MAIN_WINDOW_LABEL).is_none() {
        return false;
    }
    let state = app.state::<AppRuntimeState>();
    let Some(release_gen) = state.residency.begin_explicit_release() else {
        return false;
    };
    let brand = state.brand().clone();
    destroy_main_window_on_main_thread(app, &brand, release_gen);
    true
}

fn destroy_main_window_on_main_thread(
    app: &AppHandle,
    brand: &BrandConfig,
    expected_release_gen: u64,
) {
    let app_destroy = app.clone();
    let brand_destroy = brand.clone();
    let _ = app.run_on_main_thread(move || {
        crate::speech::stop_active_recognition(&app_destroy);
        crate::browser::close_integrated_browser(&app_destroy);

        let state = app_destroy.state::<AppRuntimeState>();
        if !state
            .residency
            .is_releasing_generation(expected_release_gen)
        {
            return;
        }
        let destroy_fallback = match app_destroy.get_window(MAIN_WINDOW_LABEL) {
            Some(win) => win.destroy().is_err(),
            None => true,
        };
        if destroy_fallback {
            let pending = state.residency.complete_release();
            if let Some(reopen_visible) = pending
                && !state.is_explicit_exit()
                && !state.is_shutting_down()
                && let Err(err) =
                    show_or_create_main_window(&app_destroy, &brand_destroy, reopen_visible)
            {
                eprintln!("failed to recreate main window after release fallback: {err}");
            }
        }
    });
}

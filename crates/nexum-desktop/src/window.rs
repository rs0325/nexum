//! メインウィンドウの動的生成・ブートストラップ注入・2 段階トレイ常駐制御。

use std::time::Duration;

use nexum_contracts::NexumBootstrapConfig;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use crate::brand::BrandConfig;
use crate::state::{AppRuntimeState, MainWindowPhase, ShowAction};
use crate::updater::UpdaterStateSnapshot;

/// メインウィンドウの固定ラベル。
pub const MAIN_WINDOW_LABEL: &str = "main";

/// Tauri アプリオリジンとして許可する URL のみ `true` を返す。
pub fn is_allowed_webview_url(url: &tauri::Url) -> bool {
    matches!(
        (url.scheme(), url.host_str(), url.port()),
        ("tauri", Some("localhost"), None)
            | ("http", Some("tauri.localhost"), None)
            | ("https", Some("tauri.localhost"), None)
    )
}

/// JS 文字列内へ安全に埋め込むため `<`, `>`, `\u{2028}`, `\u{2029}` をエスケープする。
fn escape_json_for_js(raw_json: &str) -> String {
    raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// ブートストラップ・Warm 再表示・アップデータブリッジを Tauri 許可オリジン限定で注入する JS を生成する。
pub fn build_initialization_script(config: Option<&NexumBootstrapConfig>) -> String {
    let safe_json = match config {
        Some(cfg) => {
            let raw_json = serde_json::to_string(cfg).expect("NexumBootstrapConfig must serialize");
            escape_json_for_js(&raw_json)
        }
        None => "null".to_owned(),
    };

    format!(
        "(function() {{\n\
var o = window.location && window.location.origin;\n\
if (o !== \"tauri://localhost\" && o !== \"http://tauri.localhost\" && o !== \"https://tauri.localhost\") {{ return; }}\n\
window.__NEXUM_BOOTSTRAP__ = {safe_json};\n\
var warmListeners = [];\n\
var updaterListeners = [];\n\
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

/// メインウィンドウが存在し許可オリジンにいる場合のみ、アップデータ状態スナップショットを WebView へ通知する。
pub fn emit_updater_state(app: &AppHandle, snapshot: &UpdaterStateSnapshot) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    if !window
        .url()
        .ok()
        .is_some_and(|u| is_allowed_webview_url(&u))
    {
        return;
    }
    if let Some(script) = build_updater_state_push_script(snapshot) {
        let _ = window.eval(script);
    }
}

/// メインウィンドウを表示する。Stage 1 非表示時は即時 Warm 復帰、Stage 2 破棄済みなら動的再生成する。
pub fn show_or_create_main_window(
    app: &AppHandle,
    brand: &BrandConfig,
    visible: bool,
) -> tauri::Result<Option<WebviewWindow>> {
    let state = app.state::<AppRuntimeState>();
    match state.residency.begin_show_or_reopen(visible) {
        ShowAction::QueuedAfterRelease | ShowAction::AlreadyCreating => {
            return Ok(None);
        }
        ShowAction::ReuseExisting {
            was_hidden,
            reopen_seq,
        } => {
            if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
                if visible {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
                if was_hidden || state.bench.is_enabled() {
                    let hidden_bench = !visible;
                    let _ = window.eval(format!(
                        "window.__NEXUM_TRIGGER_WARM_SHOWN__ && window.__NEXUM_TRIGGER_WARM_SHOWN__({reopen_seq}, {hidden_bench});"
                    ));
                }
                return Ok(Some(window));
            }
            return Ok(None);
        }
        ShowAction::CreateNew => {}
    }

    let cached_bootstrap = state.cached_bootstrap_if_disk_matches();
    let init_script = build_initialization_script(cached_bootstrap.as_ref());

    let builder =
        WebviewWindowBuilder::new(app, MAIN_WINDOW_LABEL, WebviewUrl::App("index.html".into()))
            .title(&brand.app_name)
            .inner_size(1280.0, 820.0)
            .min_inner_size(800.0, 560.0)
            .visible(visible)
            .on_navigation(is_allowed_webview_url)
            .initialization_script(&init_script);

    let window = match builder.build() {
        Ok(win) => win,
        Err(err) => {
            state.residency.abort_create();
            return Err(err);
        }
    };
    let (_reopen_seq, promote_visible) = state.residency.complete_create();

    let app_for_event = app.clone();
    let brand_for_event = brand.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            let st = app_for_event.state::<AppRuntimeState>();
            if st.is_explicit_exit() || st.residency.phase() == MainWindowPhase::Releasing {
                return;
            }
            if st.residency.idle_release_secs() == 0 {
                let _ = st.residency.begin_explicit_release();
            } else {
                api.prevent_close();
                hide_main_window_to_tray(&app_for_event);
            }
        }
        WindowEvent::Destroyed => {
            let st = app_for_event.state::<AppRuntimeState>();
            let pending = st.residency.complete_release();
            if let Some(reopen_visible) = pending
                && !st.is_explicit_exit()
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
    Ok(Some(window))
}

/// Stage 1: メインウィンドウを即座に非表示化し、アイドル解放タイマーを開始する（`0` 秒時は即 Stage 2）。
pub fn hide_main_window_to_tray(app: &AppHandle) -> bool {
    let state = app.state::<AppRuntimeState>();
    let idle_secs = state.residency.idle_release_secs();
    if idle_secs == 0 {
        return release_main_window_webview(app);
    }

    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let Some(expected_gen) = state.residency.enter_hidden_warm() else {
            return false;
        };
        let _ = window.hide();

        let app_handle = app.clone();
        let brand = state.brand().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(idle_secs)).await;
            let st = app_handle.state::<AppRuntimeState>();
            if st.is_explicit_exit() {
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
    if app.get_webview_window(MAIN_WINDOW_LABEL).is_none() {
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
        let state = app_destroy.state::<AppRuntimeState>();
        if !state
            .residency
            .is_releasing_generation(expected_release_gen)
        {
            return;
        }
        let destroy_fallback = match app_destroy.get_webview_window(MAIN_WINDOW_LABEL) {
            Some(win) => win.destroy().is_err(),
            None => true,
        };
        if destroy_fallback {
            let pending = state.residency.complete_release();
            if let Some(reopen_visible) = pending
                && !state.is_explicit_exit()
                && let Err(err) =
                    show_or_create_main_window(&app_destroy, &brand_destroy, reopen_visible)
            {
                eprintln!("failed to recreate main window after release fallback: {err}");
            }
        }
    });
}

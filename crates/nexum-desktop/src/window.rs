//! メインウィンドウの動的生成・ブートストラップ注入・WebView 完全解放。

use nexum_contracts::NexumBootstrapConfig;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::brand::BrandConfig;
use crate::state::AppRuntimeState;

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

/// `window.__NEXUM_BOOTSTRAP__` と `window.__NEXUM_ON_UI_READY__` を安全に注入する JS を生成する。
pub fn build_initialization_script(config: &NexumBootstrapConfig) -> String {
    let raw_json = serde_json::to_string(config).expect("NexumBootstrapConfig must serialize");
    let safe_json = raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");

    format!(
        "(function() {{\n\
var o = window.location && window.location.origin;\n\
if (o !== \"tauri://localhost\" && o !== \"http://tauri.localhost\" && o !== \"https://tauri.localhost\") {{ return; }}\n\
window.__NEXUM_BOOTSTRAP__ = {safe_json};\n\
window.__NEXUM_ON_UI_READY__ = function(detail) {{ \
if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {{ \
window.__TAURI_INTERNALS__.invoke(\"report_ui_ready\", {{ uiReadyEpochMs: (detail && detail.uiReadyEpochMs) || Date.now() }}).catch(function(){{}}); \
}} \
}};\n\
}})();"
    )
}

/// メインウィンドウを表示する。破棄済みであれば最新の起動設定を注入して再生成する。
pub fn show_or_create_main_window(
    app: &AppHandle,
    brand: &BrandConfig,
    visible: bool,
) -> tauri::Result<WebviewWindow> {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        if visible {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
        return Ok(window);
    }

    let state = app.state::<AppRuntimeState>();
    let bootstrap = state.refresh_bootstrap_for_launch();
    let init_script = build_initialization_script(&bootstrap);

    let builder =
        WebviewWindowBuilder::new(app, MAIN_WINDOW_LABEL, WebviewUrl::App("index.html".into()))
            .title(&brand.app_name)
            .inner_size(1280.0, 820.0)
            .min_inner_size(800.0, 560.0)
            .visible(visible)
            .on_navigation(is_allowed_webview_url)
            .initialization_script(&init_script);

    let window = builder.build()?;
    if visible {
        let _ = window.set_focus();
    }
    Ok(window)
}

/// メインウィンドウを実際に破棄し、WebView プロセスとメモリを解放する。
pub fn close_and_release_main_window(app: &AppHandle) -> bool {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let _ = window.close();
        return true;
    }
    false
}

//! システムトレイ常駐とメニュー操作。

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

use crate::brand::BrandConfig;
use crate::daemon;
use crate::state::AppRuntimeState;
use crate::window::{close_and_release_main_window, show_or_create_main_window};

pub const MENU_ID_SHOW: &str = "show";
pub const MENU_ID_HIDE_RELEASE: &str = "hide_release";
pub const MENU_ID_QUIT_APP: &str = "quit_app";
pub const MENU_ID_QUIT_ALL: &str = "quit_all";

/// システムトレイアイコンとメニューを構築して登録する。
pub fn setup_tray(app: &AppHandle, brand: &BrandConfig) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, MENU_ID_SHOW, "ウィンドウを表示", true, None::<&str>)?;
    let hide_release = MenuItem::with_id(
        app,
        MENU_ID_HIDE_RELEASE,
        "ウィンドウを閉じて常駐",
        true,
        None::<&str>,
    )?;
    let quit_app = MenuItem::with_id(
        app,
        MENU_ID_QUIT_APP,
        "アプリを終了（デーモン継続）",
        true,
        None::<&str>,
    )?;
    let quit_all = MenuItem::with_id(
        app,
        MENU_ID_QUIT_ALL,
        "デーモンを含めて完全終了",
        true,
        None::<&str>,
    )?;

    let menu = Menu::with_items(app, &[&show, &hide_release, &quit_app, &quit_all])?;

    let mut builder = TrayIconBuilder::with_id(format!("{}-tray", brand.cli_name))
        .tooltip(&brand.app_name)
        .menu(&menu)
        .show_menu_on_left_click(false);

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    let brand_for_menu = brand.clone();
    let brand_for_click = brand.clone();

    builder
        .on_menu_event(move |app, event| match event.id().as_ref() {
            MENU_ID_SHOW => {
                if let Err(err) = show_or_create_main_window(app, &brand_for_menu, true) {
                    eprintln!("failed to open main window: {err}");
                }
            }
            MENU_ID_HIDE_RELEASE => {
                close_and_release_main_window(app);
            }
            MENU_ID_QUIT_APP => {
                app.state::<AppRuntimeState>().request_explicit_exit();
                app.exit(0);
            }
            MENU_ID_QUIT_ALL => {
                let app_handle = app.clone();
                let bootstrap = app.state::<AppRuntimeState>().bootstrap_snapshot();
                app.state::<AppRuntimeState>().request_explicit_exit();
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = daemon::shutdown_daemon(&bootstrap).await {
                        eprintln!("failed to shutdown daemon: {err}");
                    }
                    app_handle.exit(0);
                });
            }
            _ => {}
        })
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Err(err) = show_or_create_main_window(app, &brand_for_click, true) {
                    eprintln!("failed to open main window from tray click: {err}");
                }
            }
        })
        .build(app)?;

    Ok(())
}

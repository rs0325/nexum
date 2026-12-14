use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nexum_desktop::bench::BenchState;
use nexum_desktop::brand::{BrandConfig, default_data_dir};
use nexum_desktop::close_behavior::{
    CloseAction, CloseBehavior, CloseRequestDecision, DESKTOP_SETTINGS_FILE_NAME,
    DESKTOP_SETTINGS_SCHEMA_VERSION, DesktopCloseBehaviorSnapshot, DesktopSettingsFile,
    MAX_DESKTOP_SETTINGS_BYTES, decide_close_request, load_close_behavior, save_close_behavior,
    settings_file_path,
};
use nexum_desktop::daemon::daemon_port_override_for_data_dir;
use nexum_desktop::state::{
    AppRuntimeState, DEFAULT_IDLE_RELEASE_SECS, is_isolated_data_dir, parse_cli_args,
    resolve_data_dir,
};
use nexum_desktop::window::{
    build_close_requested_push_script, build_initialization_script,
    build_maximize_changed_push_script, desktop_platform_name, isolated_webview_data_dir,
    uses_custom_titlebar,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexum-desktop-close-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn try_create_file_symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn try_create_file_symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(original, link)
}

#[test]
fn close_behavior_json_contract_matches_env_d_ts() {
    assert_eq!(
        serde_json::to_string(&CloseBehavior::Ask).expect("serialize ask"),
        "\"ask\""
    );
    assert_eq!(
        serde_json::to_string(&CloseBehavior::Tray).expect("serialize tray"),
        "\"tray\""
    );
    assert_eq!(
        serde_json::to_string(&CloseBehavior::QuitApp).expect("serialize quit_app"),
        "\"quit_app\""
    );
    assert_eq!(
        serde_json::to_string(&CloseBehavior::QuitAll).expect("serialize quit_all"),
        "\"quit_all\""
    );

    assert_eq!(
        serde_json::to_string(&CloseAction::Tray).expect("serialize action tray"),
        "\"tray\""
    );
    assert_eq!(
        serde_json::to_string(&CloseAction::QuitApp).expect("serialize action quit_app"),
        "\"quit_app\""
    );
    assert_eq!(
        serde_json::to_string(&CloseAction::QuitAll).expect("serialize action quit_all"),
        "\"quit_all\""
    );

    let snap = DesktopCloseBehaviorSnapshot {
        behavior: CloseBehavior::QuitApp,
    };
    let snap_val = serde_json::to_value(snap).expect("serialize snapshot");
    assert_eq!(snap_val, serde_json::json!({ "behavior": "quit_app" }));

    assert_eq!(CloseBehavior::from(CloseAction::Tray), CloseBehavior::Tray);
    assert_eq!(
        CloseBehavior::from(CloseAction::QuitApp),
        CloseBehavior::QuitApp
    );
    assert_eq!(
        CloseBehavior::from(CloseAction::QuitAll),
        CloseBehavior::QuitAll
    );
}

#[test]
fn desktop_settings_round_trip_all_modes_and_runtime_state_reload() {
    let tmp = TempDirGuard::new("roundtrip");
    assert_eq!(load_close_behavior(&tmp.path), CloseBehavior::Ask);

    let all_modes = [
        CloseBehavior::Ask,
        CloseBehavior::Tray,
        CloseBehavior::QuitApp,
        CloseBehavior::QuitAll,
    ];

    for behavior in all_modes {
        save_close_behavior(&tmp.path, behavior).expect("save close behavior");
        assert_eq!(load_close_behavior(&tmp.path), behavior);

        let raw = fs::read_to_string(settings_file_path(&tmp.path)).expect("read settings file");
        let parsed: DesktopSettingsFile = serde_json::from_str(&raw).expect("parse settings json");
        assert_eq!(parsed.schema_version, DESKTOP_SETTINGS_SCHEMA_VERSION);
        assert_eq!(parsed.close_behavior, behavior);

        // 一時ファイルが残留していないことを確認する。
        let entries: Vec<String> = fs::read_dir(&tmp.path)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![DESKTOP_SETTINGS_FILE_NAME.to_owned()]);
    }

    // AppRuntimeState 経由の更新と再起動相当の再読込を検証する。
    let state = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    assert_eq!(state.close_behavior(), CloseBehavior::QuitAll);

    let updated = state
        .set_close_behavior(CloseBehavior::Tray)
        .expect("update close behavior via state");
    assert_eq!(
        updated,
        DesktopCloseBehaviorSnapshot {
            behavior: CloseBehavior::Tray
        }
    );
    assert_eq!(state.close_behavior_snapshot(), updated);

    let reloaded = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    assert_eq!(reloaded.close_behavior(), CloseBehavior::Tray);
}

#[test]
fn desktop_settings_corrupted_oversized_or_directory_falls_back_to_ask() {
    let tmp = TempDirGuard::new("corrupted");
    let path = settings_file_path(&tmp.path);

    // 破損 JSON
    fs::write(&path, "{not valid json").expect("write invalid json");
    assert_eq!(load_close_behavior(&tmp.path), CloseBehavior::Ask);

    // 未知のモード値
    fs::write(
        &path,
        r#"{"schema_version":1,"close_behavior":"unknown_mode"}"#,
    )
    .expect("write unknown mode");
    assert_eq!(load_close_behavior(&tmp.path), CloseBehavior::Ask);

    // 上限サイズ超過
    let oversized = " ".repeat((MAX_DESKTOP_SETTINGS_BYTES as usize) + 64);
    fs::write(&path, oversized).expect("write oversized file");
    assert_eq!(load_close_behavior(&tmp.path), CloseBehavior::Ask);

    // 通常ファイルではなくディレクトリが置かれている場合
    fs::remove_file(&path).expect("remove oversized");
    fs::create_dir(&path).expect("create dir at settings path");
    assert_eq!(load_close_behavior(&tmp.path), CloseBehavior::Ask);
    assert!(save_close_behavior(&tmp.path, CloseBehavior::Tray).is_err());
}

#[test]
fn desktop_settings_rejects_symlink_on_load_and_save() {
    let data_dir = TempDirGuard::new("symlink-data");
    let outside_dir = TempDirGuard::new("symlink-outside");
    let outside_target = outside_dir.path.join("external-settings.json");
    let original_content = r#"{"schema_version":1,"close_behavior":"quit_all"}"#;
    fs::write(&outside_target, original_content).expect("write external file");

    let link_path = settings_file_path(&data_dir.path);
    match try_create_file_symlink(&outside_target, &link_path) {
        Ok(()) => {}
        Err(err)
            if cfg!(windows)
                && (err.kind() == std::io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(1314)) =>
        {
            eprintln!("skipping symlink assertion on Windows without symlink privilege: {err}");
            return;
        }
        Err(err) => panic!("failed to create test symlink: {err}"),
    }

    // 読み込み時はシンボリックリンク先を無視して既定値 Ask へフォールバックする。
    assert_eq!(load_close_behavior(&data_dir.path), CloseBehavior::Ask);

    // 書き込み時はエラーで拒否し、リンク先ファイルを一切変更しない。
    let save_err = save_close_behavior(&data_dir.path, CloseBehavior::Tray)
        .expect_err("saving through symlink must fail");
    assert_eq!(save_err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        fs::read_to_string(&outside_target).expect("read outside target"),
        original_content
    );
}

#[test]
fn close_request_decision_table_prevents_deadlock_across_all_states() {
    let behaviors = [
        CloseBehavior::Ask,
        CloseBehavior::Tray,
        CloseBehavior::QuitApp,
        CloseBehavior::QuitAll,
    ];

    // explicit_exit が true の場合は shutdown_in_progress に関わらず常に AllowClose
    for behavior in behaviors {
        for shutting_down in [false, true] {
            for releasing in [false, true] {
                for bench in [false, true] {
                    for ready in [false, true] {
                        for origin in [false, true] {
                            assert_eq!(
                                decide_close_request(
                                    behavior,
                                    true,
                                    shutting_down,
                                    releasing,
                                    bench,
                                    ready,
                                    origin,
                                ),
                                CloseRequestDecision::AllowClose
                            );
                        }
                    }
                }
            }
        }
    }

    // shutdown_in_progress && !explicit_exit の間は AllowClose や再 QuitAll にならず無視する
    for behavior in behaviors {
        for releasing in [false, true] {
            for bench in [false, true] {
                for ready in [false, true] {
                    for origin in [false, true] {
                        assert_eq!(
                            decide_close_request(
                                behavior, false, true, releasing, bench, ready, origin,
                            ),
                            CloseRequestDecision::IgnoreWhileShuttingDown
                        );
                    }
                }
            }
        }
    }

    // 非終了中に is_releasing が true の場合は常に AllowClose
    for behavior in behaviors {
        for bench in [false, true] {
            for ready in [false, true] {
                for origin in [false, true] {
                    assert_eq!(
                        decide_close_request(behavior, false, false, true, bench, ready, origin),
                        CloseRequestDecision::AllowClose
                    );
                }
            }
        }
    }

    // ベンチマークモード時は全モードでトレイ常駐へフォールバック
    for behavior in behaviors {
        for ready in [false, true] {
            for origin in [false, true] {
                assert_eq!(
                    decide_close_request(behavior, false, false, false, true, ready, origin),
                    CloseRequestDecision::HideToTray
                );
            }
        }
    }

    // 通常動作時の 4 モード × WebView 準備状態 × オリジン許可
    for ready in [false, true] {
        for origin in [false, true] {
            assert_eq!(
                decide_close_request(
                    CloseBehavior::Tray,
                    false,
                    false,
                    false,
                    false,
                    ready,
                    origin
                ),
                CloseRequestDecision::HideToTray
            );
            assert_eq!(
                decide_close_request(
                    CloseBehavior::QuitApp,
                    false,
                    false,
                    false,
                    false,
                    ready,
                    origin
                ),
                CloseRequestDecision::QuitApp
            );
            assert_eq!(
                decide_close_request(
                    CloseBehavior::QuitAll,
                    false,
                    false,
                    false,
                    false,
                    ready,
                    origin
                ),
                CloseRequestDecision::QuitAll
            );

            let expected_ask = if ready && origin {
                CloseRequestDecision::PromptWebview
            } else {
                CloseRequestDecision::HideToTray
            };
            assert_eq!(
                decide_close_request(
                    CloseBehavior::Ask,
                    false,
                    false,
                    false,
                    false,
                    ready,
                    origin
                ),
                expected_ask
            );
        }
    }
}

#[test]
fn initialization_script_exposes_close_and_window_bridges_matching_env_d_ts() {
    let script = build_initialization_script(None);

    // window.__NEXUM_CLOSE__
    assert!(script.contains("window.__NEXUM_CLOSE__ = {"));
    assert!(script.contains("getBehavior: function()"));
    assert!(script.contains("desktop_get_close_behavior"));
    assert!(script.contains("setBehavior: function(behavior)"));
    assert!(script.contains("desktop_set_close_behavior"));
    assert!(script.contains("executeAction: function(opts)"));
    assert!(script.contains("desktop_execute_close_action"));
    assert!(script.contains("onCloseRequested: function(cb)"));
    assert!(script.contains("window.__NEXUM_TRIGGER_CLOSE_REQUESTED__ = function()"));
    assert!(script.contains("var delivered = false;"));
    assert!(script.contains("try { list[i](); delivered = true; } catch (_) {}"));
    assert!(script.contains("if (!delivered) {"));
    assert!(script.contains("desktop_close_fallback_tray"));
    assert!(script.contains("nexum:close-requested"));

    // window.__NEXUM_WINDOW__
    assert!(script.contains("window.__NEXUM_WINDOW__ = {"));
    assert!(script.contains("minimize: function()"));
    assert!(script.contains("desktop_window_minimize"));
    assert!(script.contains("toggleMaximize: function()"));
    assert!(script.contains("desktop_window_toggle_maximize"));
    assert!(script.contains("isMaximized: function()"));
    assert!(script.contains("desktop_window_is_maximized"));
    assert!(script.contains("startDragging: function()"));
    assert!(script.contains("desktop_window_start_dragging"));
    assert!(script.contains("requestClose: function()"));
    assert!(script.contains("desktop_window_request_close"));
    assert!(script.contains(&format!("platform: \"{}\"", desktop_platform_name())));
    assert!(script.contains(&format!("customTitlebar: {}", uses_custom_titlebar())));
    assert!(script.contains("onMaximizeChanged: function(cb)"));
    assert!(script.contains("window.__NEXUM_TRIGGER_MAXIMIZE_CHANGED__ = function(maximized)"));

    // プッシュスクリプト
    assert!(build_close_requested_push_script().contains("__NEXUM_TRIGGER_CLOSE_REQUESTED__"));
    assert!(
        build_maximize_changed_push_script(true)
            .contains("__NEXUM_TRIGGER_MAXIMIZE_CHANGED__(true)")
    );
    assert!(
        build_maximize_changed_push_script(false)
            .contains("__NEXUM_TRIGGER_MAXIMIZE_CHANGED__(false)")
    );
}

#[test]
fn runtime_state_tracks_close_dialog_ready_and_maximized_transitions() {
    let tmp = TempDirGuard::new("state-flags");
    let state = AppRuntimeState::new(
        BrandConfig::load(),
        tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );

    assert!(!state.is_close_dialog_ready());
    state.set_close_dialog_ready(true);
    assert!(state.is_close_dialog_ready());
    state.set_close_dialog_ready(false);
    assert!(!state.is_close_dialog_ready());

    state.set_maximized_state(false);
    assert!(!state.update_maximized_state(false));
    assert!(state.update_maximized_state(true));
    assert!(!state.update_maximized_state(true));
    assert!(state.update_maximized_state(false));

    // 単一フライト終了ガードは初回のみ true を返す
    assert!(!state.is_shutting_down());
    assert!(state.try_begin_shutdown());
    assert!(state.is_shutting_down());
    assert!(!state.try_begin_shutdown());
    assert!(!state.try_begin_shutdown());
    assert!(state.is_shutting_down());
}

#[test]
fn data_dir_resolution_isolates_cli_and_env_overrides_from_default_environment() {
    let brand = BrandConfig::load();
    let default_dir = default_data_dir(&brand);
    let env_tmp = TempDirGuard::new("env-isolated");
    let cli_tmp = TempDirGuard::new("cli-isolated");

    // 未指定時は OS 既定ディレクトリ（非隔離・既定ポート）
    let resolved_default = resolve_data_dir(None, None, &brand);
    assert_eq!(resolved_default.path, default_dir);
    assert!(!resolved_default.is_isolated);
    assert!(!is_isolated_data_dir(&resolved_default.path, &brand));
    assert_eq!(
        daemon_port_override_for_data_dir(&brand, &resolved_default.path),
        None
    );

    // 空白のみの NEXUM_DATA_DIR は無視される
    let resolved_blank_env = resolve_data_dir(None, Some(OsStr::new("   ")), &brand);
    assert_eq!(resolved_blank_env.path, default_dir);
    assert!(!resolved_blank_env.is_isolated);

    // NEXUM_DATA_DIR 指定時は隔離扱い・一時ポート 0 を割り当て
    let resolved_env = resolve_data_dir(None, Some(env_tmp.path.as_os_str()), &brand);
    assert_eq!(resolved_env.path, env_tmp.path);
    assert!(resolved_env.is_isolated);
    assert!(is_isolated_data_dir(&resolved_env.path, &brand));
    assert_eq!(
        daemon_port_override_for_data_dir(&brand, &resolved_env.path),
        Some(0)
    );

    // CLI --data-dir は NEXUM_DATA_DIR より優先される
    let cli_opts = parse_cli_args(["--data-dir", cli_tmp.path.to_str().expect("utf-8 path")])
        .expect("parse cli")
        .expect("not help");
    let resolved_cli = resolve_data_dir(cli_opts.data_dir, Some(env_tmp.path.as_os_str()), &brand);
    assert_eq!(resolved_cli.path, cli_tmp.path);
    assert!(resolved_cli.is_isolated);
    assert_eq!(
        daemon_port_override_for_data_dir(&brand, &resolved_cli.path),
        Some(0)
    );

    // 明示的に既定ディレクトリを指定した場合は非隔離扱い
    let resolved_explicit_default = resolve_data_dir(Some(default_dir.clone()), None, &brand);
    assert_eq!(resolved_explicit_default.path, default_dir);
    assert!(!resolved_explicit_default.is_isolated);
    assert_eq!(
        daemon_port_override_for_data_dir(&brand, &resolved_explicit_default.path),
        None
    );

    // 2 つの隔離データディレクトリ間で desktop-settings.json が相互干渉しないことを確認
    let state_a = AppRuntimeState::new(
        brand.clone(),
        env_tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    let state_b = AppRuntimeState::new(
        brand,
        cli_tmp.path.clone(),
        DEFAULT_IDLE_RELEASE_SECS,
        BenchState::disabled(),
    );
    state_a
        .set_close_behavior(CloseBehavior::QuitApp)
        .expect("save state_a");
    state_b
        .set_close_behavior(CloseBehavior::Tray)
        .expect("save state_b");
    assert_eq!(load_close_behavior(&env_tmp.path), CloseBehavior::QuitApp);
    assert_eq!(load_close_behavior(&cli_tmp.path), CloseBehavior::Tray);
}

#[test]
fn isolated_webview_data_dir_returns_subdir_only_when_isolated() {
    let brand = BrandConfig::load();
    let default_dir = default_data_dir(&brand);
    let isolated_tmp = TempDirGuard::new("webview-profile");

    assert_eq!(isolated_webview_data_dir(&default_dir, &brand), None);
    assert_eq!(
        isolated_webview_data_dir(&isolated_tmp.path, &brand),
        Some(isolated_tmp.path.join("webview"))
    );
}

#[test]
fn parse_cli_args_rejects_empty_or_whitespace_only_data_dir() {
    assert!(parse_cli_args(["--data-dir"]).is_err());
    assert!(parse_cli_args(["--data-dir", ""]).is_err());
    assert!(parse_cli_args(["--data-dir", "   "]).is_err());
    assert!(parse_cli_args(["--data-dir", "\t\n "]).is_err());
}

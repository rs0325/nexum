#![forbid(unsafe_code)]

use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use nexum_desktop::browser::{
    BrowserBlockedReason, BrowserBounds, BrowserEvent, INTEGRATED_BROWSER_LABEL,
    INTEGRATED_BROWSER_PROFILE_ID, IntegratedBrowserState, MAX_BOUNDS_PX, MIN_BOUNDS_SIZE_PX,
    PostOpenAction, build_browser_event_push_script, validate_and_clamp_bounds,
    validate_browser_url,
};
use nexum_desktop::speech::{
    HRESULT_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED, SpeechBackend, SpeechErrorCode, SpeechEvent,
    SpeechStatus, SpeechUnavailableReason, build_speech_event_push_script,
    map_winrt_hresult_to_error_code, map_winrt_hresult_to_unavailable_reason, sanitize_speech_lang,
    try_claim_speech_completion,
};
use nexum_desktop::window::{MAIN_WINDOW_LABEL, build_initialization_script};

#[test]
fn validate_browser_url_allows_public_http_https_and_dev_localhost() {
    let allowed = [
        "https://github.com/org/repo",
        "http://example.com:8080/path?q=1#section",
        "http://localhost:5173/",
        "http://127.0.0.1:3000/dashboard",
        "http://[::1]:8080/api",
        "https://example.com:47820/remote",
    ];
    for raw in allowed {
        let parsed = validate_browser_url(raw, Some(47820))
            .unwrap_or_else(|err| panic!("expected {raw} to be allowed, got {err:?}"));
        assert!(matches!(parsed.scheme(), "http" | "https"));
    }
}

#[test]
fn validate_browser_url_rejects_dangerous_schemes_and_malformed_inputs() {
    let denied = [
        "",
        "   ",
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "file:///etc/passwd",
        "file:///C:/Windows/System32/cmd.exe",
        "blob:https://example.com/1234",
        "tauri://localhost/index.html",
        "ipc://localhost/desktop_pick_file",
        "http:example.com",
        "https:///foo",
        "http://\\evil.com",
        "https://example.com/\nfoo",
        "https://example.com/\0bar",
        "https://example.com/a b",
    ];
    for raw in denied {
        assert_eq!(
            validate_browser_url(raw, Some(47820)),
            Err(BrowserBlockedReason::InvalidScheme),
            "expected invalid_scheme for {raw:?}"
        );
    }
}

#[test]
fn validate_browser_url_rejects_embedded_credentials() {
    let denied = [
        "https://user:pass@example.com/",
        "http://admin@localhost:5173/",
        "https://:secret@example.com/path",
    ];
    for raw in denied {
        assert_eq!(
            validate_browser_url(raw, Some(47820)),
            Err(BrowserBlockedReason::CredentialsNotAllowed),
            "expected credentials_not_allowed for {raw:?}"
        );
    }
}

#[test]
fn validate_browser_url_blocks_nexumd_daemon_port_self_ssrf() {
    let blocked = [
        "http://127.0.0.1:47820/",
        "http://127.0.0.1:47820/rpc",
        "http://localhost:47820/health",
        "http://LOCALHOST.:47820/",
        "http://sub.localhost:47820/",
        "http://[::1]:47820/",
        "http://0.0.0.0:47820/",
        "http://0.0.0.1:47820/",
        "http://0.1.2.3:47820/",
        "http://[::ffff:127.0.0.1]:47820/",
        "http://[::ffff:0.0.0.1]:47820/",
        "http://[::127.0.0.1]:47820/",
        "http://[::0.0.0.1]:47820/",
        "http://127.0.0.2:47820/",
    ];
    for raw in blocked {
        assert_eq!(
            validate_browser_url(raw, Some(47820)),
            Err(BrowserBlockedReason::DaemonPortBlocked),
            "expected daemon_port_blocked for {raw:?}"
        );
    }

    // 同一ポート番号であっても外部ホストであれば許可される。
    assert!(validate_browser_url("https://example.com:47820/", Some(47820)).is_ok());
    // ループバックであっても別ポートのユーザー開発サーバーは許可される。
    assert!(validate_browser_url("http://127.0.0.1:5173/", Some(47820)).is_ok());
    assert!(validate_browser_url("http://localhost:3000/", Some(47820)).is_ok());
}

#[test]
fn browser_bounds_clamping_and_non_finite_rejection() {
    let clamped = validate_and_clamp_bounds(BrowserBounds {
        x: -20.0,
        y: 99_999.0,
        width: 0.0,
        height: 50_000.0,
    })
    .expect("finite bounds should clamp");
    assert_eq!(clamped.x, 0.0);
    assert_eq!(clamped.y, MAX_BOUNDS_PX);
    assert_eq!(clamped.width, MIN_BOUNDS_SIZE_PX);
    assert_eq!(clamped.height, MAX_BOUNDS_PX);

    let invalid_cases = [
        BrowserBounds {
            x: f64::NAN,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        },
        BrowserBounds {
            x: 0.0,
            y: f64::INFINITY,
            width: 800.0,
            height: 600.0,
        },
        BrowserBounds {
            x: 0.0,
            y: 0.0,
            width: f64::NEG_INFINITY,
            height: 600.0,
        },
        BrowserBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: f64::NAN,
        },
    ];
    for bad in invalid_cases {
        assert!(
            validate_and_clamp_bounds(bad).is_err(),
            "expected non-finite bounds to be rejected: {bad:?}"
        );
    }
}

#[test]
fn browser_history_stack_tracks_navigation_back_forward_and_truncate() {
    let state = IntegratedBrowserState::default();
    assert_eq!(
        state.reset_with("https://a.example/".to_owned()),
        (false, false)
    );
    assert_eq!(
        state.record_navigation("https://b.example/".to_owned()),
        (true, false)
    );
    assert_eq!(
        state.record_navigation("https://c.example/".to_owned()),
        (true, false)
    );

    let (back_url, can_back, can_fwd) = state.step_back().expect("step back to b");
    assert_eq!(back_url, "https://b.example/");
    assert!(can_back);
    assert!(can_fwd);

    // 戻る遷移の PageLoadEvent::Finished が来ても履歴を二重追加・前進破棄しない。
    assert_eq!(
        state.record_navigation("https://b.example/".to_owned()),
        (true, true)
    );

    let (fwd_url, can_back, can_fwd) = state.step_forward().expect("step forward to c");
    assert_eq!(fwd_url, "https://c.example/");
    assert!(can_back);
    assert!(!can_fwd);

    // 戻ってから別ページへ遷移すると、古い前進履歴は切り捨てられる。
    let _ = state.step_back().expect("step back to b again");
    assert_eq!(
        state.record_navigation("https://d.example/".to_owned()),
        (true, false)
    );
    assert!(state.step_forward().is_none());

    state.clear();
    assert!(state.step_back().is_none());
    assert!(state.step_forward().is_none());
}

#[test]
fn browser_event_serialization_and_push_script_escape() {
    let nav = BrowserEvent::Navigated {
        url: "https://example.com/</script>\u{2028}".to_owned(),
        can_go_back: true,
        can_go_forward: false,
    };
    let json = serde_json::to_value(&nav).expect("serialize navigated");
    assert_eq!(json["kind"], "navigated");
    assert_eq!(json["canGoBack"], true);
    assert_eq!(json["canGoForward"], false);

    let script = build_browser_event_push_script(&nav).expect("push script");
    assert!(script.contains("window.__NEXUM_TRIGGER_BROWSER_EVENT__"));
    assert!(!script.contains("</script>"));
    assert!(script.contains("\\u003c/script\\u003e"));
    assert!(script.contains("\\u2028"));

    let blocked = BrowserEvent::Blocked {
        reason: BrowserBlockedReason::DaemonPortBlocked,
    };
    let blocked_json = serde_json::to_value(&blocked).expect("serialize blocked");
    assert_eq!(blocked_json["kind"], "blocked");
    assert_eq!(blocked_json["reason"], "daemon_port_blocked");
}

#[test]
fn capabilities_default_json_restricts_ipc_to_main_webview_only() {
    let cap_text = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/capabilities/default.json"
    ))
    .expect("read capabilities/default.json");
    let cap: serde_json::Value = serde_json::from_str(&cap_text).expect("parse capability JSON");

    // Tauri v2 の windows と webviews は和集合（OR）のため、windows 指定が残っていると
    // 子 WebView (nx-integrated-browser) にも core:default 権限が漏洩する。
    let windows_absent_or_empty = match cap.get("windows") {
        None => true,
        Some(val) => val.as_array().is_some_and(Vec::is_empty),
    };
    assert!(
        windows_absent_or_empty,
        "capabilities/default.json must not specify `windows` (would grant IPC to child webviews)"
    );

    let webviews: Vec<&str> = cap["webviews"]
        .as_array()
        .expect("webviews array")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();

    assert_eq!(webviews, vec![MAIN_WINDOW_LABEL]);
    assert!(!webviews.contains(&INTEGRATED_BROWSER_LABEL));
}

#[test]
fn browser_lifecycle_generation_prevents_residual_child_and_restores_tray_visibility() {
    let state = IntegratedBrowserState::default();

    // open 中に close が割り込んだ場合は PostOpenAction::Close を返す。
    let gen1 = state.begin_open();
    assert_eq!(state.post_open_action(gen1), PostOpenAction::KeepVisible);
    let _ = state.mark_closed_and_clear();
    assert_eq!(state.post_open_action(gen1), PostOpenAction::Close);

    // open 中にトレイ格納が割り込んだ場合は PostOpenAction::Hide を返し、
    // Warm 復帰時に自動再表示対象となる。
    let gen2 = state.begin_open();
    assert!(state.mark_hidden_for_tray());
    assert_eq!(state.post_open_action(gen2), PostOpenAction::Hide);
    assert!(state.take_restore_after_tray());
    // 2 回目の復帰判定は二重発火しない。
    assert!(!state.take_restore_after_tray());

    // ユーザーが明示的に非表示（最小化）していた場合は、トレイ格納→Warm 復帰で再表示しない。
    let _ = state.mark_hidden_by_user();
    assert!(!state.mark_hidden_for_tray());
    assert!(!state.take_restore_after_tray());

    // add_child 失敗時の abort_open は世代未変化なら Closed へ戻す。
    let gen3 = state.begin_open();
    state.abort_open(gen3);
    assert!(!state.mark_hidden_for_tray());

    // プロファイル分離識別子が非ゼロの固定 16 バイトであること。
    assert_eq!(INTEGRATED_BROWSER_PROFILE_ID.len(), 16);
    assert!(INTEGRATED_BROWSER_PROFILE_ID.iter().any(|&b| b != 0));
}

#[test]
fn browser_history_rollback_and_redirect_handling() {
    let state = IntegratedBrowserState::default();

    // open 初期遷移中にリダイレクトされた場合、初期 URL を置換して戻る履歴を増やさない。
    assert_eq!(
        state.reset_with_provisional("https://a.example/".to_owned()),
        (false, false)
    );
    assert_eq!(
        state.finish_navigation("https://a.example/home".to_owned()),
        (false, false)
    );

    // navigate 後にリダイレクトされた場合、中間 URL を置換して戻る無限ループを防ぐ。
    assert_eq!(
        state.record_provisional_navigation("https://b.example/".to_owned()),
        (true, false)
    );
    assert_eq!(
        state.finish_navigation("https://b.example/login".to_owned()),
        (true, false)
    );
    let (back_url, can_back, can_fwd, rollback) = state
        .step_back_with_rollback()
        .expect("step back to a/home");
    assert_eq!(back_url, "https://a.example/home");
    assert!(!can_back);
    assert!(can_fwd);

    // 戻る操作が失敗した場合はカーソルと pending_history_url をロールバックできる。
    state.rollback_step(rollback);
    assert_eq!(
        state.current_nav_state("https://fallback.example/"),
        (true, false)
    );

    // ロールバック後に再度 step_back すると正しく a/home へ戻れる。
    let (back_url_2, can_back_2, can_fwd_2, _) = state
        .step_back_with_rollback()
        .expect("step back after rollback");
    assert_eq!(back_url_2, "https://a.example/home");
    assert!(!can_back_2);
    assert!(can_fwd_2);

    // 戻る遷移先がさらにリダイレクトされても前進履歴は維持される。
    assert_eq!(
        state.finish_navigation("https://a.example/home?v=2".to_owned()),
        (false, true)
    );

    // 進む操作の失敗時もロールバックできる。
    let (fwd_url, _, _, fwd_rollback) = state
        .step_forward_with_rollback()
        .expect("step forward to b/login");
    assert_eq!(fwd_url, "https://b.example/login");
    state.rollback_step(fwd_rollback);
    assert_eq!(
        state.current_nav_state("https://fallback.example/"),
        (false, true)
    );

    // navigate した先が直前ページへリダイレクトバックした場合は重複エントリを作らない。
    assert_eq!(
        state.record_provisional_navigation("https://c.example/bounce".to_owned()),
        (true, false)
    );
    assert_eq!(
        state.finish_navigation("https://a.example/home?v=2".to_owned()),
        (false, false)
    );
}

#[test]
fn speech_completion_cas_prevents_stale_or_duplicate_completion() {
    let generation = AtomicU64::new(5);

    // 該当世代の最初の Completed のみ成功し、世代を 1 つ進める。
    assert!(try_claim_speech_completion(&generation, 5));
    assert_eq!(generation.load(Ordering::Acquire), 6);

    // 同一世代の二重 Completed や stale 世代はすべて拒否される。
    assert!(!try_claim_speech_completion(&generation, 5));
    assert!(!try_claim_speech_completion(&generation, 4));
    assert_eq!(generation.load(Ordering::Acquire), 6);
}

#[test]
fn speech_hresult_maps_to_safe_error_codes_without_leaking_internals() {
    assert_eq!(
        map_winrt_hresult_to_error_code(HRESULT_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED),
        SpeechErrorCode::PrivacyDisabled
    );
    assert_eq!(
        map_winrt_hresult_to_unavailable_reason(HRESULT_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED),
        SpeechUnavailableReason::PrivacyDisabled
    );

    assert_eq!(
        map_winrt_hresult_to_error_code(0x8004_55A0_u32 as i32),
        SpeechErrorCode::NoMicrophone
    );
    assert_eq!(
        map_winrt_hresult_to_error_code(0x8007_0005_u32 as i32),
        SpeechErrorCode::NoMicrophone
    );
    assert_eq!(
        map_winrt_hresult_to_error_code(0x8889_0004_u32 as i32),
        SpeechErrorCode::NoMicrophone
    );
    assert_eq!(
        map_winrt_hresult_to_error_code(0x8007_04C7_u32 as i32),
        SpeechErrorCode::Cancelled
    );
    assert_eq!(
        map_winrt_hresult_to_error_code(0x8000_FFFF_u32 as i32),
        SpeechErrorCode::RecognizerUnavailable
    );

    for code in [
        SpeechErrorCode::PrivacyDisabled,
        SpeechErrorCode::NoMicrophone,
        SpeechErrorCode::RecognizerUnavailable,
        SpeechErrorCode::Cancelled,
    ] {
        let s = code.as_code();
        assert!(!s.contains("0x"), "must not leak hex HRESULT: {s}");
        assert!(!s.contains("HRESULT"), "must not leak HRESULT label: {s}");
    }
}

#[test]
fn speech_lang_sanitization_and_event_serialization() {
    assert_eq!(
        sanitize_speech_lang(Some("ja-JP")),
        Some("ja-JP".to_owned())
    );
    assert_eq!(
        sanitize_speech_lang(Some(" en-US ")),
        Some("en-US".to_owned())
    );
    assert_eq!(sanitize_speech_lang(Some("ja")), Some("ja".to_owned()));
    assert_eq!(sanitize_speech_lang(None), None);
    assert_eq!(sanitize_speech_lang(Some("")), None);
    assert_eq!(sanitize_speech_lang(Some("ja;rm -rf")), None);
    assert_eq!(sanitize_speech_lang(Some("-ja")), None);
    assert_eq!(sanitize_speech_lang(Some("ja--JP")), None);
    assert_eq!(sanitize_speech_lang(Some("ja-JP-")), None);

    let status = SpeechStatus {
        available: false,
        backend: SpeechBackend::Unavailable,
        reason: Some(SpeechUnavailableReason::UnsupportedOs),
    };
    let status_json = serde_json::to_value(status).expect("serialize status");
    assert_eq!(status_json["available"], false);
    assert_eq!(status_json["backend"], "unavailable");
    assert_eq!(status_json["reason"], "unsupported_os");

    let event = SpeechEvent::Interim {
        text: "こんにちは</script>\u{2029}".to_owned(),
    };
    let event_json = serde_json::to_value(&event).expect("serialize speech event");
    assert_eq!(event_json["kind"], "interim");
    let script = build_speech_event_push_script(&event).expect("speech push script");
    assert!(script.contains("window.__NEXUM_TRIGGER_SPEECH_EVENT__"));
    assert!(!script.contains("</script>"));
    assert!(script.contains("\\u003c/script\\u003e"));
    assert!(script.contains("\\u2029"));
}

#[test]
fn initialization_script_injects_browser_and_speech_bridges_with_origin_guard() {
    let script = build_initialization_script(None);

    // 許可オリジンガードが先頭にあること
    let origin_pos = script
        .find("window.location && window.location.origin")
        .expect("origin guard");
    let browser_pos = script
        .find("window.__NEXUM_BROWSER__ = {")
        .expect("browser bridge");
    let speech_pos = script
        .find("window.__NEXUM_SPEECH__ = {")
        .expect("speech bridge");
    assert!(origin_pos < browser_pos);
    assert!(origin_pos < speech_pos);

    for token in [
        "window.__NEXUM_TRIGGER_BROWSER_EVENT__ = function(event)",
        "desktop_browser_open",
        "desktop_browser_navigate",
        "desktop_browser_set_bounds",
        "desktop_browser_set_visible",
        "desktop_browser_go_back",
        "desktop_browser_go_forward",
        "desktop_browser_reload",
        "desktop_browser_close",
        "window.__NEXUM_TRIGGER_SPEECH_EVENT__ = function(event)",
        "desktop_speech_status",
        "desktop_speech_start",
        "desktop_speech_stop",
    ] {
        assert!(
            script.contains(token),
            "initialization script must contain {token}"
        );
    }
}

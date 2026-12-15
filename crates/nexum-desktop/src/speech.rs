#![forbid(unsafe_code)]
//! ネイティブ連続音声認識ブリッジ（Windows WinRT `Windows::Media::SpeechRecognition` / 3OS 安全縮退）。
//!
//! - Windows: `windows 0.62` の 100% safe Rust プロジェクションを用いて
//!   `SpeechRecognizer` + `ContinuousRecognitionSession` を駆動し、
//!   `HypothesisGenerated` (`interim`) / `ResultGenerated` (`final`) / `Completed` (`state`) を
//!   メイン WebView の `window.__NEXUM_TRIGGER_SPEECH_EVENT__` へ配信する。
//! - 生の HRESULT や OS 内部診断文言は一切フロントエンドへ漏らさず、
//!   `env.d.ts` 定義の構造化コード（`privacy_disabled` 等）へ正規化する。
//! - macOS / Linux: `status()` で `{ available: false, backend: "unavailable", reason: "unsupported_os" }`
//!   を返し、`start`/`stop` も安全に動作する。

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State, Webview};

use crate::window::{
    MAIN_WINDOW_LABEL, ensure_authorized_main_webview, escape_json_for_js, is_allowed_webview_url,
};

/// Windows「オンライン音声認識」プライバシー設定 OFF 時に返却される HRESULT (`SPERR_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED`)。
pub const HRESULT_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED: i32 = 0x8004_5509_u32 as i32;

/// マイク／オーディオ入力デバイス不在やアクセス拒否に関連する代表 HRESULT 定数。
const HRESULT_SPERR_NOT_FOUND: i32 = 0x8004_503A_u32 as i32;
const HRESULT_SPERR_NO_AUDIO_DEVICE: i32 = 0x8004_55A0_u32 as i32;
const HRESULT_ERROR_NOT_FOUND: i32 = 0x8007_0490_u32 as i32;
const HRESULT_E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
const HRESULT_AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
const HRESULT_ERROR_CANCELLED: i32 = 0x8007_04C7_u32 as i32;
const HRESULT_E_ABORT: i32 = 0x8000_4004_u32 as i32;

/// 音声認識バックエンド識別子（`env.d.ts` の `NexumSpeechStatus["backend"]` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechBackend {
    WindowsWinrt,
    Unavailable,
}

/// 音声認識が利用不可な場合の理由識別子（`env.d.ts` の `NexumSpeechUnavailableReason` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechUnavailableReason {
    UnsupportedOs,
    PrivacyDisabled,
    NoLanguagePack,
    NoMicrophone,
}

/// 音声認識の利用可否スナップショット（`env.d.ts` の `NexumSpeechStatus` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechStatus {
    pub available: bool,
    pub backend: SpeechBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SpeechUnavailableReason>,
}

/// 音声認識の構造化エラーコード（`env.d.ts` の `NexumSpeechErrorCode` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechErrorCode {
    PrivacyDisabled,
    NoMicrophone,
    RecognizerUnavailable,
    Cancelled,
}

impl SpeechErrorCode {
    /// フロントエンドへ返却する安全なコード文字列を返す（生 HRESULT や内部文言は含まない）。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::PrivacyDisabled => "privacy_disabled",
            Self::NoMicrophone => "no_microphone",
            Self::RecognizerUnavailable => "recognizer_unavailable",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 音声認識からメイン WebView へ配信されるイベント（`env.d.ts` の `NexumSpeechEvent` と一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpeechEvent {
    State { listening: bool },
    Interim { text: String },
    Final { text: String },
    Error { code: SpeechErrorCode },
}

/// WinRT HRESULT をフロントエンド向け構造化エラーコードへ変換する（生 HRESULT 非露出）。
pub const fn map_winrt_hresult_to_error_code(hresult: i32) -> SpeechErrorCode {
    match hresult {
        HRESULT_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED => SpeechErrorCode::PrivacyDisabled,
        HRESULT_SPERR_NO_AUDIO_DEVICE
        | HRESULT_AUDCLNT_E_DEVICE_INVALIDATED
        | HRESULT_E_ACCESSDENIED => SpeechErrorCode::NoMicrophone,
        HRESULT_ERROR_CANCELLED | HRESULT_E_ABORT => SpeechErrorCode::Cancelled,
        _ => SpeechErrorCode::RecognizerUnavailable,
    }
}

/// WinRT HRESULT を `status()` 向けの利用不可理由コードへ変換する。
pub const fn map_winrt_hresult_to_unavailable_reason(hresult: i32) -> SpeechUnavailableReason {
    match hresult {
        HRESULT_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED => SpeechUnavailableReason::PrivacyDisabled,
        HRESULT_SPERR_NO_AUDIO_DEVICE
        | HRESULT_AUDCLNT_E_DEVICE_INVALIDATED
        | HRESULT_E_ACCESSDENIED => SpeechUnavailableReason::NoMicrophone,
        HRESULT_SPERR_NOT_FOUND | HRESULT_ERROR_NOT_FOUND => {
            SpeechUnavailableReason::NoLanguagePack
        }
        _ => SpeechUnavailableReason::NoLanguagePack,
    }
}

/// 言語タグ（BCP-47、例: `"ja-JP"`, `"en-US"`, `"ja"`）を検証・正規化する。
pub fn sanitize_speech_lang(lang: Option<&str>) -> Option<String> {
    let trimmed = lang?.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
        return None;
    }
    if trimmed.ends_with('-') || trimmed.contains("--") {
        return None;
    }
    Some(trimmed.to_owned())
}

/// 音声認識イベントをメイン WebView へ安全にプッシュする JS 文を生成する。
pub fn build_speech_event_push_script(event: &SpeechEvent) -> Option<String> {
    let raw_json = serde_json::to_string(event).ok()?;
    let safe_json = escape_json_for_js(&raw_json);
    Some(format!(
        "window.__NEXUM_TRIGGER_SPEECH_EVENT__ && window.__NEXUM_TRIGGER_SPEECH_EVENT__({safe_json});"
    ))
}

/// メイン WebView が存在し許可オリジンにいる場合のみ、音声認識イベントを配信する。
pub fn emit_speech_event(app: &AppHandle, event: &SpeechEvent) -> bool {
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
    if let Some(script) = build_speech_event_push_script(event) {
        return webview.eval(script).is_ok();
    }
    false
}

/// 音声認識セッションの `Completed` 発火を該当世代 `expected_gen` に対して 1 回だけ確定する。
///
/// CAS に成功した場合のみ `true` を返し、世代を 1 つ進めて直後の `store_active` /
/// 二重 `Completed` / stale 世代からのイベント配信を確実に抑止する。
pub fn try_claim_speech_completion(
    generation: &std::sync::atomic::AtomicU64,
    expected_gen: u64,
) -> bool {
    generation
        .compare_exchange(
            expected_gen,
            expected_gen.wrapping_add(1),
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_ok()
}

#[cfg(target_os = "windows")]
mod platform {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tauri::{AppHandle, Manager};
    use windows::Foundation::TypedEventHandler;
    use windows::Globalization::Language;
    use windows::Media::SpeechRecognition::{
        SpeechContinuousRecognitionCompletedEventArgs,
        SpeechContinuousRecognitionResultGeneratedEventArgs, SpeechContinuousRecognitionSession,
        SpeechRecognitionHypothesisGeneratedEventArgs, SpeechRecognitionResultStatus,
        SpeechRecognizer,
    };
    use windows::core::HSTRING;

    use super::{
        SpeechBackend, SpeechErrorCode, SpeechEvent, SpeechStatus, SpeechUnavailableReason,
        emit_speech_event, map_winrt_hresult_to_error_code,
        map_winrt_hresult_to_unavailable_reason, sanitize_speech_lang, try_claim_speech_completion,
    };

    struct ActiveWinrtSession {
        recognizer: SpeechRecognizer,
        session: SpeechContinuousRecognitionSession,
        hypothesis_token: i64,
        result_token: i64,
        completed_token: i64,
    }

    impl ActiveWinrtSession {
        fn stop_and_close(self) {
            if let Ok(op) = self.session.StopAsync() {
                let _ = op.join();
            }
            let _ = self
                .recognizer
                .RemoveHypothesisGenerated(self.hypothesis_token);
            let _ = self.session.RemoveResultGenerated(self.result_token);
            let _ = self.session.RemoveCompleted(self.completed_token);
            let _ = self.recognizer.Close();
        }
    }

    /// Windows WinRT 音声認識セッションの排他・直列化・世代管理状態。
    #[derive(Default)]
    pub struct SpeechState {
        op_lock: tokio::sync::Mutex<()>,
        active: Arc<Mutex<Option<ActiveWinrtSession>>>,
        generation: Arc<AtomicU64>,
    }

    impl SpeechState {
        pub fn new() -> Self {
            Self::default()
        }

        fn next_generation(&self) -> u64 {
            self.generation.fetch_add(1, Ordering::AcqRel) + 1
        }

        fn take_active(&self) -> Option<ActiveWinrtSession> {
            self.active
                .lock()
                .expect("speech_state mutex poisoned")
                .take()
        }

        /// 現在の世代が `expected_gen` と一致する場合のみセッションを格納する。
        /// 世代がすでに進んでいる場合は格納せず `Some(session)` を返して呼び出し側で即座に破棄させる。
        fn try_store_active_for_generation(
            &self,
            expected_gen: u64,
            session: ActiveWinrtSession,
        ) -> (Option<ActiveWinrtSession>, Option<ActiveWinrtSession>) {
            let mut guard = self.active.lock().expect("speech_state mutex poisoned");
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return (Some(session), None);
            }
            let replaced = guard.replace(session);
            (None, replaced)
        }
    }

    fn create_recognizer(lang: Option<&str>) -> windows::core::Result<SpeechRecognizer> {
        if let Some(tag) = sanitize_speech_lang(lang)
            && let Ok(language) = Language::CreateLanguage(&HSTRING::from(tag.as_str()))
            && let Ok(recognizer) = SpeechRecognizer::Create(&language)
        {
            return Ok(recognizer);
        }
        SpeechRecognizer::new()
    }

    pub async fn query_status() -> SpeechStatus {
        tokio::task::spawn_blocking(|| {
            let recognizer = match SpeechRecognizer::new() {
                Ok(r) => r,
                Err(err) => {
                    return SpeechStatus {
                        available: false,
                        backend: SpeechBackend::Unavailable,
                        reason: Some(map_winrt_hresult_to_unavailable_reason(err.code().0)),
                    };
                }
            };

            let compile_result = recognizer
                .CompileConstraintsAsync()
                .and_then(|op| op.join());
            let _ = recognizer.Close();

            match compile_result {
                Ok(result) => match result.Status() {
                    Ok(SpeechRecognitionResultStatus::Success) => SpeechStatus {
                        available: true,
                        backend: SpeechBackend::WindowsWinrt,
                        reason: None,
                    },
                    _ => SpeechStatus {
                        available: false,
                        backend: SpeechBackend::Unavailable,
                        reason: Some(SpeechUnavailableReason::NoLanguagePack),
                    },
                },
                Err(err) => SpeechStatus {
                    available: false,
                    backend: SpeechBackend::Unavailable,
                    reason: Some(map_winrt_hresult_to_unavailable_reason(err.code().0)),
                },
            }
        })
        .await
        .unwrap_or(SpeechStatus {
            available: false,
            backend: SpeechBackend::Unavailable,
            reason: Some(SpeechUnavailableReason::NoLanguagePack),
        })
    }

    pub async fn start_recognition(
        app: AppHandle,
        speech_state: &SpeechState,
        lang: Option<String>,
    ) -> Result<(), String> {
        let _op_guard = speech_state.op_lock.lock().await;

        // 多重 start 時は既存セッションを先に安全停止してマイク占有を解放する。
        let previous = {
            let _ = speech_state.next_generation();
            speech_state.take_active()
        };
        if let Some(prev) = previous {
            let _ = tokio::task::spawn_blocking(move || prev.stop_and_close()).await;
        }

        let my_gen = speech_state.next_generation();
        let generation_arc = Arc::clone(&speech_state.generation);
        let active_weak = Arc::downgrade(&speech_state.active);
        let app_for_task = app.clone();

        let start_result =
            tokio::task::spawn_blocking(move || -> Result<ActiveWinrtSession, SpeechErrorCode> {
                let recognizer = create_recognizer(lang.as_deref())
                    .map_err(|err| map_winrt_hresult_to_error_code(err.code().0))?;

                let compilation = recognizer
                    .CompileConstraintsAsync()
                    .and_then(|op| op.join())
                    .map_err(|err| {
                        let _ = recognizer.Close();
                        map_winrt_hresult_to_error_code(err.code().0)
                    })?;

                if compilation.Status() != Ok(SpeechRecognitionResultStatus::Success) {
                    let _ = recognizer.Close();
                    return Err(SpeechErrorCode::RecognizerUnavailable);
                }

                let session = recognizer.ContinuousRecognitionSession().map_err(|err| {
                    let _ = recognizer.Close();
                    map_winrt_hresult_to_error_code(err.code().0)
                })?;

                let gen_hyp = Arc::clone(&generation_arc);
                let app_hyp = app_for_task.clone();
                let hypothesis_handler = TypedEventHandler::<
                    SpeechRecognizer,
                    SpeechRecognitionHypothesisGeneratedEventArgs,
                >::new(move |_sender, args| {
                    if gen_hyp.load(Ordering::Acquire) != my_gen {
                        return Ok(());
                    }
                    if let Some(args) = args.as_ref()
                        && let Ok(hypothesis) = args.Hypothesis()
                        && let Ok(text) = hypothesis.Text()
                    {
                        let text_str = text.to_string();
                        emit_speech_event(&app_hyp, &SpeechEvent::Interim { text: text_str });
                    }
                    Ok(())
                });
                let hypothesis_token = recognizer
                    .HypothesisGenerated(&hypothesis_handler)
                    .map_err(|err| {
                        let _ = recognizer.Close();
                        map_winrt_hresult_to_error_code(err.code().0)
                    })?;

                let gen_res = Arc::clone(&generation_arc);
                let app_res = app_for_task.clone();
                let result_handler = TypedEventHandler::<
                    SpeechContinuousRecognitionSession,
                    SpeechContinuousRecognitionResultGeneratedEventArgs,
                >::new(move |_sender, args| {
                    if gen_res.load(Ordering::Acquire) != my_gen {
                        return Ok(());
                    }
                    if let Some(args) = args.as_ref()
                        && let Ok(result) = args.Result()
                        && let Ok(text) = result.Text()
                    {
                        let text_str = text.to_string();
                        if !text_str.is_empty() {
                            emit_speech_event(&app_res, &SpeechEvent::Final { text: text_str });
                        }
                    }
                    Ok(())
                });
                let result_token = session.ResultGenerated(&result_handler).map_err(|err| {
                    let _ = recognizer.RemoveHypothesisGenerated(hypothesis_token);
                    let _ = recognizer.Close();
                    map_winrt_hresult_to_error_code(err.code().0)
                })?;

                let gen_done = Arc::clone(&generation_arc);
                let active_done = active_weak;
                let app_done = app_for_task.clone();
                let completed_handler = TypedEventHandler::<
                    SpeechContinuousRecognitionSession,
                    SpeechContinuousRecognitionCompletedEventArgs,
                >::new(move |_sender, args| {
                    if !try_claim_speech_completion(&gen_done, my_gen) {
                        return Ok(());
                    }
                    if let Some(active_strong) = active_done.upgrade() {
                        let finished = active_strong
                            .lock()
                            .expect("speech_state mutex poisoned")
                            .take();
                        if let Some(active) = finished {
                            tauri::async_runtime::spawn_blocking(move || {
                                let _ = active
                                    .recognizer
                                    .RemoveHypothesisGenerated(active.hypothesis_token);
                                let _ = active.session.RemoveResultGenerated(active.result_token);
                                let _ = active.session.RemoveCompleted(active.completed_token);
                                let _ = active.recognizer.Close();
                            });
                        }
                    }
                    if let Some(args) = args.as_ref()
                        && let Ok(status) = args.Status()
                        && !matches!(
                            status,
                            SpeechRecognitionResultStatus::Success
                                | SpeechRecognitionResultStatus::UserCanceled
                                | SpeechRecognitionResultStatus::TimeoutExceeded
                        )
                    {
                        let code = match status {
                            SpeechRecognitionResultStatus::AudioQualityFailure => {
                                SpeechErrorCode::NoMicrophone
                            }
                            _ => SpeechErrorCode::RecognizerUnavailable,
                        };
                        emit_speech_event(&app_done, &SpeechEvent::Error { code });
                    }
                    emit_speech_event(&app_done, &SpeechEvent::State { listening: false });
                    Ok(())
                });
                let completed_token = session.Completed(&completed_handler).map_err(|err| {
                    let _ = recognizer.RemoveHypothesisGenerated(hypothesis_token);
                    let _ = session.RemoveResultGenerated(result_token);
                    let _ = recognizer.Close();
                    map_winrt_hresult_to_error_code(err.code().0)
                })?;

                if let Err(err) = session.StartAsync().and_then(|op| op.join()) {
                    let _ = recognizer.RemoveHypothesisGenerated(hypothesis_token);
                    let _ = session.RemoveResultGenerated(result_token);
                    let _ = session.RemoveCompleted(completed_token);
                    let _ = recognizer.Close();
                    return Err(map_winrt_hresult_to_error_code(err.code().0));
                }

                Ok(ActiveWinrtSession {
                    recognizer,
                    session,
                    hypothesis_token,
                    result_token,
                    completed_token,
                })
            })
            .await
            .map_err(|_| SpeechErrorCode::RecognizerUnavailable);

        match start_result {
            Ok(Ok(active_session)) => {
                let (stale_session, replaced) =
                    speech_state.try_store_active_for_generation(my_gen, active_session);
                if let Some(prev) = replaced {
                    tauri::async_runtime::spawn_blocking(move || prev.stop_and_close());
                }
                if let Some(stale) = stale_session {
                    // 世代がすでに進んでいる（stop / 即時 Completed 等）ため即座に停止・解放し、
                    // stale 世代からは一切イベントを配信しない。
                    let _ = tokio::task::spawn_blocking(move || stale.stop_and_close()).await;
                    return Ok(());
                }
                if speech_state.generation.load(Ordering::Acquire) == my_gen {
                    emit_speech_event(&app, &SpeechEvent::State { listening: true });
                }
                Ok(())
            }
            Ok(Err(code)) | Err(code) => {
                if speech_state.generation.load(Ordering::Acquire) == my_gen {
                    emit_speech_event(&app, &SpeechEvent::Error { code });
                    emit_speech_event(&app, &SpeechEvent::State { listening: false });
                }
                Err(code.as_code().to_owned())
            }
        }
    }

    pub async fn stop_recognition(app: AppHandle, speech_state: &SpeechState) {
        let _op_guard = speech_state.op_lock.lock().await;
        let _ = speech_state.next_generation();
        if let Some(active) = speech_state.take_active() {
            let _ = tokio::task::spawn_blocking(move || active.stop_and_close()).await;
        }
        emit_speech_event(&app, &SpeechEvent::State { listening: false });
    }

    pub fn stop_active_recognition(app: &AppHandle) {
        let Some(speech_state) = app.try_state::<SpeechState>() else {
            return;
        };
        let _ = speech_state.next_generation();
        if let Some(active) = speech_state.take_active() {
            tauri::async_runtime::spawn_blocking(move || active.stop_and_close());
        }
        emit_speech_event(app, &SpeechEvent::State { listening: false });
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use tauri::AppHandle;

    use super::{
        SpeechBackend, SpeechErrorCode, SpeechEvent, SpeechStatus, SpeechUnavailableReason,
        emit_speech_event,
    };

    /// 非 Windows 環境向けの音声認識管理状態（安全縮退用）。
    #[derive(Debug, Default)]
    pub struct SpeechState;

    impl SpeechState {
        pub fn new() -> Self {
            Self
        }
    }

    pub async fn query_status() -> SpeechStatus {
        SpeechStatus {
            available: false,
            backend: SpeechBackend::Unavailable,
            reason: Some(SpeechUnavailableReason::UnsupportedOs),
        }
    }

    pub async fn start_recognition(
        app: AppHandle,
        _speech_state: &SpeechState,
        _lang: Option<String>,
    ) -> Result<(), String> {
        emit_speech_event(&app, &SpeechEvent::State { listening: false });
        Err(SpeechErrorCode::RecognizerUnavailable.as_code().to_owned())
    }

    pub async fn stop_recognition(app: AppHandle, _speech_state: &SpeechState) {
        emit_speech_event(&app, &SpeechEvent::State { listening: false });
    }

    pub fn stop_active_recognition(_app: &AppHandle) {}
}

pub use platform::SpeechState;

/// トレイ格納・Stage 2 WebView 破棄・アプリ終了時に稼働中音声認識を安全停止してマイク占有を解放する。
pub fn stop_active_recognition(app: &AppHandle) {
    platform::stop_active_recognition(app);
}

/// デスクトップ音声認識の利用可否スナップショットを返す Tauri コマンド。
#[tauri::command]
pub async fn desktop_speech_status(webview: Webview) -> Result<SpeechStatus, String> {
    ensure_authorized_main_webview(&webview)?;
    Ok(platform::query_status().await)
}

/// デスクトップ連続音声認識を開始する Tauri コマンド。
#[tauri::command]
pub async fn desktop_speech_start(
    webview: Webview,
    app: AppHandle,
    speech_state: State<'_, SpeechState>,
    lang: Option<String>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    platform::start_recognition(app, speech_state.inner(), lang).await
}

/// デスクトップ連続音声認識を停止する Tauri コマンド。
#[tauri::command]
pub async fn desktop_speech_stop(
    webview: Webview,
    app: AppHandle,
    speech_state: State<'_, SpeechState>,
) -> Result<(), String> {
    ensure_authorized_main_webview(&webview)?;
    platform::stop_recognition(app, speech_state.inner()).await;
    Ok(())
}

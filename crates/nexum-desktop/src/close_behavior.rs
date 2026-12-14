//! ウィンドウ `×` 閉鎖時の動作設定（永続化・フォールバック・閉鎖判定ロジック）。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::daemon;

/// 永続化ファイル名（`<data_dir>/desktop-settings.json`）。
pub const DESKTOP_SETTINGS_FILE_NAME: &str = "desktop-settings.json";

/// `desktop-settings.json` のスキーマバージョン。
pub const DESKTOP_SETTINGS_SCHEMA_VERSION: u32 = 1;

/// `desktop-settings.json` の最大許容サイズ（16 KiB）。
pub const MAX_DESKTOP_SETTINGS_BYTES: u64 = 16 * 1024;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// ウィンドウ `×` 閉鎖時の動作モード（`env.d.ts` の `DesktopCloseBehavior` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseBehavior {
    /// 毎回確認ダイアログを表示する（既定）。
    #[default]
    Ask,
    /// システムトレイへ格納して常駐する。
    Tray,
    /// デスクトップアプリのみ終了し、`nexumd` はバックグラウンド継続する。
    QuitApp,
    /// `nexumd` と稼働中ワーカーを含めて完全終了する。
    QuitAll,
}

/// ウィンドウ閉鎖時に即時実行するアクション（`env.d.ts` の `DesktopCloseAction` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseAction {
    /// システムトレイへ格納して常駐する。
    Tray,
    /// デスクトップアプリのみ終了し、`nexumd` はバックグラウンド継続する。
    QuitApp,
    /// `nexumd` と稼働中ワーカーを含めて完全終了する。
    QuitAll,
}

impl From<CloseAction> for CloseBehavior {
    fn from(action: CloseAction) -> Self {
        match action {
            CloseAction::Tray => Self::Tray,
            CloseAction::QuitApp => Self::QuitApp,
            CloseAction::QuitAll => Self::QuitAll,
        }
    }
}

/// WebView へ返す閉鎖設定スナップショット（`env.d.ts` の `DesktopCloseBehaviorSnapshot` と一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopCloseBehaviorSnapshot {
    pub behavior: CloseBehavior,
}

/// `<data_dir>/desktop-settings.json` の永続化スキーマ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSettingsFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub close_behavior: CloseBehavior,
}

impl Default for DesktopSettingsFile {
    fn default() -> Self {
        Self {
            schema_version: DESKTOP_SETTINGS_SCHEMA_VERSION,
            close_behavior: CloseBehavior::default(),
        }
    }
}

const fn default_schema_version() -> u32 {
    DESKTOP_SETTINGS_SCHEMA_VERSION
}

/// `<data_dir>/desktop-settings.json` のパスを返す。
pub fn settings_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DESKTOP_SETTINGS_FILE_NAME)
}

/// `<data_dir>/desktop-settings.json` から閉じ方設定を安全に読み込む。
///
/// ファイル不在・破損 JSON・サイズ超過・シンボリックリンク・`data_dir` 外参照時は
/// パニックせず既定値 `CloseBehavior::Ask` へフォールバックする。
pub fn load_close_behavior(data_dir: &Path) -> CloseBehavior {
    let path = settings_file_path(data_dir);
    let Ok(sym_meta) = fs::symlink_metadata(&path) else {
        return CloseBehavior::Ask;
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return CloseBehavior::Ask;
    }

    let Ok(data_dir_canon) = fs::canonicalize(data_dir) else {
        return CloseBehavior::Ask;
    };
    let Some(raw) =
        daemon::read_confined_regular_file(&data_dir_canon, &path, MAX_DESKTOP_SETTINGS_BYTES)
    else {
        return CloseBehavior::Ask;
    };

    serde_json::from_str::<DesktopSettingsFile>(&raw)
        .map(|settings| settings.close_behavior)
        .unwrap_or(CloseBehavior::Ask)
}

/// `<data_dir>/desktop-settings.json` へ閉じ方設定をアトミックに書き込む。
///
/// 既存ファイルがシンボリックリンクまたは通常ファイル以外の場合は安全のため拒否する。
pub fn save_close_behavior(data_dir: &Path, behavior: CloseBehavior) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;

    let target_path = settings_file_path(data_dir);
    match fs::symlink_metadata(&target_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to write desktop-settings.json through symlink",
                ));
            }
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "desktop-settings.json path is not a regular file",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let payload = DesktopSettingsFile {
        schema_version: DESKTOP_SETTINGS_SCHEMA_VERSION,
        close_behavior: behavior,
    };
    let mut encoded = serde_json::to_vec_pretty(&payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    encoded.push(b'\n');

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{DESKTOP_SETTINGS_FILE_NAME}.tmp.{}.{seq}",
        std::process::id()
    );
    let tmp_path = data_dir.join(tmp_name);

    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

/// `WindowEvent::CloseRequested` およびカスタム `×` ボタン押下時の処理方針。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRequestDecision {
    /// OS による閉鎖・破棄をそのまま通過させる（`explicit_exit` または `Releasing` 中）。
    AllowClose,
    /// 終了処理進行中のため追加の閉鎖処理を行わず `prevent_close` を維持して無視する。
    IgnoreWhileShuttingDown,
    /// トレイ常駐へ移行する（`hide_main_window_to_tray`）。
    HideToTray,
    /// アプリのみ終了し、`nexumd` は継続させる。
    QuitApp,
    /// `nexumd` と全ワーカーを含めて完全終了する。
    QuitAll,
    /// WebView へ閉鎖確認モーダル表示イベントを通知する。
    PromptWebview,
}

/// 現在のランタイム状態からウィンドウ閉鎖要求の処理方針を純粋判定する。
pub fn decide_close_request(
    behavior: CloseBehavior,
    explicit_exit: bool,
    shutdown_in_progress: bool,
    is_releasing: bool,
    bench_enabled: bool,
    webview_ready: bool,
    allowed_origin: bool,
) -> CloseRequestDecision {
    if explicit_exit {
        return CloseRequestDecision::AllowClose;
    }
    if shutdown_in_progress {
        return CloseRequestDecision::IgnoreWhileShuttingDown;
    }
    if is_releasing {
        return CloseRequestDecision::AllowClose;
    }
    if bench_enabled {
        return CloseRequestDecision::HideToTray;
    }
    match behavior {
        CloseBehavior::Tray => CloseRequestDecision::HideToTray,
        CloseBehavior::QuitApp => CloseRequestDecision::QuitApp,
        CloseBehavior::QuitAll => CloseRequestDecision::QuitAll,
        CloseBehavior::Ask => {
            if webview_ready && allowed_origin {
                CloseRequestDecision::PromptWebview
            } else {
                CloseRequestDecision::HideToTray
            }
        }
    }
}

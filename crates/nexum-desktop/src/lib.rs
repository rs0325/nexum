//! Nexum デスクトップシェル（Tauri v2）共通ライブラリ。

pub mod bench;
pub use nexum_core::brand;
pub mod browser;
pub mod close_behavior;
pub mod daemon;
pub mod dialog;
pub mod drag_drop;
pub mod external_open;
pub mod native_icon;
pub mod os_clipboard;
pub mod speech;
pub mod state;
pub mod tray;
pub mod updater;
pub mod window;
#[cfg(windows)]
mod windows_shell;

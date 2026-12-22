//! Nexum 外部エージェントドライバー・PTY・Git worktree 実装クレート。
//!
//! Wave 2 の並列実装でファイル競合を起こさないよう、モジュール境界のみを先行確定している。

pub mod acp;
pub mod claude;
pub mod codex_app_server;
mod media;
pub mod mock;
pub mod pty;
pub mod runtime_override;
pub mod worktree;

pub use runtime_override::{
    ALLOWED_HOME_DIR_ENV_VARS, DriverRuntimeOverride, expand_tilde_path, find_executable,
    resolve_command_availability, validate_binary_path_override, validate_home_dir_override,
};

//! Nexum 外部エージェントドライバー・PTY・Git worktree 実装クレート。
//!
//! Wave 2 の並列実装でファイル競合を起こさないよう、モジュール境界のみを先行確定している。

pub mod acp;
pub mod claude;
pub mod mock;
pub mod pty;
pub mod worktree;

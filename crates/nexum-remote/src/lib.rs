//! Nexum SSH/SFTP・クラウドトランスポート層（Wave 2b: Issue #41 で本実装）。
//!
//! `russh` (`ring` バックエンド) と `russh-sftp` を用いた統一トランスポートパイプラインと
//! フェンシング強制ゲートを提供する。

pub use nexum_contracts::{LeaseToken, RemoteTargetRecord, RemoteTransportKind};

//! Nexum フォーク境界 #3: 追加 Driver / Cloud Connector / Importer の登録点。
//!
//! コア層へフォーク固有の分岐をハードコードせず、本クレートの `registry` モジュールから
//! 追加拡張を登録する。

pub mod registry;

/// 追加クラウド接続プリセット拡張型（フォーク境界 #3）。
pub type CloudConnectorExtension = nexum_contracts::CloudPresetDescriptor;

pub use registry::{extra_cloud_connectors, extra_drivers, extra_importers};

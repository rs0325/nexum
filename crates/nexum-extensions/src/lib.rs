//! Nexum フォーク境界 #3: 追加 Driver / Cloud Connector / Importer の登録点。
//!
//! コア層へフォーク固有の分岐をハードコードせず、本クレートの `registry` モジュールから
//! 追加拡張を登録する。

pub mod registry;

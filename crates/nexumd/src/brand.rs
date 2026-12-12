//! `branding/brand.toml` および `VERSION` からの設定読み込み。
//!
//! フォーク境界を遵守し、アプリ名・デーモン名・既定ポートをコード内にハードコードしない。

use serde::Deserialize;

const BRAND_TOML: &str = include_str!("../../../branding/brand.toml");
const VERSION_TXT: &str = include_str!("../../../VERSION");

/// `branding/brand.toml` の構造化表現。
#[derive(Debug, Clone, Deserialize)]
pub struct BrandConfig {
    pub app_name: String,
    pub cli_name: String,
    pub daemon_name: String,
    pub bundle_identifier: String,
    pub repo_url: String,
    pub data_dir_name: String,
    pub default_daemon_port: u16,
}

impl BrandConfig {
    /// 埋め込み済み `branding/brand.toml` を解析して返す。
    pub fn load() -> Self {
        toml::from_str(BRAND_TOML).expect("branding/brand.toml must be valid TOML")
    }
}

/// 埋め込み済み `VERSION` から SimVer 文字列（例: `0.1`）を返す。
pub fn simver() -> &'static str {
    VERSION_TXT.trim()
}

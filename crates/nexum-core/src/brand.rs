//! `branding/brand.toml` および `VERSION` からの設定読み込み。
//!
//! フォーク境界を遵守し、アプリ名・デーモン名・識別子・既定ポートをコード内にハードコードしない。

use std::path::PathBuf;

use serde::Deserialize;

const BRAND_TOML: &str = include_str!("../../../branding/brand.toml");
const VERSION_TXT: &str = include_str!("../../../VERSION");

/// `branding/brand.toml` の構造化表現。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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

    /// プラットフォームに応じたデーモン実行ファイル名を返す。
    pub fn daemon_binary_name(&self) -> String {
        #[cfg(target_os = "windows")]
        {
            format!("{}.exe", self.daemon_name)
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.daemon_name.clone()
        }
    }
}

/// 埋め込み済み `VERSION` から SimVer 文字列（例: `0.2`）を返す。
pub fn simver() -> &'static str {
    VERSION_TXT.trim()
}

/// `Cargo.toml` / `tauri.conf.json` 用の 3 桁バージョン（例: `0.2.0`）を返す。
pub fn manifest_version() -> String {
    format!("{}.0", simver())
}

/// OS 標準のローカルデータディレクトリ配下にあるデータ保存先を返す。
pub fn default_data_dir(brand: &BrandConfig) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(dir).join(&brand.data_dir_name);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(&brand.data_dir_name);
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join(&brand.data_dir_name);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(&brand.data_dir_name);
        }
    }

    std::env::temp_dir().join(&brand.data_dir_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ブランド設定とバージョンが整合して読み込める() {
        let brand = BrandConfig::load();
        assert!(!brand.app_name.is_empty());
        assert!(!brand.daemon_name.is_empty());
        assert!(!brand.data_dir_name.is_empty());
        assert!(brand.default_daemon_port > 0);

        let ver = simver();
        assert!(!ver.is_empty());
        assert_eq!(manifest_version(), format!("{ver}.0"));

        let data_dir = default_data_dir(&brand);
        assert!(data_dir.ends_with(&brand.data_dir_name));

        let bin_name = brand.daemon_binary_name();
        assert!(bin_name.starts_with(&brand.daemon_name));
    }
}

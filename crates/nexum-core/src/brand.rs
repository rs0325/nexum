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
    #[serde(default)]
    pub updater_pubkey: Option<String>,
    #[serde(default)]
    pub updater_endpoint: Option<String>,
}

impl BrandConfig {
    /// 埋め込み済み `branding/brand.toml` を解析して返す。
    pub fn load() -> Self {
        Self::from_toml_str(BRAND_TOML).expect("branding/brand.toml must be valid TOML")
    }

    /// TOML 文字列から `BrandConfig` を解析する（単体テストおよび検証用）。
    pub fn from_toml_str(raw: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(raw)
    }

    /// 前後空白を除去した有効なアップデータ設定 `(pubkey, endpoint)` を返す。
    /// いずれか一方が未設定または空文字の場合は `None`（アップデータ無効）を返す。
    pub fn updater_credentials(&self) -> Option<(&str, &str)> {
        let pubkey = self.updater_pubkey.as_deref()?.trim();
        let endpoint = self.updater_endpoint.as_deref()?.trim();
        if pubkey.is_empty() || endpoint.is_empty() {
            return None;
        }
        Some((pubkey, endpoint))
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

/// 埋め込み済み `VERSION` から SimVer 文字列（例: `1.10` / `1.10.1`）を返す。
pub fn simver() -> &'static str {
    VERSION_TXT.trim()
}

fn to_manifest_version(ver: &str) -> String {
    if ver.split('.').count() == 3 {
        ver.to_owned()
    } else {
        format!("{ver}.0")
    }
}

/// `Cargo.toml` / `tauri.conf.json` 用の 3 桁バージョン（例: `1.10.0` / `1.10.1`）を返す。
pub fn manifest_version() -> String {
    to_manifest_version(simver())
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
        assert_eq!(manifest_version(), to_manifest_version(ver));

        let data_dir = default_data_dir(&brand);
        assert!(data_dir.ends_with(&brand.data_dir_name));

        let bin_name = brand.daemon_binary_name();
        assert!(bin_name.starts_with(&brand.daemon_name));

        if let Some(endpoint) = brand.updater_endpoint.as_deref() {
            let trimmed = endpoint.trim();
            if !trimmed.is_empty() {
                assert!(
                    trimmed.starts_with("https://"),
                    "updater_endpoint must start with https://"
                );
            }
        }
    }

    #[test]
    fn アップデータ認証情報の解析と正規化が全ケースで正しく動作する() {
        let base = r#"
app_name = "TestApp"
cli_name = "testapp"
daemon_name = "testappd"
bundle_identifier = "com.example.testapp"
repo_url = "https://example.com/testapp"
data_dir_name = "testapp"
default_daemon_port = 47820
"#;

        // 1. 両方未定義 → None（フォーク後方互換）
        let omitted = BrandConfig::from_toml_str(base).expect("omitted fields must parse");
        assert_eq!(omitted.updater_pubkey, None);
        assert_eq!(omitted.updater_endpoint, None);
        assert_eq!(omitted.updater_credentials(), None);

        // 2. 両方有効（前後空白あり） → trim 済み Some((pubkey, endpoint))
        let valid_toml = format!(
            "{base}\nupdater_pubkey = \"  test-pubkey  \"\nupdater_endpoint = \"  https://example.com/latest.json  \"\n"
        );
        let valid = BrandConfig::from_toml_str(&valid_toml).expect("valid fields must parse");
        assert_eq!(
            valid.updater_credentials(),
            Some(("test-pubkey", "https://example.com/latest.json"))
        );

        // 3. 空文字 → None
        let empty_toml = format!("{base}\nupdater_pubkey = \"\"\nupdater_endpoint = \"\"\n");
        let empty = BrandConfig::from_toml_str(&empty_toml).expect("empty fields must parse");
        assert_eq!(empty.updater_credentials(), None);

        // 4. 空白のみ → None
        let ws_toml = format!(
            "{base}\nupdater_pubkey = \"   \\t \"\nupdater_endpoint = \"https://example.com/latest.json\"\n"
        );
        let ws = BrandConfig::from_toml_str(&ws_toml).expect("whitespace pubkey must parse");
        assert_eq!(ws.updater_credentials(), None);

        let ws_endpoint_toml =
            format!("{base}\nupdater_pubkey = \"test-pubkey\"\nupdater_endpoint = \"   \\n \"\n");
        let ws_ep =
            BrandConfig::from_toml_str(&ws_endpoint_toml).expect("whitespace endpoint must parse");
        assert_eq!(ws_ep.updater_credentials(), None);

        // 5. 片方のみ設定 → None
        let only_endpoint_toml =
            format!("{base}\nupdater_endpoint = \"https://example.com/latest.json\"\n");
        let only_ep =
            BrandConfig::from_toml_str(&only_endpoint_toml).expect("endpoint only must parse");
        assert_eq!(only_ep.updater_credentials(), None);
    }

    #[test]
    fn manifest_version_appends_patch_zero() {
        assert_eq!(to_manifest_version("1.10"), "1.10.0");
        assert_eq!(to_manifest_version("1.10.1"), "1.10.1");
    }
}

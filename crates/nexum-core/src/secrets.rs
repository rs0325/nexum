//! 認証二層分離における OS キーリング / シークレット保管抽象。
//!
//! - `SecretString` は `serde::Serialize` と `fmt::Display` を意図的に実装しない。
//! - `fmt::Debug` は常に `"[REDACTED]"` を出力し、ログ・RPC 応答・DB への平文混入を型レベルで防ぐ。
//! - `OsKeyringSecretStore` は `BrandConfig::load().bundle_identifier` からサービス名を導出し、
//!   コア層へアプリ名をハードコードしない。

use std::collections::HashMap;
use std::fmt;
use std::sync::RwLock;

use crate::brand::BrandConfig;

/// 平文漏洩をコンパイル時に防止する秘密文字列ラッパー。
///
/// `serde::Serialize` と `fmt::Display` は意図的に実装しない。
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// 新しい `SecretString` を生成する。
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 秘密文字列の内部参照を明示的に取得する（通信ヘッダ構築等の最小境界のみで使用）。
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// 秘密文字列が空かどうかを返す。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // 解放前に確保済みバッファをゼロクリアする。
        let bytes = unsafe { self.0.as_bytes_mut() };
        for byte in bytes {
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.0.clear();
    }
}

/// シークレットストア操作エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretStoreError {
    BackendUnavailable(String),
    NotFound(String),
    InvalidProviderId(String),
    Internal(String),
}

impl fmt::Display for SecretStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackendUnavailable(msg) => write!(f, "secret store backend unavailable: {msg}"),
            Self::NotFound(msg) => write!(f, "secret not found: {msg}"),
            Self::InvalidProviderId(msg) => write!(f, "invalid provider_id: {msg}"),
            Self::Internal(msg) => write!(f, "secret store internal error: {msg}"),
        }
    }
}

impl std::error::Error for SecretStoreError {}

/// `provider_id` が安全な識別子（`^[a-z0-9][a-z0-9_-]{0,63}$`）であることを検証する。
pub fn validate_provider_id(provider_id: &str) -> Result<(), SecretStoreError> {
    let bytes = provider_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(SecretStoreError::InvalidProviderId(
            "provider_id must be 1..=64 ASCII characters".to_owned(),
        ));
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(SecretStoreError::InvalidProviderId(
            "provider_id must start with a lowercase ASCII letter or digit".to_owned(),
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err(SecretStoreError::InvalidProviderId(
            "provider_id may only contain [a-z0-9_-]".to_owned(),
        ));
    }
    Ok(())
}

/// プロバイダ API キー保管ストア契約（`Send + Sync`）。
pub trait SecretStore: Send + Sync {
    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: SecretString,
    ) -> Result<(), SecretStoreError>;

    fn get_provider_key(&self, provider_id: &str)
    -> Result<Option<SecretString>, SecretStoreError>;

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError>;

    fn is_available(&self) -> Result<(), SecretStoreError>;
}

/// OS 標準キーリングバックエンド実装。
#[derive(Debug, Clone)]
pub struct OsKeyringSecretStore {
    service_name: String,
}

impl OsKeyringSecretStore {
    /// `branding/brand.toml` の `bundle_identifier` からサービス名を導出して生成する。
    pub fn from_brand() -> Self {
        let brand = BrandConfig::load();
        Self {
            service_name: format!("{}.provider-keys", brand.bundle_identifier),
        }
    }

    /// 明示的なサービス名で生成する。
    pub fn with_service_name(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
        }
    }

    /// キーリング上のサービス名を返す。
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    fn map_keyring_error(err: keyring::Error) -> SecretStoreError {
        match err {
            keyring::Error::NoEntry => SecretStoreError::NotFound("entry not found".to_owned()),
            keyring::Error::NoDefaultStore
            | keyring::Error::NoStorageAccess(_)
            | keyring::Error::PlatformFailure(_) => {
                SecretStoreError::BackendUnavailable(err.to_string())
            }
            other => SecretStoreError::Internal(other.to_string()),
        }
    }

    fn entry_for(&self, provider_id: &str) -> Result<keyring::Entry, SecretStoreError> {
        validate_provider_id(provider_id)?;
        if let Err(err) = keyring::Entry::store_status() {
            return Err(SecretStoreError::BackendUnavailable(err.to_string()));
        }
        keyring::Entry::new(&self.service_name, provider_id).map_err(Self::map_keyring_error)
    }
}

impl Default for OsKeyringSecretStore {
    fn default() -> Self {
        Self::from_brand()
    }
}

impl SecretStore for OsKeyringSecretStore {
    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: SecretString,
    ) -> Result<(), SecretStoreError> {
        let entry = self.entry_for(provider_id)?;
        entry
            .set_password(secret.expose_secret())
            .map_err(Self::map_keyring_error)
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<SecretString>, SecretStoreError> {
        let entry = self.entry_for(provider_id)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(SecretString::new(value))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(Self::map_keyring_error(err)),
        }
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        let entry = self.entry_for(provider_id)?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(err) => Err(Self::map_keyring_error(err)),
        }
    }

    fn is_available(&self) -> Result<(), SecretStoreError> {
        match keyring::Entry::store_status() {
            Ok(()) => Ok(()),
            Err(err) => Err(SecretStoreError::BackendUnavailable(err.to_string())),
        }
    }
}

/// CI・テスト用のスレッドセーフなインメモリシークレットストア。
///
/// `Debug` 出力には保持件数のみを表示し、秘密値は一切出力しない。
#[derive(Default)]
pub struct InMemorySecretStore {
    entries: RwLock<HashMap<String, SecretString>>,
    unavailable_reason: RwLock<Option<String>>,
}

impl InMemorySecretStore {
    /// 空のインメモリストアを生成する。
    pub fn new() -> Self {
        Self::default()
    }

    /// テスト用にバックエンド利用不可状態を模擬する。
    pub fn set_unavailable(&self, reason: Option<String>) {
        if let Ok(mut guard) = self.unavailable_reason.write() {
            *guard = reason;
        }
    }

    fn ensure_available(&self) -> Result<(), SecretStoreError> {
        let guard = self
            .unavailable_reason
            .read()
            .map_err(|_| SecretStoreError::Internal("lock poisoned".to_owned()))?;
        if let Some(reason) = guard.as_ref() {
            return Err(SecretStoreError::BackendUnavailable(reason.clone()));
        }
        Ok(())
    }
}

impl fmt::Debug for InMemorySecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("InMemorySecretStore")
            .field("entry_count", &count)
            .finish()
    }
}

impl SecretStore for InMemorySecretStore {
    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: SecretString,
    ) -> Result<(), SecretStoreError> {
        validate_provider_id(provider_id)?;
        self.ensure_available()?;
        let mut guard = self
            .entries
            .write()
            .map_err(|_| SecretStoreError::Internal("lock poisoned".to_owned()))?;
        guard.insert(provider_id.to_owned(), secret);
        Ok(())
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<SecretString>, SecretStoreError> {
        validate_provider_id(provider_id)?;
        self.ensure_available()?;
        let guard = self
            .entries
            .read()
            .map_err(|_| SecretStoreError::Internal("lock poisoned".to_owned()))?;
        Ok(guard.get(provider_id).cloned())
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        validate_provider_id(provider_id)?;
        self.ensure_available()?;
        let mut guard = self
            .entries
            .write()
            .map_err(|_| SecretStoreError::Internal("lock poisoned".to_owned()))?;
        Ok(guard.remove(provider_id).is_some())
    }

    fn is_available(&self) -> Result<(), SecretStoreError> {
        self.ensure_available()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_stringのdebug出力は常に赤塗りされる() {
        let canary = "sk-nexum-secret-canary-001";
        let secret = SecretString::new(canary);
        let debug_str = format!("{secret:?}");
        assert_eq!(debug_str, "[REDACTED]");
        assert!(!debug_str.contains(canary));
        assert_eq!(secret.expose_secret(), canary);
        assert!(!secret.is_empty());
    }

    #[test]
    fn in_memory_secret_storeのcrudとdebug非漏洩を検証する() {
        let store = InMemorySecretStore::new();
        assert!(store.is_available().is_ok());
        assert_eq!(store.get_provider_key("openai").unwrap(), None);

        let canary = "sk-nexum-inmemory-canary-999";
        store
            .set_provider_key("openai", SecretString::new(canary))
            .unwrap();

        let debug_out = format!("{store:?}");
        assert!(!debug_out.contains(canary));
        assert!(debug_out.contains("entry_count: 1"));

        let loaded = store.get_provider_key("openai").unwrap().unwrap();
        assert_eq!(loaded.expose_secret(), canary);

        assert!(store.delete_provider_key("openai").unwrap());
        assert!(!store.delete_provider_key("openai").unwrap());
        assert_eq!(store.get_provider_key("openai").unwrap(), None);
    }

    #[test]
    fn 不正なprovider_idが拒否される() {
        let store = InMemorySecretStore::new();
        let too_long = "a".repeat(65);
        let invalid_ids = [
            "",
            "OpenAI",
            "../etc",
            "foo/bar",
            "-leading",
            too_long.as_str(),
        ];
        for invalid in invalid_ids {
            let err = store
                .set_provider_key(invalid, SecretString::new("val"))
                .unwrap_err();
            assert!(matches!(err, SecretStoreError::InvalidProviderId(_)));
        }
    }

    #[test]
    fn os_keyring_service名はbrand_configから導出される() {
        let store = OsKeyringSecretStore::from_brand();
        let brand = BrandConfig::load();
        assert_eq!(
            store.service_name(),
            format!("{}.provider-keys", brand.bundle_identifier)
        );
    }

    #[test]
    fn unavailable模擬時にbackend_unavailableを返す() {
        let store = InMemorySecretStore::new();
        store.set_unavailable(Some("headless environment".to_owned()));
        assert!(matches!(
            store.is_available(),
            Err(SecretStoreError::BackendUnavailable(_))
        ));
        assert!(matches!(
            store.get_provider_key("openai"),
            Err(SecretStoreError::BackendUnavailable(_))
        ));
    }
}

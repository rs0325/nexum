//! 認証二層分離における OS キーリング / シークレット保管抽象。
//!
//! - `SecretString` は `serde::Serialize` と `fmt::Display` を意図的に実装しない。
//! - `fmt::Debug` は常に `"[REDACTED]"` を出力し、ログ・RPC 応答・DB への平文混入を型レベルで防ぐ。
//! - `OsKeyringSecretStore` は `BrandConfig::load().bundle_identifier` からサービス名を導出し、
//!   コア層へアプリ名をハードコードしない。

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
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
    #[cfg_attr(not(windows), allow(dead_code))]
    fallback_dir: Option<PathBuf>,
}

impl OsKeyringSecretStore {
    /// `branding/brand.toml` の `bundle_identifier` からサービス名を導出して生成する。
    pub fn from_brand() -> Self {
        let brand = BrandConfig::load();
        Self {
            service_name: format!("{}.provider-keys", brand.bundle_identifier),
            fallback_dir: None,
        }
    }

    /// 明示的なサービス名で生成する。
    pub fn with_service_name(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            fallback_dir: None,
        }
    }

    /// Windows 環境で OS キーリング利用不可・上限到達時に使用する DPAPI 暗号化フォールバック先を設定する。
    pub fn with_fallback_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.fallback_dir = Some(dir.into());
        self
    }

    /// キーリング上のサービス名を返す。
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    #[cfg(windows)]
    fn dpapi_entropy(&self, provider_id: &str) -> String {
        format!("{}:{provider_id}", self.service_name)
    }

    #[cfg(windows)]
    fn read_dpapi_secret(
        &self,
        dir: &std::path::Path,
        provider_id: &str,
    ) -> Result<Option<SecretString>, SecretStoreError> {
        let Some(ciphertext) = win_dpapi::read_dpapi_file(dir, provider_id)? else {
            return Ok(None);
        };
        let entropy = self.dpapi_entropy(provider_id);
        let secret = win_dpapi::dpapi_unprotect(&ciphertext, entropy.as_bytes())?;
        Ok(Some(secret))
    }

    #[cfg(windows)]
    fn write_dpapi_fallback(
        &self,
        dir: &std::path::Path,
        provider_id: &str,
        secret: &SecretString,
    ) -> Result<(), SecretStoreError> {
        let entropy = self.dpapi_entropy(provider_id);
        let ciphertext =
            win_dpapi::dpapi_protect(secret.expose_secret().as_bytes(), entropy.as_bytes())?;
        win_dpapi::write_dpapi_file(dir, provider_id, &ciphertext)?;
        // DPAPI フォールバック成功後、古い OS キーリング項目をベストエフォートで削除する。
        if let Ok(entry) = self.entry_for(provider_id) {
            let _ = entry.delete_credential();
        }
        Ok(())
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
        validate_provider_id(provider_id)?;
        match self.entry_for(provider_id) {
            Ok(entry) => match entry.set_password(secret.expose_secret()) {
                Ok(()) => {
                    #[cfg(windows)]
                    if let Some(dir) = self.fallback_dir.as_deref() {
                        // キーリング書込成功時は DPAPI ファイル不在の不変条件を保証する。
                        win_dpapi::delete_dpapi_file(dir, provider_id)?;
                    }
                    Ok(())
                }
                Err(err) => {
                    #[cfg(windows)]
                    if let Some(dir) = self.fallback_dir.as_deref()
                        && matches!(
                            err,
                            keyring::Error::NoDefaultStore
                                | keyring::Error::NoStorageAccess(_)
                                | keyring::Error::PlatformFailure(_)
                                | keyring::Error::TooLong(_, _)
                        )
                    {
                        return self.write_dpapi_fallback(dir, provider_id, &secret);
                    }
                    Err(Self::map_keyring_error(err))
                }
            },
            Err(SecretStoreError::BackendUnavailable(err)) => {
                #[cfg(windows)]
                if let Some(dir) = self.fallback_dir.as_deref() {
                    return self.write_dpapi_fallback(dir, provider_id, &secret);
                }
                Err(SecretStoreError::BackendUnavailable(err))
            }
            Err(other) => Err(other),
        }
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<SecretString>, SecretStoreError> {
        validate_provider_id(provider_id)?;
        #[cfg(windows)]
        if let Some(dir) = self.fallback_dir.as_deref()
            && let Some(secret) = self.read_dpapi_secret(dir, provider_id)?
        {
            return Ok(Some(secret));
        }

        let keyring_res =
            self.entry_for(provider_id)
                .and_then(|entry| match entry.get_password() {
                    Ok(value) => Ok(Some(SecretString::new(value))),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(err) => Err(Self::map_keyring_error(err)),
                });
        match keyring_res {
            Ok(opt) => Ok(opt),
            Err(SecretStoreError::BackendUnavailable(err)) => {
                #[cfg(windows)]
                if self.fallback_dir.is_some() {
                    return Ok(None);
                }
                Err(SecretStoreError::BackendUnavailable(err))
            }
            Err(other) => Err(other),
        }
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        validate_provider_id(provider_id)?;
        let keyring_deleted = match self.entry_for(provider_id) {
            Ok(entry) => match entry.delete_credential() {
                Ok(()) => true,
                Err(keyring::Error::NoEntry) => false,
                Err(err) => {
                    let mapped = Self::map_keyring_error(err);
                    #[cfg(windows)]
                    if matches!(mapped, SecretStoreError::BackendUnavailable(_))
                        && self.fallback_dir.is_some()
                    {
                        false
                    } else {
                        return Err(mapped);
                    }
                    #[cfg(not(windows))]
                    return Err(mapped);
                }
            },
            Err(SecretStoreError::BackendUnavailable(err)) => {
                #[cfg(windows)]
                if self.fallback_dir.is_some() {
                    false
                } else {
                    return Err(SecretStoreError::BackendUnavailable(err));
                }
                #[cfg(not(windows))]
                return Err(SecretStoreError::BackendUnavailable(err));
            }
            Err(other) => return Err(other),
        };

        #[cfg(windows)]
        if let Some(dir) = self.fallback_dir.as_deref() {
            let dpapi_deleted = win_dpapi::delete_dpapi_file(dir, provider_id)?;
            return Ok(keyring_deleted || dpapi_deleted);
        }

        Ok(keyring_deleted)
    }

    fn is_available(&self) -> Result<(), SecretStoreError> {
        match keyring::Entry::store_status() {
            Ok(()) => Ok(()),
            Err(err) => {
                #[cfg(windows)]
                if self.fallback_dir.is_some() {
                    return Ok(());
                }
                Err(SecretStoreError::BackendUnavailable(err.to_string()))
            }
        }
    }
}

#[cfg(windows)]
mod win_dpapi {
    use std::fs::{self, Metadata, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    use super::{SecretStoreError, SecretString, validate_provider_id};

    /// DPAPI 暗号文ファイルの最大許容サイズ（64 KiB）。
    const MAX_DPAPI_CIPHERTEXT_BYTES: usize = 64 * 1024;
    const MAX_DPAPI_CIPHERTEXT_BYTES_U64: u64 = 64 * 1024;
    /// Windows リパースポイント（シンボリックリンク・ジャンクション等）属性ビット。
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    /// リパースポイントを辿らずに開く CreateFile フラグ（TOCTOU 防止）。
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    struct LocalFreeGuard {
        ptr: *mut u8,
        len: usize,
        zero_on_drop: bool,
    }

    impl Drop for LocalFreeGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                if self.zero_on_drop && self.len > 0 {
                    // 復号済み平文バッファを LocalFree 前に必ずゼロクリアする。
                    for i in 0..self.len {
                        unsafe {
                            std::ptr::write_volatile(self.ptr.add(i), 0);
                        }
                    }
                    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                }
                unsafe {
                    LocalFree(self.ptr.cast());
                }
                self.ptr = std::ptr::null_mut();
                self.len = 0;
            }
        }
    }

    fn is_symlink_or_reparse(meta: &Metadata) -> bool {
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    /// 既存の親ディレクトリがリパースポイント・シンボリックリンクでない通常ディレクトリであることを検証する。
    /// 未存在時は `Ok(false)` を返す。
    fn inspect_existing_safe_dir(dir: &Path) -> Result<bool, SecretStoreError> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    return Err(SecretStoreError::Internal(
                        "DPAPI fallback directory must not be a symlink or reparse point"
                            .to_owned(),
                    ));
                }
                if !meta.is_dir() {
                    return Err(SecretStoreError::Internal(
                        "DPAPI fallback path is not a directory".to_owned(),
                    ));
                }
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(SecretStoreError::Internal(format!(
                "failed to inspect DPAPI fallback directory: {err}"
            ))),
        }
    }

    pub(super) fn dpapi_file_path(
        dir: &Path,
        provider_id: &str,
    ) -> Result<PathBuf, SecretStoreError> {
        validate_provider_id(provider_id)?;
        if matches!(
            provider_id,
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        ) {
            return Err(SecretStoreError::InvalidProviderId(
                "provider_id must not be a reserved Windows device name".to_owned(),
            ));
        }
        Ok(dir.join(format!("{provider_id}.dpapi")))
    }

    /// 現在ユーザー限定の Windows DPAPI で平文バイト列を暗号化する。
    pub(super) fn dpapi_protect(
        plaintext: &[u8],
        entropy: &[u8],
    ) -> Result<Vec<u8>, SecretStoreError> {
        let plaintext_len = u32::try_from(plaintext.len()).map_err(|_| {
            SecretStoreError::Internal("plaintext length exceeds u32::MAX".to_owned())
        })?;
        let entropy_len = u32::try_from(entropy.len()).map_err(|_| {
            SecretStoreError::Internal("entropy length exceeds u32::MAX".to_owned())
        })?;

        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: plaintext_len,
            pbData: if plaintext.is_empty() {
                std::ptr::null_mut()
            } else {
                plaintext.as_ptr().cast_mut()
            },
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: entropy_len,
            pbData: if entropy.is_empty() {
                std::ptr::null_mut()
            } else {
                entropy.as_ptr().cast_mut()
            },
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };

        // 現在ユーザー限定（CRYPTPROTECT_LOCAL_MACHINE は絶対に付与しない）。
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                std::ptr::null(),
                &entropy_blob,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(SecretStoreError::Internal(format!(
                "DPAPI CryptProtectData failed (win32 error {code})"
            )));
        }

        let guard = LocalFreeGuard {
            ptr: out_blob.pbData,
            len: out_blob.cbData as usize,
            zero_on_drop: false,
        };
        if guard.ptr.is_null() || guard.len == 0 {
            return Err(SecretStoreError::Internal(
                "DPAPI CryptProtectData returned empty buffer".to_owned(),
            ));
        }

        let ciphertext = unsafe { std::slice::from_raw_parts(guard.ptr, guard.len) }.to_vec();
        Ok(ciphertext)
    }

    /// Windows DPAPI 暗号文を復号して `SecretString` へ格納する。
    pub(super) fn dpapi_unprotect(
        ciphertext: &[u8],
        entropy: &[u8],
    ) -> Result<SecretString, SecretStoreError> {
        if ciphertext.is_empty() || ciphertext.len() > MAX_DPAPI_CIPHERTEXT_BYTES {
            return Err(SecretStoreError::Internal(
                "DPAPI ciphertext size is empty or exceeds 64 KiB limit".to_owned(),
            ));
        }
        let ciphertext_len = u32::try_from(ciphertext.len()).map_err(|_| {
            SecretStoreError::Internal("ciphertext length exceeds u32::MAX".to_owned())
        })?;
        let entropy_len = u32::try_from(entropy.len()).map_err(|_| {
            SecretStoreError::Internal("entropy length exceeds u32::MAX".to_owned())
        })?;

        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: ciphertext_len,
            pbData: ciphertext.as_ptr().cast_mut(),
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: entropy_len,
            pbData: if entropy.is_empty() {
                std::ptr::null_mut()
            } else {
                entropy.as_ptr().cast_mut()
            },
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };

        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                std::ptr::null_mut(),
                &entropy_blob,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(SecretStoreError::Internal(format!(
                "DPAPI CryptUnprotectData failed (win32 error {code})"
            )));
        }

        let guard = LocalFreeGuard {
            ptr: out_blob.pbData,
            len: out_blob.cbData as usize,
            zero_on_drop: true,
        };
        if guard.len == 0 {
            return Ok(SecretString::new(String::new()));
        }
        if guard.len > MAX_DPAPI_CIPHERTEXT_BYTES {
            return Err(SecretStoreError::Internal(
                "DPAPI decrypted payload exceeds 64 KiB limit".to_owned(),
            ));
        }
        if guard.ptr.is_null() {
            return Err(SecretStoreError::Internal(
                "DPAPI CryptUnprotectData returned null buffer".to_owned(),
            ));
        }

        let slice = unsafe { std::slice::from_raw_parts(guard.ptr, guard.len) };
        std::str::from_utf8(slice)
            .map(SecretString::new)
            .map_err(|_| {
                SecretStoreError::Internal("DPAPI decrypted payload is not valid UTF-8".to_owned())
            })
    }

    /// DPAPI 暗号文を `<dir>/<provider_id>.dpapi` へ安全・原子的に保存する。
    pub(super) fn write_dpapi_file(
        dir: &Path,
        provider_id: &str,
        ciphertext: &[u8],
    ) -> Result<(), SecretStoreError> {
        let target = dpapi_file_path(dir, provider_id)?;
        if ciphertext.is_empty() || ciphertext.len() > MAX_DPAPI_CIPHERTEXT_BYTES {
            return Err(SecretStoreError::Internal(
                "DPAPI ciphertext size is empty or exceeds 64 KiB limit".to_owned(),
            ));
        }

        if !inspect_existing_safe_dir(dir)? {
            fs::create_dir_all(dir).map_err(|create_err| {
                SecretStoreError::Internal(format!(
                    "failed to create DPAPI fallback directory: {create_err}"
                ))
            })?;
            if !inspect_existing_safe_dir(dir)? {
                return Err(SecretStoreError::Internal(
                    "DPAPI fallback directory is invalid after creation".to_owned(),
                ));
            }
        }

        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) || !meta.is_file() {
                    return Err(SecretStoreError::Internal(
                        "DPAPI target file must not be a symlink or non-regular file".to_owned(),
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(SecretStoreError::Internal(format!(
                    "failed to inspect DPAPI target file: {err}"
                )));
            }
        }

        let random_hex = crate::id::new_id("");
        let tmp_path = dir.join(format!(".{provider_id}.{random_hex}.tmp"));

        let write_result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(ciphertext)?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(SecretStoreError::Internal(format!(
                "failed to write temporary DPAPI file: {err}"
            )));
        }

        if let Err(err) = fs::rename(&tmp_path, &target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(SecretStoreError::Internal(format!(
                "failed to atomically replace DPAPI file: {err}"
            )));
        }

        Ok(())
    }

    /// `<dir>/<provider_id>.dpapi` から DPAPI 暗号文を安全に読み込む（未存在時は `Ok(None)`）。
    pub(super) fn read_dpapi_file(
        dir: &Path,
        provider_id: &str,
    ) -> Result<Option<Vec<u8>>, SecretStoreError> {
        let target = dpapi_file_path(dir, provider_id)?;
        if !inspect_existing_safe_dir(dir)? {
            return Ok(None);
        }

        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&target)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(SecretStoreError::Internal(format!(
                    "failed to open DPAPI file: {err}"
                )));
            }
        };

        let meta = file.metadata().map_err(|err| {
            SecretStoreError::Internal(format!("failed to inspect opened DPAPI file: {err}"))
        })?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Err(SecretStoreError::Internal(
                "DPAPI file must be a regular non-symlink file".to_owned(),
            ));
        }
        if meta.len() == 0 || meta.len() > MAX_DPAPI_CIPHERTEXT_BYTES_U64 {
            return Err(SecretStoreError::Internal(
                "DPAPI file size is empty or exceeds 64 KiB limit".to_owned(),
            ));
        }

        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_DPAPI_CIPHERTEXT_BYTES_U64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| {
                SecretStoreError::Internal(format!("failed to read DPAPI file: {err}"))
            })?;
        if bytes.is_empty() || bytes.len() > MAX_DPAPI_CIPHERTEXT_BYTES {
            return Err(SecretStoreError::Internal(
                "DPAPI file size is empty or exceeds 64 KiB limit".to_owned(),
            ));
        }

        Ok(Some(bytes))
    }

    /// `<dir>/<provider_id>.dpapi` を安全に削除する（未存在時は `Ok(false)`）。
    pub(super) fn delete_dpapi_file(
        dir: &Path,
        provider_id: &str,
    ) -> Result<bool, SecretStoreError> {
        let target = dpapi_file_path(dir, provider_id)?;
        if !inspect_existing_safe_dir(dir)? {
            return Ok(false);
        }

        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(SecretStoreError::Internal(format!(
                    "failed to inspect DPAPI file before delete: {err}"
                )));
            }
        };

        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Err(SecretStoreError::Internal(
                "refusing to delete non-regular or symlink DPAPI file".to_owned(),
            ));
        }

        match fs::remove_file(&target) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(SecretStoreError::Internal(format!(
                "failed to delete DPAPI file: {err}"
            ))),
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

    #[cfg(windows)]
    mod win_dpapi_tests {
        use std::fs;
        use std::path::{Path, PathBuf};

        use super::*;

        struct TestTempDir(PathBuf);

        impl TestTempDir {
            fn new() -> Self {
                let path = std::env::temp_dir().join(crate::id::new_id("nexum_dpapi_test"));
                fs::create_dir_all(&path).expect("create test tempdir");
                Self(path)
            }

            fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for TestTempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        struct KeyCleanupGuard<'a> {
            store: &'a OsKeyringSecretStore,
            provider_id: &'a str,
        }

        impl Drop for KeyCleanupGuard<'_> {
            fn drop(&mut self) {
                let _ = self.store.delete_provider_key(self.provider_id);
            }
        }

        #[test]
        fn win_dpapi_保護と復号が一致し平文カナリアが暗号文に含まれない() {
            let canary = "sk-nexum-dpapi-canary-7f3a9c2e";
            let entropy = b"dev.nexum.test.provider-keys:openai";

            let ciphertext = win_dpapi::dpapi_protect(canary.as_bytes(), entropy)
                .expect("dpapi_protect should succeed");
            assert!(!ciphertext.is_empty());
            assert!(
                !ciphertext
                    .windows(canary.len())
                    .any(|w| w == canary.as_bytes()),
                "ciphertext must not contain plaintext canary"
            );

            let decrypted = win_dpapi::dpapi_unprotect(&ciphertext, entropy)
                .expect("dpapi_unprotect should succeed");
            assert_eq!(decrypted.expose_secret(), canary);

            assert!(win_dpapi::dpapi_unprotect(&[], entropy).is_err());
            let oversized = vec![0u8; 64 * 1024 + 1];
            assert!(win_dpapi::dpapi_unprotect(&oversized, entropy).is_err());
        }

        #[test]
        fn win_dpapi_異なるprovider_idエントロピーやファイル差し替え復号が失敗する() {
            let canary = "sk-nexum-dpapi-entropy-mismatch-42";
            let service = "dev.nexum.test.entropy";
            let store = OsKeyringSecretStore::with_service_name(service);
            let entropy_openai = store.dpapi_entropy("openai");
            let entropy_anthropic = store.dpapi_entropy("anthropic");

            let ciphertext = win_dpapi::dpapi_protect(canary.as_bytes(), entropy_openai.as_bytes())
                .expect("dpapi_protect should succeed");
            assert!(
                win_dpapi::dpapi_unprotect(&ciphertext, entropy_anthropic.as_bytes()).is_err(),
                "decryption with mismatched entropy must fail"
            );

            let tmp = TestTempDir::new();
            win_dpapi::write_dpapi_file(tmp.path(), "openai", &ciphertext)
                .expect("write openai dpapi file");
            // ファイル差し替え（openai.dpapi を anthropic.dpapi へ複製）しても復号に失敗すること。
            fs::copy(
                tmp.path().join("openai.dpapi"),
                tmp.path().join("anthropic.dpapi"),
            )
            .expect("copy dpapi file");
            assert!(
                store.read_dpapi_secret(tmp.path(), "anthropic").is_err(),
                "swapped dpapi file must fail decryption"
            );
        }

        #[test]
        fn win_dpapi_ファイル原子書込読込削除とパストラバーサル拒否() {
            let tmp = TestTempDir::new();
            let entropy = b"dev.nexum.test.io:openai";
            let ct1 = win_dpapi::dpapi_protect(b"sk-first-secret", entropy).expect("protect 1");
            let ct2 = win_dpapi::dpapi_protect(b"sk-second-secret", entropy).expect("protect 2");

            assert!(
                win_dpapi::read_dpapi_file(tmp.path(), "openai")
                    .expect("read missing")
                    .is_none()
            );
            assert!(!win_dpapi::delete_dpapi_file(tmp.path(), "openai").expect("delete missing"));

            win_dpapi::write_dpapi_file(tmp.path(), "openai", &ct1).expect("write 1");
            assert_eq!(
                win_dpapi::read_dpapi_file(tmp.path(), "openai").expect("read 1"),
                Some(ct1)
            );

            // 上書き原子的リネーム
            win_dpapi::write_dpapi_file(tmp.path(), "openai", &ct2).expect("write 2");
            assert_eq!(
                win_dpapi::read_dpapi_file(tmp.path(), "openai").expect("read 2"),
                Some(ct2)
            );

            assert!(win_dpapi::delete_dpapi_file(tmp.path(), "openai").expect("delete existing"));
            assert!(
                win_dpapi::read_dpapi_file(tmp.path(), "openai")
                    .expect("read after delete")
                    .is_none()
            );

            // パストラバーサル遮断
            assert!(matches!(
                win_dpapi::write_dpapi_file(tmp.path(), "../escape", b"data"),
                Err(SecretStoreError::InvalidProviderId(_))
            ));
            assert!(matches!(
                win_dpapi::read_dpapi_file(tmp.path(), "../escape"),
                Err(SecretStoreError::InvalidProviderId(_))
            ));
            assert!(matches!(
                win_dpapi::delete_dpapi_file(tmp.path(), "../escape"),
                Err(SecretStoreError::InvalidProviderId(_))
            ));
        }

        #[test]
        fn win_os_keyring_with_fallback_dirのset_get_deleteが実環境で成功しクリーンアップされる() {
            let tmp = TestTempDir::new();
            let service = format!("dev.nexum.test.{}", crate::id::new_id(""));
            let provider_id = "dpapi_e2e_test";
            let canary = "sk-nexum-win-e2e-canary-001";

            let store =
                OsKeyringSecretStore::with_service_name(service).with_fallback_dir(tmp.path());
            assert!(store.is_available().is_ok());

            let _cleanup = KeyCleanupGuard {
                store: &store,
                provider_id,
            };

            store
                .set_provider_key(provider_id, SecretString::new(canary))
                .expect("set_provider_key should succeed via keyring or DPAPI fallback");
            let loaded = store
                .get_provider_key(provider_id)
                .expect("get_provider_key should succeed")
                .expect("stored secret must be present");
            assert_eq!(loaded.expose_secret(), canary);

            assert!(
                store
                    .delete_provider_key(provider_id)
                    .expect("delete_provider_key should succeed")
            );
            assert_eq!(
                store
                    .get_provider_key(provider_id)
                    .expect("get_provider_key after delete should succeed"),
                None
            );
            assert!(
                !store
                    .delete_provider_key(provider_id)
                    .expect("second delete should return false")
            );
        }

        #[test]
        fn win_dpapi_予約dosデバイス名がdpapi_file_pathで拒否される() {
            let tmp = TestTempDir::new();
            for reserved in ["nul", "con", "com1", "prn", "aux", "lpt1", "com9", "lpt9"] {
                assert!(
                    matches!(
                        win_dpapi::dpapi_file_path(tmp.path(), reserved),
                        Err(SecretStoreError::InvalidProviderId(_))
                    ),
                    "reserved DOS device name must be rejected: {reserved}"
                );
            }
        }

        #[test]
        fn win_dpapi_優先読込とstale_read防止を検証する() {
            let tmp = TestTempDir::new();
            let service = format!("dev.nexum.test.{}", crate::id::new_id(""));
            let provider_id = "dpapi_priority_test";
            let old_secret = "sk-nexum-old-keyring-value";
            let new_secret = "sk-nexum-new-dpapi-value";

            let store =
                OsKeyringSecretStore::with_service_name(service).with_fallback_dir(tmp.path());
            let _cleanup = KeyCleanupGuard {
                store: &store,
                provider_id,
            };

            store
                .set_provider_key(provider_id, SecretString::new(old_secret))
                .expect("initial set_provider_key should succeed");

            // フォールバック発生後の状態を模擬し、DPAPI 側へ新値を書き込む。
            let entropy = store.dpapi_entropy(provider_id);
            let ct = win_dpapi::dpapi_protect(new_secret.as_bytes(), entropy.as_bytes())
                .expect("protect new secret");
            win_dpapi::write_dpapi_file(tmp.path(), provider_id, &ct)
                .expect("write new dpapi file");

            // DPAPI 優先読込により古いキーリング値ではなく DPAPI 側の新値が返ること。
            let loaded = store
                .get_provider_key(provider_id)
                .expect("get_provider_key should prefer DPAPI")
                .expect("secret should exist");
            assert_eq!(loaded.expose_secret(), new_secret);

            // 削除後はキーリング・DPAPI ともに消えて None になること。
            assert!(
                store
                    .delete_provider_key(provider_id)
                    .expect("delete_provider_key should succeed")
            );
            assert_eq!(
                store
                    .get_provider_key(provider_id)
                    .expect("get_provider_key after delete should succeed"),
                None
            );
        }

        #[test]
        fn win_os_keyring_too_long超過時にdpapiフォールバックで保存復元削除できる() {
            let tmp = TestTempDir::new();
            let service = format!("dev.nexum.test.{}", crate::id::new_id(""));
            let provider_id = "dpapi_toolong_test";
            let short_secret = "sk-nexum-short-before-toolong";
            // 2000 ASCII 文字 = UTF-16 で 4000 バイト（Windows Credential Manager 上限 2560 バイト超過）。
            let long_secret = format!("sk-{}", "a".repeat(1997));
            assert_eq!(long_secret.len(), 2000);

            let store =
                OsKeyringSecretStore::with_service_name(service).with_fallback_dir(tmp.path());
            let _cleanup = KeyCleanupGuard {
                store: &store,
                provider_id,
            };

            // まず短い値を保存した後、TooLong を起こす長大シークレットで上書きする。
            store
                .set_provider_key(provider_id, SecretString::new(short_secret))
                .expect("initial short set should succeed");
            store
                .set_provider_key(provider_id, SecretString::new(long_secret.as_str()))
                .expect("TooLong secret should succeed via DPAPI fallback");

            let dpapi_path = tmp.path().join(format!("{provider_id}.dpapi"));
            assert!(
                dpapi_path.is_file(),
                "DPAPI fallback file must exist after TooLong fallback"
            );

            let loaded = store
                .get_provider_key(provider_id)
                .expect("get_provider_key should succeed")
                .expect("TooLong secret must be present");
            assert_eq!(loaded.expose_secret(), long_secret);

            assert!(
                store
                    .delete_provider_key(provider_id)
                    .expect("delete_provider_key should succeed")
            );
            assert!(!dpapi_path.exists(), "DPAPI fallback file must be removed");
            assert_eq!(
                store
                    .get_provider_key(provider_id)
                    .expect("get_provider_key after delete should succeed"),
                None
            );
        }
    }
}

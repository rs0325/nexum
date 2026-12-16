//! プロバイダー接続設定（`provider_connections` テーブル）の永続化 CRUD。

use nexum_contracts::ProviderConnectionConfig;
use sqlx::FromRow;

use crate::{SqliteStorage, StorageError, i64_to_u64, u64_to_i64};

const MAX_PROVIDER_ID_CHARS: usize = 128;
const MAX_DISPLAY_NAME_CHARS: usize = 128;
const MAX_PATH_CHARS: usize = 4096;
const MAX_ENDPOINT_CHARS: usize = 2048;

#[derive(Debug, FromRow)]
struct ProviderConnectionRow {
    provider_id: String,
    enabled: i64,
    display_name: Option<String>,
    binary_path: Option<String>,
    home_dir: Option<String>,
    usage_access_enabled: i64,
    endpoint_override: Option<String>,
    updated_at_ms: i64,
}

impl TryFrom<ProviderConnectionRow> for ProviderConnectionConfig {
    type Error = StorageError;

    fn try_from(row: ProviderConnectionRow) -> Result<Self, Self::Error> {
        Ok(Self {
            provider_id: row.provider_id,
            enabled: row.enabled != 0,
            display_name: row.display_name,
            binary_path: row.binary_path,
            home_dir: row.home_dir,
            usage_access_enabled: row.usage_access_enabled != 0,
            endpoint_override: row.endpoint_override,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "provider_connections.updated_at_ms")?,
        })
    }
}

/// `provider_id` の妥当性を検証する（空・空白・制御文字・長さ超過を拒否）。
pub fn validate_provider_connection_id(provider_id: &str) -> Result<(), StorageError> {
    if provider_id.is_empty()
        || provider_id.chars().count() > MAX_PROVIDER_ID_CHARS
        || provider_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(StorageError::InvalidData(
            "provider_id must be non-empty and must not contain whitespace or control characters"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_optional_text_field(
    field_name: &str,
    value: Option<&str>,
    max_chars: usize,
) -> Result<(), StorageError> {
    let Some(raw) = value else {
        return Ok(());
    };
    if raw.trim().is_empty() {
        return Err(StorageError::InvalidData(format!(
            "{field_name} must not be empty or whitespace-only"
        )));
    }
    if raw.chars().count() > max_chars {
        return Err(StorageError::InvalidData(format!(
            "{field_name} exceeds maximum length of {max_chars} characters"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(format!(
            "{field_name} must not contain control characters"
        )));
    }
    Ok(())
}

fn validate_optional_endpoint_override(value: Option<&str>) -> Result<(), StorageError> {
    let Some(raw) = value else {
        return Ok(());
    };
    validate_optional_text_field("endpoint_override", Some(raw), MAX_ENDPOINT_CHARS)?;
    nexum_core::security::validate_provider_endpoint_url(raw, false)
        .map(|_| ())
        .map_err(|err| StorageError::InvalidData(err.to_string()))
}

fn validate_provider_connection_config(
    config: &ProviderConnectionConfig,
) -> Result<(), StorageError> {
    validate_provider_connection_id(&config.provider_id)?;
    validate_optional_text_field(
        "display_name",
        config.display_name.as_deref(),
        MAX_DISPLAY_NAME_CHARS,
    )?;
    validate_optional_text_field("binary_path", config.binary_path.as_deref(), MAX_PATH_CHARS)?;
    validate_optional_text_field("home_dir", config.home_dir.as_deref(), MAX_PATH_CHARS)?;
    validate_optional_endpoint_override(config.endpoint_override.as_deref())?;
    Ok(())
}

impl SqliteStorage {
    /// 永続化済みの全プロバイダー接続設定を `provider_id` 昇順で取得する。
    pub async fn list_provider_connections(
        &self,
    ) -> Result<Vec<ProviderConnectionConfig>, StorageError> {
        let rows: Vec<ProviderConnectionRow> = sqlx::query_as(
            "SELECT provider_id, enabled, display_name, binary_path, home_dir, \
                    usage_access_enabled, endpoint_override, updated_at_ms \
             FROM provider_connections \
             ORDER BY provider_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 指定 `provider_id` のプロバイダー接続設定を取得する。
    pub async fn get_provider_connection(
        &self,
        provider_id: &str,
    ) -> Result<Option<ProviderConnectionConfig>, StorageError> {
        validate_provider_connection_id(provider_id)?;

        let row: Option<ProviderConnectionRow> = sqlx::query_as(
            "SELECT provider_id, enabled, display_name, binary_path, home_dir, \
                    usage_access_enabled, endpoint_override, updated_at_ms \
             FROM provider_connections \
             WHERE provider_id = ?1",
        )
        .bind(provider_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// プロバイダー接続設定を登録または上書き更新する。
    pub async fn upsert_provider_connection(
        &self,
        config: &ProviderConnectionConfig,
    ) -> Result<ProviderConnectionConfig, StorageError> {
        validate_provider_connection_config(config)?;
        let updated_at_ms = u64_to_i64(config.updated_at_ms, "provider_connection.updated_at_ms")?;

        sqlx::query(
            "INSERT INTO provider_connections \
             (provider_id, enabled, display_name, binary_path, home_dir, \
              usage_access_enabled, endpoint_override, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(provider_id) DO UPDATE SET \
                enabled = excluded.enabled, \
                display_name = excluded.display_name, \
                binary_path = excluded.binary_path, \
                home_dir = excluded.home_dir, \
                usage_access_enabled = excluded.usage_access_enabled, \
                endpoint_override = excluded.endpoint_override, \
                updated_at_ms = excluded.updated_at_ms",
        )
        .bind(&config.provider_id)
        .bind(i64::from(config.enabled))
        .bind(&config.display_name)
        .bind(&config.binary_path)
        .bind(&config.home_dir)
        .bind(i64::from(config.usage_access_enabled))
        .bind(&config.endpoint_override)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(config.clone())
    }

    /// 指定 `provider_id` のプロバイダー接続設定を削除する。
    pub async fn delete_provider_connection(
        &self,
        provider_id: &str,
    ) -> Result<bool, StorageError> {
        validate_provider_connection_id(provider_id)?;

        let result = sqlx::query("DELETE FROM provider_connections WHERE provider_id = ?1")
            .bind(provider_id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config(provider_id: &str) -> ProviderConnectionConfig {
        ProviderConnectionConfig {
            provider_id: provider_id.to_owned(),
            enabled: true,
            display_name: Some("Custom Codex".to_owned()),
            binary_path: Some("/usr/local/bin/codex-acp".to_owned()),
            home_dir: Some("~/.codex-alt".to_owned()),
            usage_access_enabled: false,
            endpoint_override: None,
            updated_at_ms: 1_700_000_000_000,
        }
    }

    #[tokio::test]
    async fn provider_connections_crud_and_migration_0012_work() {
        let storage = SqliteStorage::open_in_memory().await.expect("open db");

        assert!(
            storage
                .list_provider_connections()
                .await
                .expect("list empty")
                .is_empty()
        );
        assert!(
            storage
                .get_provider_connection("acp:codex")
                .await
                .expect("get missing")
                .is_none()
        );

        let codex = sample_config("acp:codex");
        let saved = storage
            .upsert_provider_connection(&codex)
            .await
            .expect("insert codex");
        assert_eq!(saved, codex);

        let ollama = ProviderConnectionConfig {
            provider_id: "ollama".to_owned(),
            enabled: true,
            display_name: None,
            binary_path: None,
            home_dir: None,
            usage_access_enabled: true,
            endpoint_override: Some("http://127.0.0.1:11434/v1".to_owned()),
            updated_at_ms: 1_700_000_000_100,
        };
        storage
            .upsert_provider_connection(&ollama)
            .await
            .expect("insert ollama");

        let listed = storage
            .list_provider_connections()
            .await
            .expect("list saved");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].provider_id, "acp:codex");
        assert_eq!(listed[1].provider_id, "ollama");

        // 上書き更新
        let updated_codex = ProviderConnectionConfig {
            enabled: false,
            display_name: None,
            usage_access_enabled: true,
            updated_at_ms: 1_700_000_000_200,
            ..codex
        };
        storage
            .upsert_provider_connection(&updated_codex)
            .await
            .expect("update codex");
        let fetched = storage
            .get_provider_connection("acp:codex")
            .await
            .expect("get codex")
            .expect("codex exists");
        assert_eq!(fetched, updated_codex);

        // 削除
        assert!(
            storage
                .delete_provider_connection("acp:codex")
                .await
                .expect("delete codex")
        );
        assert!(
            !storage
                .delete_provider_connection("acp:codex")
                .await
                .expect("delete again")
        );
        assert!(
            storage
                .get_provider_connection("acp:codex")
                .await
                .expect("get deleted")
                .is_none()
        );
    }

    #[tokio::test]
    async fn provider_connections_rejects_invalid_inputs() {
        let storage = SqliteStorage::open_in_memory().await.expect("open db");

        // 空白・制御文字を含む provider_id
        for bad_id in ["", " ", "acp codex", "acp:codex\n", "acp:codex\0"] {
            let mut cfg = sample_config("acp:codex");
            cfg.provider_id = bad_id.to_owned();
            let err = storage
                .upsert_provider_connection(&cfg)
                .await
                .expect_err("must reject bad provider_id");
            assert!(matches!(err, StorageError::InvalidData(_)));
        }

        // NUL・改行を含む binary_path / home_dir / display_name
        let mut bad_bin = sample_config("acp:codex");
        bad_bin.binary_path = Some("/bin/codex\0evil".to_owned());
        assert!(matches!(
            storage.upsert_provider_connection(&bad_bin).await,
            Err(StorageError::InvalidData(_))
        ));

        let mut bad_home = sample_config("acp:codex");
        bad_home.home_dir = Some("/tmp/home\nnext".to_owned());
        assert!(matches!(
            storage.upsert_provider_connection(&bad_home).await,
            Err(StorageError::InvalidData(_))
        ));

        let mut bad_name = sample_config("acp:codex");
        bad_name.display_name = Some("Bad\rName".to_owned());
        assert!(matches!(
            storage.upsert_provider_connection(&bad_name).await,
            Err(StorageError::InvalidData(_))
        ));

        // 不正スキームの endpoint_override
        for bad_url in [
            "ftp://127.0.0.1:11434",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://",
            "https://example.com/path with space",
            "http://127.0.0.1:11434\nHeader: bad",
            "http://user:pass@127.0.0.1:11434/v1",
            "http://127.0.0.1:11434/v1?x=1",
            "http://127.0.0.1:11434/v1#frag",
            "http://[::ffff:169.254.169.254]/v1",
            "http://[::169.254.169.254]/v1",
            "http://[64:ff9b::a9fe:a9fe]/v1",
            "http://[::ffff:0:a9fe:a9fe]/v1",
            "http://0.1.2.3/v1",
            "http://metadata.google.internal./v1",
        ] {
            let mut cfg = sample_config("ollama");
            cfg.endpoint_override = Some(bad_url.to_owned());
            let err = storage
                .upsert_provider_connection(&cfg)
                .await
                .expect_err("must reject bad endpoint_override");
            assert!(
                matches!(err, StorageError::InvalidData(_)),
                "unexpected error for {bad_url}: {err:?}"
            );
        }
    }
}

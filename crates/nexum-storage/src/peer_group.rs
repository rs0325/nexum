//! `v1.6` 永続化拡張: デスクトップ PC グループ接続（Peer Group）CRUD。

use std::fmt;

use nexum_contracts::{PeerGroupRecord, PeerGroupRole, is_valid_peer_id};
use sqlx::FromRow;

use crate::{SqliteStorage, StorageError};

const MAX_DISPLAY_NAME_CHARS: usize = 80;
const MAX_GROUP_NAME_CHARS: usize = 80;
const MAX_GROUP_ID_CHARS: usize = 64;

fn to_db_ts(ts: u64, field_name: &str) -> Result<i64, StorageError> {
    i64::try_from(ts)
        .map_err(|_| StorageError::InvalidData(format!("{field_name} exceeds i64 range: {ts}")))
}

fn from_db_ts(ts: i64, field_name: &str) -> Result<u64, StorageError> {
    u64::try_from(ts)
        .map_err(|_| StorageError::InvalidData(format!("{field_name} must be non-negative: {ts}")))
}

/// 永続化された自端末（ローカルピア）識別子。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLocalPeerIdentity {
    pub peer_id: String,
    pub display_name: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// 永続化された PC グループ設定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPeerGroup {
    pub group_id: String,
    pub name: String,
    pub role: PeerGroupRole,
    pub coordinator_url: String,
    pub candidate_urls: Vec<String>,
    pub public_url: Option<String>,
    pub lan_enabled: bool,
    pub lan_port: Option<u16>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl StoredPeerGroup {
    /// 共有契約 `PeerGroupRecord` へ変換する。
    pub fn to_contract_record(&self) -> PeerGroupRecord {
        PeerGroupRecord {
            group_id: self.group_id.clone(),
            name: self.name.clone(),
            role: self.role,
            coordinator_url: self.coordinator_url.clone(),
            candidate_urls: self.candidate_urls.clone(),
            public_url: self.public_url.clone(),
            lan_enabled: self.lan_enabled,
            lan_port: self.lan_port,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

/// 永続化された PC グループメンバーレコード（`token_hash` はサーバー内部専用）。
#[derive(Clone, PartialEq, Eq)]
pub struct StoredPeerGroupMember {
    pub group_id: String,
    pub peer_id: String,
    pub display_name: String,
    pub role: PeerGroupRole,
    pub is_client_only: bool,
    pub token_hash: Option<String>,
    pub revoked_at_ms: Option<u64>,
    pub last_seen_at_ms: Option<u64>,
    pub created_at_ms: u64,
}

impl fmt::Debug for StoredPeerGroupMember {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredPeerGroupMember")
            .field("group_id", &self.group_id)
            .field("peer_id", &self.peer_id)
            .field("display_name", &self.display_name)
            .field("role", &self.role)
            .field("is_client_only", &self.is_client_only)
            .field(
                "token_hash",
                &self.token_hash.as_ref().map(|_| "[redacted]"),
            )
            .field("revoked_at_ms", &self.revoked_at_ms)
            .field("last_seen_at_ms", &self.last_seen_at_ms)
            .field("created_at_ms", &self.created_at_ms)
            .finish()
    }
}

#[derive(Debug, FromRow)]
struct LocalPeerIdentityRow {
    peer_id: String,
    display_name: String,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<LocalPeerIdentityRow> for StoredLocalPeerIdentity {
    type Error = StorageError;

    fn try_from(row: LocalPeerIdentityRow) -> Result<Self, Self::Error> {
        Ok(Self {
            peer_id: row.peer_id,
            display_name: row.display_name,
            created_at_ms: from_db_ts(row.created_at_ms, "peer_local_identity.created_at_ms")?,
            updated_at_ms: from_db_ts(row.updated_at_ms, "peer_local_identity.updated_at_ms")?,
        })
    }
}

#[derive(Debug, FromRow)]
struct PeerGroupRow {
    group_id: String,
    name: String,
    role: String,
    coordinator_url: String,
    candidate_urls_json: String,
    public_url: Option<String>,
    lan_enabled: i64,
    lan_port: Option<i64>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<PeerGroupRow> for StoredPeerGroup {
    type Error = StorageError;

    fn try_from(row: PeerGroupRow) -> Result<Self, Self::Error> {
        let role = PeerGroupRole::parse(&row.role).ok_or_else(|| {
            StorageError::InvalidData(format!("invalid peer group role: {}", row.role))
        })?;
        let lan_port = match row.lan_port {
            Some(port) => Some(u16::try_from(port).map_err(|_| {
                StorageError::InvalidData(format!("invalid peer group lan_port: {port}"))
            })?),
            None => None,
        };
        let trimmed_candidates = row.candidate_urls_json.trim();
        let candidate_urls: Vec<String> = if trimmed_candidates.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(trimmed_candidates).map_err(|err| {
                StorageError::InvalidData(format!("invalid peer group candidate_urls_json: {err}"))
            })?
        };
        Ok(Self {
            group_id: row.group_id,
            name: row.name,
            role,
            coordinator_url: row.coordinator_url,
            candidate_urls,
            public_url: row.public_url,
            lan_enabled: row.lan_enabled != 0,
            lan_port,
            created_at_ms: from_db_ts(row.created_at_ms, "peer_groups.created_at_ms")?,
            updated_at_ms: from_db_ts(row.updated_at_ms, "peer_groups.updated_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct PeerGroupMemberRow {
    group_id: String,
    peer_id: String,
    display_name: String,
    role: String,
    is_client_only: i64,
    token_hash: Option<String>,
    revoked_at_ms: Option<i64>,
    last_seen_at_ms: Option<i64>,
    created_at_ms: i64,
}

impl TryFrom<PeerGroupMemberRow> for StoredPeerGroupMember {
    type Error = StorageError;

    fn try_from(row: PeerGroupMemberRow) -> Result<Self, Self::Error> {
        let role = PeerGroupRole::parse(&row.role).ok_or_else(|| {
            StorageError::InvalidData(format!("invalid peer group member role: {}", row.role))
        })?;
        Ok(Self {
            group_id: row.group_id,
            peer_id: row.peer_id,
            display_name: row.display_name,
            role,
            is_client_only: row.is_client_only != 0,
            token_hash: row.token_hash,
            revoked_at_ms: row
                .revoked_at_ms
                .map(|ts| from_db_ts(ts, "peer_group_members.revoked_at_ms"))
                .transpose()?,
            last_seen_at_ms: row
                .last_seen_at_ms
                .map(|ts| from_db_ts(ts, "peer_group_members.last_seen_at_ms"))
                .transpose()?,
            created_at_ms: from_db_ts(row.created_at_ms, "peer_group_members.created_at_ms")?,
        })
    }
}

fn validate_label(raw: &str, field_name: &str, max_chars: usize) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(format!(
            "{field_name} must not be empty"
        )));
    }
    if trimmed.chars().count() > max_chars {
        return Err(StorageError::InvalidData(format!(
            "{field_name} must be at most {max_chars} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(format!(
            "{field_name} must not contain control characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_peer_id(peer_id: &str) -> Result<(), StorageError> {
    if !is_valid_peer_id(peer_id) {
        return Err(StorageError::InvalidData(
            "peer_id must be 1..=64 ASCII [a-zA-Z0-9_-] characters".to_owned(),
        ));
    }
    Ok(())
}

struct ValidatedMemberWrite<'a> {
    group_id: String,
    peer_id: &'a str,
    display_name: String,
    role: &'static str,
    is_client_only: i64,
    token_hash: &'a Option<String>,
    revoked_ts: Option<i64>,
    last_seen_ts: Option<i64>,
    created_ts: i64,
}

fn validate_member_for_write(
    member: &StoredPeerGroupMember,
) -> Result<ValidatedMemberWrite<'_>, StorageError> {
    let group_id = validate_label(&member.group_id, "peer group_id", MAX_GROUP_ID_CHARS)?;
    validate_peer_id(&member.peer_id)?;
    let display_name = validate_label(
        &member.display_name,
        "peer member display_name",
        MAX_DISPLAY_NAME_CHARS,
    )?;
    if let Some(hash) = member.token_hash.as_deref()
        && (hash.trim().is_empty() || hash.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err(StorageError::InvalidData(
            "peer member token_hash must not be empty or contain whitespace/control characters"
                .to_owned(),
        ));
    }
    if member.revoked_at_ms.is_some() && member.token_hash.is_some() {
        return Err(StorageError::InvalidData(
            "revoked peer group member must not retain token_hash".to_owned(),
        ));
    }
    let revoked_ts = member
        .revoked_at_ms
        .map(|ts| to_db_ts(ts, "peer_group_members.revoked_at_ms"))
        .transpose()?;
    let last_seen_ts = member
        .last_seen_at_ms
        .map(|ts| to_db_ts(ts, "peer_group_members.last_seen_at_ms"))
        .transpose()?;
    let created_ts = to_db_ts(member.created_at_ms, "peer_group_members.created_at_ms")?;

    Ok(ValidatedMemberWrite {
        group_id,
        peer_id: &member.peer_id,
        display_name,
        role: member.role.as_str(),
        is_client_only: if member.is_client_only { 1_i64 } else { 0_i64 },
        token_hash: &member.token_hash,
        revoked_ts,
        last_seen_ts,
        created_ts,
    })
}

impl SqliteStorage {
    /// ローカルピア識別子を取得し、未作成であれば原子的に初期化する。
    pub async fn get_or_init_local_peer_identity(
        &self,
        default_peer_id: &str,
        default_display_name: &str,
        now_ms: u64,
    ) -> Result<StoredLocalPeerIdentity, StorageError> {
        validate_peer_id(default_peer_id)?;
        let display_name = validate_label(
            default_display_name,
            "local peer display_name",
            MAX_DISPLAY_NAME_CHARS,
        )?;
        let now_ts = to_db_ts(now_ms, "now_ms")?;

        sqlx::query(
            r#"
            INSERT OR IGNORE INTO peer_local_identity (
                id, peer_id, display_name, created_at_ms, updated_at_ms
            ) VALUES (1, ?, ?, ?, ?)
            "#,
        )
        .bind(default_peer_id)
        .bind(&display_name)
        .bind(now_ts)
        .bind(now_ts)
        .execute(&self.pool)
        .await?;

        let row: LocalPeerIdentityRow = sqlx::query_as(
            r#"
            SELECT peer_id, display_name, created_at_ms, updated_at_ms
            FROM peer_local_identity
            WHERE id = 1
            "#,
        )
        .fetch_one(&self.pool)
        .await?;

        StoredLocalPeerIdentity::try_from(row)
    }

    /// ローカルピアの表示名を更新する。
    pub async fn update_local_peer_display_name(
        &self,
        display_name: &str,
        now_ms: u64,
    ) -> Result<StoredLocalPeerIdentity, StorageError> {
        let display_name = validate_label(
            display_name,
            "local peer display_name",
            MAX_DISPLAY_NAME_CHARS,
        )?;
        let now_ts = to_db_ts(now_ms, "now_ms")?;

        let result = sqlx::query(
            r#"
            UPDATE peer_local_identity
            SET display_name = ?, updated_at_ms = ?
            WHERE id = 1
            "#,
        )
        .bind(&display_name)
        .bind(now_ts)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(StorageError::NotFound(
                "local peer identity is not initialized".to_owned(),
            ));
        }

        let row: LocalPeerIdentityRow = sqlx::query_as(
            r#"
            SELECT peer_id, display_name, created_at_ms, updated_at_ms
            FROM peer_local_identity
            WHERE id = 1
            "#,
        )
        .fetch_one(&self.pool)
        .await?;

        StoredLocalPeerIdentity::try_from(row)
    }

    /// ローカルピアの `peer_id` を新しい値へローテーションする（正規のグループ退出・失効後再参加用）。
    pub async fn rotate_local_peer_id(
        &self,
        new_peer_id: &str,
        now_ms: u64,
    ) -> Result<StoredLocalPeerIdentity, StorageError> {
        validate_peer_id(new_peer_id)?;
        let now_ts = to_db_ts(now_ms, "now_ms")?;

        let result = sqlx::query(
            r#"
            UPDATE peer_local_identity
            SET peer_id = ?, updated_at_ms = ?
            WHERE id = 1
            "#,
        )
        .bind(new_peer_id)
        .bind(now_ts)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(StorageError::NotFound(
                "local peer identity is not initialized".to_owned(),
            ));
        }

        let row: LocalPeerIdentityRow = sqlx::query_as(
            r#"
            SELECT peer_id, display_name, created_at_ms, updated_at_ms
            FROM peer_local_identity
            WHERE id = 1
            "#,
        )
        .fetch_one(&self.pool)
        .await?;

        StoredLocalPeerIdentity::try_from(row)
    }

    /// 現在所属しているアクティブな PC グループを取得する。
    pub async fn get_active_peer_group(&self) -> Result<Option<StoredPeerGroup>, StorageError> {
        let row: Option<PeerGroupRow> = sqlx::query_as(
            r#"
            SELECT
                group_id, name, role, coordinator_url, candidate_urls_json, public_url,
                lan_enabled, lan_port, created_at_ms, updated_at_ms
            FROM peer_groups
            ORDER BY updated_at_ms DESC, created_at_ms DESC
            LIMIT 1
            "#,
        )
        .fetch_optional(&self.pool)
        .await?;

        row.map(StoredPeerGroup::try_from).transpose()
    }

    /// アクティブな PC グループをトランザクション内で保存する。
    ///
    /// 同一 `group_id` の場合はインプレース更新し、`ON DELETE CASCADE` でメンバーが消えないようにする。
    /// 別 `group_id` へ切り替える場合は旧グループを先に削除し、アクティブグループを 1 件に保つ。
    pub async fn save_peer_group(&self, group: &StoredPeerGroup) -> Result<(), StorageError> {
        let group_id = validate_label(&group.group_id, "peer group_id", MAX_GROUP_ID_CHARS)?;
        let name = validate_label(&group.name, "peer group name", MAX_GROUP_NAME_CHARS)?;
        let coordinator_url = group.coordinator_url.trim();
        if coordinator_url.is_empty() {
            return Err(StorageError::InvalidData(
                "peer group coordinator_url must not be empty".to_owned(),
            ));
        }
        let mut normalized_candidates: Vec<String> = Vec::with_capacity(group.candidate_urls.len());
        for raw in &group.candidate_urls {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !normalized_candidates.iter().any(|u| u == trimmed) {
                normalized_candidates.push(trimmed.to_owned());
            }
        }
        let candidate_urls_json = serde_json::to_string(&normalized_candidates)?;
        let public_url = group
            .public_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let lan_port = group.lan_port.map(i64::from);
        let created_ts = to_db_ts(group.created_at_ms, "peer_groups.created_at_ms")?;
        let updated_ts = to_db_ts(group.updated_at_ms, "peer_groups.updated_at_ms")?;

        let mut tx = self.pool.begin().await?;

        sqlx::query("DELETE FROM peer_groups WHERE group_id != ?")
            .bind(&group_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            r#"
            INSERT INTO peer_groups (
                group_id, name, role, coordinator_url, candidate_urls_json, public_url,
                lan_enabled, lan_port, created_at_ms, updated_at_ms
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(group_id) DO UPDATE SET
                name = excluded.name,
                role = excluded.role,
                coordinator_url = excluded.coordinator_url,
                candidate_urls_json = excluded.candidate_urls_json,
                public_url = excluded.public_url,
                lan_enabled = excluded.lan_enabled,
                lan_port = excluded.lan_port,
                updated_at_ms = excluded.updated_at_ms
            "#,
        )
        .bind(&group_id)
        .bind(&name)
        .bind(group.role.as_str())
        .bind(coordinator_url)
        .bind(&candidate_urls_json)
        .bind(public_url)
        .bind(if group.lan_enabled { 1_i64 } else { 0_i64 })
        .bind(lan_port)
        .bind(created_ts)
        .bind(updated_ts)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    /// 指定した PC グループを削除する（関連メンバーもカスケード削除される）。
    pub async fn delete_peer_group(&self, group_id: &str) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM peer_groups WHERE group_id = ?")
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 指定グループのメンバー一覧を取得する。
    pub async fn list_peer_group_members(
        &self,
        group_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<StoredPeerGroupMember>, StorageError> {
        let rows: Vec<PeerGroupMemberRow> = if include_revoked {
            sqlx::query_as(
                r#"
                SELECT
                    group_id, peer_id, display_name, role, is_client_only, token_hash,
                    revoked_at_ms, last_seen_at_ms, created_at_ms
                FROM peer_group_members
                WHERE group_id = ?
                ORDER BY CASE WHEN role = 'owner' THEN 0 ELSE 1 END, created_at_ms ASC, peer_id ASC
                "#,
            )
            .bind(group_id)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as(
                r#"
                SELECT
                    group_id, peer_id, display_name, role, is_client_only, token_hash,
                    revoked_at_ms, last_seen_at_ms, created_at_ms
                FROM peer_group_members
                WHERE group_id = ? AND revoked_at_ms IS NULL
                ORDER BY CASE WHEN role = 'owner' THEN 0 ELSE 1 END, created_at_ms ASC, peer_id ASC
                "#,
            )
            .bind(group_id)
            .fetch_all(&self.pool)
            .await?
        };

        rows.into_iter()
            .map(StoredPeerGroupMember::try_from)
            .collect()
    }

    /// PC グループメンバーを追加または更新する。
    pub async fn upsert_peer_group_member(
        &self,
        member: &StoredPeerGroupMember,
    ) -> Result<(), StorageError> {
        let v = validate_member_for_write(member)?;

        sqlx::query(
            r#"
            INSERT INTO peer_group_members (
                group_id, peer_id, display_name, role, is_client_only, token_hash,
                revoked_at_ms, last_seen_at_ms, created_at_ms
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(group_id, peer_id) DO UPDATE SET
                display_name = excluded.display_name,
                role = excluded.role,
                is_client_only = excluded.is_client_only,
                token_hash = excluded.token_hash,
                revoked_at_ms = excluded.revoked_at_ms,
                last_seen_at_ms = excluded.last_seen_at_ms
            "#,
        )
        .bind(&v.group_id)
        .bind(v.peer_id)
        .bind(&v.display_name)
        .bind(v.role)
        .bind(v.is_client_only)
        .bind(v.token_hash)
        .bind(v.revoked_ts)
        .bind(v.last_seen_ts)
        .bind(v.created_ts)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// 招待参加用の新規メンバー登録（既存 `(group_id, peer_id)` の上書きを禁止し `StorageError::Conflict` を返す）。
    pub async fn insert_new_peer_group_member(
        &self,
        member: &StoredPeerGroupMember,
    ) -> Result<(), StorageError> {
        let v = validate_member_for_write(member)?;

        sqlx::query(
            r#"
            INSERT INTO peer_group_members (
                group_id, peer_id, display_name, role, is_client_only, token_hash,
                revoked_at_ms, last_seen_at_ms, created_at_ms
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&v.group_id)
        .bind(v.peer_id)
        .bind(&v.display_name)
        .bind(v.role)
        .bind(v.is_client_only)
        .bind(v.token_hash)
        .bind(v.revoked_ts)
        .bind(v.last_seen_ts)
        .bind(v.created_ts)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// 指定メンバーを失効させ、`token_hash` を消去する。
    pub async fn revoke_peer_group_member(
        &self,
        group_id: &str,
        peer_id: &str,
        revoked_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let revoked_ts = to_db_ts(revoked_at_ms, "revoked_at_ms")?;
        let result = sqlx::query(
            r#"
            UPDATE peer_group_members
            SET revoked_at_ms = ?, token_hash = NULL
            WHERE group_id = ? AND peer_id = ? AND revoked_at_ms IS NULL
            "#,
        )
        .bind(revoked_ts)
        .bind(group_id)
        .bind(peer_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// トークンハッシュから失効していないアクティブメンバーを検索する。
    pub async fn find_active_peer_member_by_token_hash(
        &self,
        group_id: &str,
        token_hash: &str,
    ) -> Result<Option<StoredPeerGroupMember>, StorageError> {
        if token_hash.is_empty() {
            return Ok(None);
        }

        let row: Option<PeerGroupMemberRow> = sqlx::query_as(
            r#"
            SELECT
                group_id, peer_id, display_name, role, is_client_only, token_hash,
                revoked_at_ms, last_seen_at_ms, created_at_ms
            FROM peer_group_members
            WHERE group_id = ? AND token_hash = ? AND revoked_at_ms IS NULL
            LIMIT 1
            "#,
        )
        .bind(group_id)
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;

        row.map(StoredPeerGroupMember::try_from).transpose()
    }

    /// 指定メンバーの最終疎通時刻を更新する（失効済みメンバーは更新しない）。
    pub async fn touch_peer_group_member_last_seen(
        &self,
        group_id: &str,
        peer_id: &str,
        last_seen_at_ms: u64,
    ) -> Result<(), StorageError> {
        let last_seen_ts = to_db_ts(last_seen_at_ms, "last_seen_at_ms")?;
        sqlx::query(
            r#"
            UPDATE peer_group_members
            SET last_seen_at_ms = ?
            WHERE group_id = ? AND peer_id = ? AND revoked_at_ms IS NULL
            "#,
        )
        .bind(last_seen_ts)
        .bind(group_id)
        .bind(peer_id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn open_memory_storage() -> SqliteStorage {
        SqliteStorage::open_in_memory()
            .await
            .expect("in-memory storage should initialize")
    }

    #[tokio::test]
    async fn ローカルピア識別子の初期化と表示名更新が原子的かつ冪等に動作する() {
        let storage = open_memory_storage().await;

        let first = storage
            .get_or_init_local_peer_identity("pc-main-01", "Main Desktop", 1_000)
            .await
            .expect("init identity");
        assert_eq!(first.peer_id, "pc-main-01");
        assert_eq!(first.display_name, "Main Desktop");
        assert_eq!(first.created_at_ms, 1_000);
        assert_eq!(first.updated_at_ms, 1_000);

        // 2 回目は別デフォルト値を渡しても既存レコードを維持する
        let second = storage
            .get_or_init_local_peer_identity("pc-other-02", "Other PC", 2_000)
            .await
            .expect("get existing identity");
        assert_eq!(second, first);

        // 表示名のみ更新できる
        let updated = storage
            .update_local_peer_display_name("Workstation A", 3_000)
            .await
            .expect("update display name");
        assert_eq!(updated.peer_id, "pc-main-01");
        assert_eq!(updated.display_name, "Workstation A");
        assert_eq!(updated.created_at_ms, 1_000);
        assert_eq!(updated.updated_at_ms, 3_000);

        // peer_id ローテーションは表示名・作成時刻を保持したまま peer_id のみ更新する
        let rotated = storage
            .rotate_local_peer_id("pc-main-02", 4_000)
            .await
            .expect("rotate peer_id");
        assert_eq!(rotated.peer_id, "pc-main-02");
        assert_eq!(rotated.display_name, "Workstation A");
        assert_eq!(rotated.created_at_ms, 1_000);
        assert_eq!(rotated.updated_at_ms, 4_000);
    }

    #[tokio::test]
    async fn グループ保存のインプレース更新はメンバーを保持し削除時はカスケード削除する() {
        let storage = open_memory_storage().await;
        assert!(
            storage
                .get_active_peer_group()
                .await
                .expect("empty group")
                .is_none()
        );

        let group = StoredPeerGroup {
            group_id: "grp-1".to_owned(),
            name: "Home Lab".to_owned(),
            role: PeerGroupRole::Owner,
            coordinator_url: "http://127.0.0.1:48200".to_owned(),
            candidate_urls: Vec::new(),
            public_url: Some("https://lab.example.ts.net".to_owned()),
            lan_enabled: true,
            lan_port: Some(48200),
            created_at_ms: 10_000,
            updated_at_ms: 10_000,
        };
        storage.save_peer_group(&group).await.expect("save group");

        let owner = StoredPeerGroupMember {
            group_id: "grp-1".to_owned(),
            peer_id: "pc-owner".to_owned(),
            display_name: "Owner PC".to_owned(),
            role: PeerGroupRole::Owner,
            is_client_only: false,
            token_hash: None,
            revoked_at_ms: None,
            last_seen_at_ms: Some(10_500),
            created_at_ms: 10_000,
        };
        let member = StoredPeerGroupMember {
            group_id: "grp-1".to_owned(),
            peer_id: "pc-member".to_owned(),
            display_name: "Laptop".to_owned(),
            role: PeerGroupRole::Member,
            is_client_only: false,
            token_hash: Some("hash_abc123".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: Some(10_600),
            created_at_ms: 10_100,
        };
        storage
            .upsert_peer_group_member(&owner)
            .await
            .expect("upsert owner");
        storage
            .upsert_peer_group_member(&member)
            .await
            .expect("upsert member");

        // 同一 group_id のインプレース更新でメンバーが消えないこと
        let updated_group = StoredPeerGroup {
            name: "Home Lab Updated".to_owned(),
            public_url: None,
            updated_at_ms: 20_000,
            ..group.clone()
        };
        storage
            .save_peer_group(&updated_group)
            .await
            .expect("in-place update");

        let fetched = storage
            .get_active_peer_group()
            .await
            .expect("fetch group")
            .expect("group exists");
        assert_eq!(fetched.name, "Home Lab Updated");
        assert_eq!(fetched.public_url, None);
        assert_eq!(fetched.created_at_ms, 10_000);
        assert_eq!(fetched.updated_at_ms, 20_000);

        let members = storage
            .list_peer_group_members("grp-1", true)
            .await
            .expect("list members");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].peer_id, "pc-owner");
        assert_eq!(members[1].peer_id, "pc-member");

        // グループ削除でメンバーもカスケード削除されること
        assert!(storage.delete_peer_group("grp-1").await.expect("delete"));
        assert!(
            !storage
                .delete_peer_group("grp-1")
                .await
                .expect("delete again")
        );
        assert!(
            storage
                .get_active_peer_group()
                .await
                .expect("no active group")
                .is_none()
        );
        assert!(
            storage
                .list_peer_group_members("grp-1", true)
                .await
                .expect("members cascaded")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn トークンハッシュ検索と失効および最終疎通時刻更新が動作する() {
        let storage = open_memory_storage().await;
        let group = StoredPeerGroup {
            group_id: "grp-2".to_owned(),
            name: "Studio".to_owned(),
            role: PeerGroupRole::Owner,
            coordinator_url: "http://192.168.1.10:48200".to_owned(),
            candidate_urls: Vec::new(),
            public_url: None,
            lan_enabled: true,
            lan_port: Some(48200),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        storage.save_peer_group(&group).await.expect("save group");

        let member = StoredPeerGroupMember {
            group_id: "grp-2".to_owned(),
            peer_id: "pc-sub".to_owned(),
            display_name: "Sub PC".to_owned(),
            role: PeerGroupRole::Member,
            is_client_only: false,
            token_hash: Some("sha256_token_01".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: None,
            created_at_ms: 1_100,
        };
        storage
            .upsert_peer_group_member(&member)
            .await
            .expect("upsert member");

        // トークンハッシュで検索できる
        let found = storage
            .find_active_peer_member_by_token_hash("grp-2", "sha256_token_01")
            .await
            .expect("find by token")
            .expect("member found");
        assert_eq!(found.peer_id, "pc-sub");
        assert_eq!(found.last_seen_at_ms, None);

        // 最終疎通時刻を更新できる
        storage
            .touch_peer_group_member_last_seen("grp-2", "pc-sub", 5_555)
            .await
            .expect("touch last seen");
        let after_touch = storage
            .find_active_peer_member_by_token_hash("grp-2", "sha256_token_01")
            .await
            .expect("find after touch")
            .expect("member still active");
        assert_eq!(after_touch.last_seen_at_ms, Some(5_555));

        // 失効すると token_hash が消去され、アクティブ検索・通常一覧から除外される
        assert!(
            storage
                .revoke_peer_group_member("grp-2", "pc-sub", 9_999)
                .await
                .expect("revoke member")
        );
        // 二重失効は false
        assert!(
            !storage
                .revoke_peer_group_member("grp-2", "pc-sub", 10_000)
                .await
                .expect("revoke twice")
        );
        assert!(
            storage
                .find_active_peer_member_by_token_hash("grp-2", "sha256_token_01")
                .await
                .expect("find revoked")
                .is_none()
        );
        assert!(
            storage
                .list_peer_group_members("grp-2", false)
                .await
                .expect("active list")
                .is_empty()
        );

        let all_members = storage
            .list_peer_group_members("grp-2", true)
            .await
            .expect("all list");
        assert_eq!(all_members.len(), 1);
        assert_eq!(all_members[0].revoked_at_ms, Some(9_999));
        assert_eq!(all_members[0].token_hash, None);
    }

    #[tokio::test]
    async fn 別グループ保存時は旧グループが原子的に置換される() {
        let storage = open_memory_storage().await;
        let first = StoredPeerGroup {
            group_id: "grp-a".to_owned(),
            name: "Group A".to_owned(),
            role: PeerGroupRole::Owner,
            coordinator_url: "http://127.0.0.1:1".to_owned(),
            candidate_urls: Vec::new(),
            public_url: None,
            lan_enabled: false,
            lan_port: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        storage.save_peer_group(&first).await.expect("save first");
        storage
            .upsert_peer_group_member(&StoredPeerGroupMember {
                group_id: "grp-a".to_owned(),
                peer_id: "pc_old_member".to_owned(),
                display_name: "Old Member".to_owned(),
                role: PeerGroupRole::Member,
                is_client_only: false,
                token_hash: Some("deadbeef".to_owned()),
                revoked_at_ms: None,
                last_seen_at_ms: None,
                created_at_ms: 110,
            })
            .await
            .expect("upsert old member");

        let second = StoredPeerGroup {
            group_id: "grp-b".to_owned(),
            name: "Group B".to_owned(),
            role: PeerGroupRole::Member,
            coordinator_url: "https://hub.example.ts.net".to_owned(),
            candidate_urls: Vec::new(),
            public_url: None,
            lan_enabled: false,
            lan_port: None,
            created_at_ms: 200,
            updated_at_ms: 200,
        };
        storage.save_peer_group(&second).await.expect("save second");

        let active = storage
            .get_active_peer_group()
            .await
            .expect("get active")
            .expect("active exists");
        assert_eq!(active.group_id, "grp-b");
        assert_eq!(active.role, PeerGroupRole::Member);
        assert!(
            storage
                .list_peer_group_members("grp-a", true)
                .await
                .expect("list old group members")
                .is_empty(),
            "old group members must be cascade-deleted"
        );
    }

    #[tokio::test]
    async fn 不正なlan_portや矛盾トークンを拒否しdebug出力でtoken_hashをマスクする() {
        let storage = open_memory_storage().await;
        for bad_port in [-1_i64, 65_536_i64] {
            sqlx::query("DELETE FROM peer_groups")
                .execute(&storage.pool)
                .await
                .expect("clear");
            sqlx::query(
                r#"
                INSERT INTO peer_groups (
                    group_id, name, role, coordinator_url, public_url,
                    lan_enabled, lan_port, created_at_ms, updated_at_ms
                ) VALUES ('grp-bad', 'Bad', 'owner', 'http://127.0.0.1:1', NULL, 1, ?, 1, 1)
                "#,
            )
            .bind(bad_port)
            .execute(&storage.pool)
            .await
            .expect("insert bad port");

            let err = storage
                .get_active_peer_group()
                .await
                .expect_err("out-of-range lan_port must fail");
            assert!(matches!(err, StorageError::InvalidData(_)));
        }

        // トリム済み group_id・矛盾した失効+トークン・空トークンの検証
        storage
            .save_peer_group(&StoredPeerGroup {
                group_id: " grp-clean ".to_owned(),
                name: "Clean".to_owned(),
                role: PeerGroupRole::Owner,
                coordinator_url: "http://127.0.0.1:1".to_owned(),
                candidate_urls: Vec::new(),
                public_url: None,
                lan_enabled: false,
                lan_port: None,
                created_at_ms: 10,
                updated_at_ms: 10,
            })
            .await
            .expect("save trimmed group_id");
        assert_eq!(
            storage
                .get_active_peer_group()
                .await
                .expect("get")
                .expect("some")
                .group_id,
            "grp-clean"
        );

        let revoked_with_hash = StoredPeerGroupMember {
            group_id: "grp-clean".to_owned(),
            peer_id: "pc_x".to_owned(),
            display_name: "PC X".to_owned(),
            role: PeerGroupRole::Member,
            is_client_only: false,
            token_hash: Some("secret_hash_abc123".to_owned()),
            revoked_at_ms: Some(99),
            last_seen_at_ms: None,
            created_at_ms: 10,
        };
        assert!(matches!(
            storage.upsert_peer_group_member(&revoked_with_hash).await,
            Err(StorageError::InvalidData(_))
        ));

        let debug_str = format!("{revoked_with_hash:?}");
        assert!(!debug_str.contains("secret_hash_abc123"));
        assert!(debug_str.contains("[redacted]"));
    }

    #[tokio::test]
    async fn ファイルdbでのローカルピア識別子並行初期化が同一idへ収束する() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("peer-concurrent.db");
        let s1 = SqliteStorage::open(&db_path).await.expect("open s1");
        let s2 = SqliteStorage::open(&db_path).await.expect("open s2");

        let (r1, r2) = tokio::join!(
            s1.get_or_init_local_peer_identity("pc_first", "First PC", 1_000),
            s2.get_or_init_local_peer_identity("pc_second", "Second PC", 2_000),
        );
        let id1 = r1.expect("init 1");
        let id2 = r2.expect("init 2");
        assert_eq!(id1.peer_id, id2.peer_id);
        assert_eq!(id1.display_name, id2.display_name);
    }

    #[tokio::test]
    async fn candidate_urlsの保存更新と既存db空既定値互換が動作する() {
        let storage = open_memory_storage().await;

        // マイグレーション 0014 の DEFAULT '[]' 互換（candidate_urls_json 未指定 INSERT）
        sqlx::query(
            r#"
            INSERT INTO peer_groups (
                group_id, name, role, coordinator_url, public_url,
                lan_enabled, lan_port, created_at_ms, updated_at_ms
            ) VALUES ('grp-legacy', 'Legacy', 'member', 'http://192.168.1.10:48200', NULL, 0, NULL, 100, 100)
            "#,
        )
        .execute(&storage.pool)
        .await
        .expect("insert legacy row");

        let legacy = storage
            .get_active_peer_group()
            .await
            .expect("get legacy")
            .expect("legacy exists");
        assert!(legacy.candidate_urls.is_empty());
        assert!(legacy.to_contract_record().candidate_urls.is_empty());

        // candidate_urls の保存（トリム・空要素除去・重複排除）
        let with_urls = StoredPeerGroup {
            candidate_urls: vec![
                " https://hub.example.ts.net ".to_owned(),
                "".to_owned(),
                "http://100.64.1.2:48200".to_owned(),
                "https://hub.example.ts.net".to_owned(),
            ],
            updated_at_ms: 200,
            ..legacy
        };
        storage
            .save_peer_group(&with_urls)
            .await
            .expect("save with candidate_urls");

        let fetched = storage
            .get_active_peer_group()
            .await
            .expect("fetch updated")
            .expect("exists");
        assert_eq!(
            fetched.candidate_urls,
            vec![
                "https://hub.example.ts.net".to_owned(),
                "http://100.64.1.2:48200".to_owned(),
            ]
        );
        assert_eq!(
            fetched.to_contract_record().candidate_urls,
            fetched.candidate_urls
        );

        // インプレース更新で candidate_urls が書き換わること
        let updated = StoredPeerGroup {
            candidate_urls: vec!["http://[fd00::1]:48200".to_owned()],
            updated_at_ms: 300,
            ..fetched
        };
        storage
            .save_peer_group(&updated)
            .await
            .expect("update candidate_urls");
        let after = storage
            .get_active_peer_group()
            .await
            .expect("fetch after update")
            .expect("exists");
        assert_eq!(after.candidate_urls, vec!["http://[fd00::1]:48200"]);
    }

    #[tokio::test]
    async fn viewerロールの永続化とpeer_groups制約維持および重複peer_id拒否が機能する() {
        let storage = open_memory_storage().await;

        let group = StoredPeerGroup {
            group_id: "grp-viewer".to_owned(),
            name: "Viewer Test".to_owned(),
            role: PeerGroupRole::Owner,
            coordinator_url: "http://127.0.0.1:48200".to_owned(),
            candidate_urls: Vec::new(),
            public_url: None,
            lan_enabled: false,
            lan_port: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        storage.save_peer_group(&group).await.expect("save group");

        // peer_groups.role には 'viewer' を保存できない（CHECK 制約維持）
        let viewer_group_err = storage
            .save_peer_group(&StoredPeerGroup {
                group_id: "grp-viewer-bad".to_owned(),
                role: PeerGroupRole::Viewer,
                ..group.clone()
            })
            .await;
        assert!(viewer_group_err.is_err());

        // 既存 member を新規登録
        let member = StoredPeerGroupMember {
            group_id: "grp-viewer".to_owned(),
            peer_id: "pc-existing".to_owned(),
            display_name: "Desktop PC".to_owned(),
            role: PeerGroupRole::Member,
            is_client_only: false,
            token_hash: Some("hash_member_original".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: Some(1_100),
            created_at_ms: 1_050,
        };
        storage
            .insert_new_peer_group_member(&member)
            .await
            .expect("insert member");

        // 同一 peer_id への重複新規登録は Conflict で拒否され、既存行が改ざんされない
        let hijack_attempt = StoredPeerGroupMember {
            group_id: "grp-viewer".to_owned(),
            peer_id: "pc-existing".to_owned(),
            display_name: "Hijacked".to_owned(),
            role: PeerGroupRole::Viewer,
            is_client_only: true,
            token_hash: Some("hash_hijack".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: Some(2_000),
            created_at_ms: 2_000,
        };
        assert!(matches!(
            storage.insert_new_peer_group_member(&hijack_attempt).await,
            Err(StorageError::Conflict(_))
        ));

        let still_original = storage
            .find_active_peer_member_by_token_hash("grp-viewer", "hash_member_original")
            .await
            .expect("find original")
            .expect("original member intact");
        assert_eq!(still_original.display_name, "Desktop PC");
        assert_eq!(still_original.role, PeerGroupRole::Member);

        // viewer ロールの新規登録・トークン検索・一覧・失効が動作する
        let viewer = StoredPeerGroupMember {
            group_id: "grp-viewer".to_owned(),
            peer_id: "ios-viewer-01".to_owned(),
            display_name: "Pocket Viewer".to_owned(),
            role: PeerGroupRole::Viewer,
            is_client_only: true,
            token_hash: Some("hash_viewer_01".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: Some(1_200),
            created_at_ms: 1_200,
        };
        storage
            .insert_new_peer_group_member(&viewer)
            .await
            .expect("insert viewer");

        let found_viewer = storage
            .find_active_peer_member_by_token_hash("grp-viewer", "hash_viewer_01")
            .await
            .expect("find viewer")
            .expect("viewer exists");
        assert_eq!(found_viewer.role, PeerGroupRole::Viewer);
        assert_eq!(found_viewer.display_name, "Pocket Viewer");

        // 失効後も同一 peer_id の再登録は Conflict で拒否される
        assert!(
            storage
                .revoke_peer_group_member("grp-viewer", "ios-viewer-01", 3_000)
                .await
                .expect("revoke viewer")
        );
        assert!(matches!(
            storage
                .insert_new_peer_group_member(&StoredPeerGroupMember {
                    token_hash: Some("hash_viewer_02".to_owned()),
                    ..viewer
                })
                .await,
            Err(StorageError::Conflict(_))
        ));

        // インデックス idx_peer_group_members_token_hash が再作成されていること
        let idx_name: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_peer_group_members_token_hash'",
        )
        .fetch_optional(&storage.pool)
        .await
        .expect("query index");
        assert_eq!(
            idx_name.as_deref(),
            Some("idx_peer_group_members_token_hash")
        );

        // グループ削除時の ON DELETE CASCADE が維持されていること
        assert!(
            storage
                .delete_peer_group("grp-viewer")
                .await
                .expect("delete")
        );
        assert!(
            storage
                .list_peer_group_members("grp-viewer", true)
                .await
                .expect("list after delete")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn マイグレーション0015適用時に既存メンバーデータが保持される() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("migrate-0015.db");

        // 0011 + 0014 相当の旧スキーマと既存データを先に投入してから 0015 を実行して確認する
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .expect("open raw sqlite");

        sqlx::raw_sql(include_str!("../migrations/0011_v1_6_peer_groups.sql"))
            .execute(&pool)
            .await
            .expect("apply 0011");
        sqlx::raw_sql(include_str!("../migrations/0014_peer_group_endpoints.sql"))
            .execute(&pool)
            .await
            .expect("apply 0014");

        sqlx::query(
            r#"
            INSERT INTO peer_groups (
                group_id, name, role, coordinator_url, candidate_urls_json,
                public_url, lan_enabled, lan_port, created_at_ms, updated_at_ms
            ) VALUES ('grp-mig', 'Legacy Lab', 'owner', 'http://127.0.0.1:48200', '[]', NULL, 0, NULL, 100, 100)
            "#,
        )
        .execute(&pool)
        .await
        .expect("seed group");

        sqlx::query(
            r#"
            INSERT INTO peer_group_members (
                group_id, peer_id, display_name, role, token_hash,
                revoked_at_ms, last_seen_at_ms, created_at_ms
            ) VALUES ('grp-mig', 'pc-legacy', 'Legacy PC', 'member', 'hash_legacy', NULL, 150, 120)
            "#,
        )
        .execute(&pool)
        .await
        .expect("seed member");

        sqlx::raw_sql(include_str!(
            "../migrations/0015_peer_group_viewer_role.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply 0015");

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM peer_group_members WHERE group_id = 'grp-mig' AND peer_id = 'pc-legacy' AND role = 'member' AND token_hash = 'hash_legacy'",
        )
        .fetch_one(&pool)
        .await
        .expect("count preserved");
        assert_eq!(count, 1);

        // 0015 適用後は 'viewer' を挿入できる
        sqlx::query(
            r#"
            INSERT INTO peer_group_members (
                group_id, peer_id, display_name, role, token_hash,
                revoked_at_ms, last_seen_at_ms, created_at_ms
            ) VALUES ('grp-mig', 'viewer-new', 'Viewer Device', 'viewer', 'hash_v', NULL, 200, 200)
            "#,
        )
        .execute(&pool)
        .await
        .expect("insert viewer after 0015");

        // 0016 適用後は既存行の is_client_only が既定値 0 (false) で保持される
        sqlx::raw_sql(include_str!(
            "../migrations/0016_peer_group_client_only_member.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply 0016");

        let legacy_flag: i64 = sqlx::query_scalar(
            "SELECT is_client_only FROM peer_group_members WHERE group_id = 'grp-mig' AND peer_id = 'pc-legacy'",
        )
        .fetch_one(&pool)
        .await
        .expect("select is_client_only");
        assert_eq!(legacy_flag, 0);
    }

    #[tokio::test]
    async fn client_onlyメンバーの永続化と検索および一覧取得が動作する() {
        let storage = open_memory_storage().await;
        let group = StoredPeerGroup {
            group_id: "grp-client-only".to_owned(),
            name: "Mobile Control".to_owned(),
            role: PeerGroupRole::Owner,
            coordinator_url: "http://127.0.0.1:48200".to_owned(),
            candidate_urls: Vec::new(),
            public_url: None,
            lan_enabled: false,
            lan_port: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        storage.save_peer_group(&group).await.expect("save group");

        let desktop_member = StoredPeerGroupMember {
            group_id: "grp-client-only".to_owned(),
            peer_id: "pc-desktop".to_owned(),
            display_name: "Desktop".to_owned(),
            role: PeerGroupRole::Member,
            is_client_only: false,
            token_hash: Some("hash_desktop".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: Some(1_100),
            created_at_ms: 1_050,
        };
        let mobile_member = StoredPeerGroupMember {
            group_id: "grp-client-only".to_owned(),
            peer_id: "ios-member".to_owned(),
            display_name: "iPhone Control".to_owned(),
            role: PeerGroupRole::Member,
            is_client_only: true,
            token_hash: Some("hash_ios".to_owned()),
            revoked_at_ms: None,
            last_seen_at_ms: Some(1_200),
            created_at_ms: 1_150,
        };
        storage
            .insert_new_peer_group_member(&desktop_member)
            .await
            .expect("insert desktop");
        storage
            .insert_new_peer_group_member(&mobile_member)
            .await
            .expect("insert mobile");

        let found = storage
            .find_active_peer_member_by_token_hash("grp-client-only", "hash_ios")
            .await
            .expect("find by token")
            .expect("mobile member exists");
        assert_eq!(found.role, PeerGroupRole::Member);
        assert!(found.is_client_only);

        let members = storage
            .list_peer_group_members("grp-client-only", false)
            .await
            .expect("list members");
        assert_eq!(members.len(), 2);
        assert!(!members[0].is_client_only);
        assert!(members[1].is_client_only);
    }
}

//! `v1.6` 共有契約: デスクトップ PC グループ接続（Peer Group）。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{
    AttentionItem, DriverDescriptor, ProviderConnectionView, SessionSummary, WorkspaceRecord,
};

/// ピアスコープ識別子の接頭辞（`peer::<peer_id>::<raw_id>`）。
pub const PEER_ID_PREFIX: &str = "peer::";

/// ピア上の Scratch（ワークスペースなし）セッション指定用センチネル。
pub const PEER_SCRATCH_WORKSPACE_SENTINEL: &str = "__scratch__";

/// ピア ID の最大バイト長。
const MAX_PEER_ID_BYTES: usize = 64;

/// `peer_id` が安全な ASCII 識別子（1〜64 バイト、`[a-zA-Z0-9_-]` のみ）か検証する。
pub fn is_valid_peer_id(peer_id: &str) -> bool {
    !peer_id.is_empty()
        && peer_id.len() <= MAX_PEER_ID_BYTES
        && peer_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// ピア ID とローカル生 ID からピアスコープ ID（`peer::<peer_id>::<raw_id>`）を組み立てる。
pub fn format_peer_scoped_id(peer_id: &str, raw_id: &str) -> String {
    format!("{PEER_ID_PREFIX}{peer_id}::{raw_id}")
}

/// ピアスコープ ID（`peer::<peer_id>::<raw_id>`）を厳格に分解する。
///
/// `peer_id` が不正、`raw_id` が空・空白/制御文字を含む、または `raw_id` が `peer::` で始まる二重接頭辞（リレーループ）は `None` を返す。
pub fn parse_peer_scoped_id(scoped: &str) -> Option<(&str, &str)> {
    let rest = scoped.strip_prefix(PEER_ID_PREFIX)?;
    let (peer_id, raw_id) = rest.split_once("::")?;
    if !is_valid_peer_id(peer_id)
        || raw_id.is_empty()
        || raw_id.starts_with(PEER_ID_PREFIX)
        || raw_id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some((peer_id, raw_id))
}

/// PC グループ接続関連の JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const PEER_GROUP_STATUS: &str = "peer_group.status";
    pub const PEER_GROUP_CREATE: &str = "peer_group.create";
    pub const PEER_GROUP_UPDATE_SETTINGS: &str = "peer_group.update_settings";
    pub const PEER_GROUP_CREATE_INVITE: &str = "peer_group.create_invite";
    pub const PEER_GROUP_JOIN: &str = "peer_group.join";
    pub const PEER_GROUP_LEAVE: &str = "peer_group.leave";
    pub const PEER_GROUP_REVOKE_MEMBER: &str = "peer_group.revoke_member";
    pub const PEER_GROUP_RECONNECT: &str = "peer_group.reconnect";
}

/// PC グループ内の役割。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PeerGroupRole {
    Owner,
    Member,
    Viewer,
}

impl PeerGroupRole {
    /// DB 永続化・シリアライズ用の安定文字列を返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Member => "member",
            Self::Viewer => "viewer",
        }
    }

    /// 安定文字列から役割へ復元する。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "owner" => Some(Self::Owner),
            "member" => Some(Self::Member),
            "viewer" => Some(Self::Viewer),
            _ => None,
        }
    }
}

/// PC グループメンバーの接続状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PeerMemberStatus {
    Online,
    Connecting,
    Offline,
    Revoked,
}

/// 自端末（ローカルピア）の情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LocalPeerInfo {
    pub peer_id: String,
    pub display_name: String,
    #[serde(default)]
    pub detected_lan_urls: Vec<String>,
    pub lan_listener_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lan_listen_port: Option<u16>,
}

/// 所属中の PC グループレコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupRecord {
    pub group_id: String,
    pub name: String,
    pub role: PeerGroupRole,
    pub coordinator_url: String,
    #[serde(default)]
    pub candidate_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub public_url: Option<String>,
    pub lan_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lan_port: Option<u16>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// PC グループメンバーの要約情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerMemberSummary {
    pub peer_id: String,
    pub display_name: String,
    pub role: PeerGroupRole,
    pub is_self: bool,
    pub status: PeerMemberStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_seen_at_ms: Option<u64>,
    pub workspace_count: u32,
    pub session_count: u32,
    #[serde(default)]
    pub drivers: Vec<DriverDescriptor>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub client_only: bool,
}

/// 他 PC から同期されたワークスペースレコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerWorkspaceRecord {
    pub peer_id: String,
    pub peer_name: String,
    pub workspace: WorkspaceRecord,
}

/// 他 PC から同期されたセッション要約レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerSessionRecord {
    pub peer_id: String,
    pub peer_name: String,
    pub session: SessionSummary,
}

/// 他 PC から同期された注意項目レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerAttentionRecord {
    pub peer_id: String,
    pub peer_name: String,
    pub item: AttentionItem,
}

/// `peer_group.status` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupStatusResult {
    pub local_peer: LocalPeerInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub group: Option<PeerGroupRecord>,
    #[serde(default)]
    pub members: Vec<PeerMemberSummary>,
    #[serde(default)]
    pub peer_workspaces: Vec<PeerWorkspaceRecord>,
    #[serde(default)]
    pub peer_sessions: Vec<PeerSessionRecord>,
    #[serde(default)]
    pub peer_attentions: Vec<PeerAttentionRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "Record<string, ProviderConnectionView[]>")]
    pub peer_provider_connections: Option<BTreeMap<String, Vec<ProviderConnectionView>>>,
}

/// `peer_group.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupCreateParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub enable_lan_listener: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lan_port: Option<u16>,
}

/// `peer_group.update_settings` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupUpdateSettingsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_public_url: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub enable_lan_listener: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lan_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clear_lan_port: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub coordinator_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub candidate_urls: Option<Vec<String>>,
}

fn default_invite_granted_role() -> PeerGroupRole {
    PeerGroupRole::Member
}

/// `peer_group.create_invite` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupCreateInviteParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ttl_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub role: Option<PeerGroupRole>,
}

/// `peer_group.create_invite` RPC 結果型（秘密情報保護のため `Debug` はワンタイム資格情報をマスク）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupCreateInviteResult {
    pub invite_code: String,
    pub invite_uri: String,
    pub join_url: String,
    #[serde(default)]
    pub candidate_urls: Vec<String>,
    #[ts(type = "number")]
    pub expires_at_ms: u64,
    pub qr_svg: String,
    #[serde(default = "default_invite_granted_role")]
    pub granted_role: PeerGroupRole,
}

impl fmt::Debug for PeerGroupCreateInviteResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerGroupCreateInviteResult")
            .field("invite_code", &"[redacted]")
            .field("invite_uri", &"[redacted]")
            .field("join_url", &self.join_url)
            .field("candidate_urls", &self.candidate_urls)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("qr_svg", &"[redacted]")
            .field("granted_role", &self.granted_role)
            .finish()
    }
}

/// `peer_group.join` RPC パラメータ型（秘密情報保護のため `Debug` は招待資格情報をマスク）。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupJoinParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub invite_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub coordinator_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub invite_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub display_name: Option<String>,
}

impl fmt::Debug for PeerGroupJoinParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerGroupJoinParams")
            .field(
                "invite_uri",
                &self.invite_uri.as_ref().map(|_| "[redacted]"),
            )
            .field("coordinator_url", &self.coordinator_url)
            .field(
                "invite_code",
                &self.invite_code.as_ref().map(|_| "[redacted]"),
            )
            .field("display_name", &self.display_name)
            .finish()
    }
}

/// `peer_group.revoke_member` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupRevokeMemberParams {
    pub peer_id: String,
}

/// `peer_group.leave` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PeerGroupLeaveResult {
    pub left: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_idの妥当性検証が境界条件を満たす() {
        assert!(is_valid_peer_id("pc-01_Main"));
        assert!(is_valid_peer_id("a"));
        assert!(is_valid_peer_id(&"a".repeat(64)));

        assert!(!is_valid_peer_id(""));
        assert!(!is_valid_peer_id(&"a".repeat(65)));
        assert!(!is_valid_peer_id("peer:colon"));
        assert!(!is_valid_peer_id("peer/slash"));
        assert!(!is_valid_peer_id("peer space"));
        assert!(!is_valid_peer_id("日本語"));
    }

    #[test]
    fn ピアスコープidの生成と厳格パースが動作する() {
        let scoped = format_peer_scoped_id("pc_01", "sess-123");
        assert_eq!(scoped, "peer::pc_01::sess-123");
        assert_eq!(parse_peer_scoped_id(&scoped), Some(("pc_01", "sess-123")));

        // raw_id 側に :: が含まれていても先頭が peer:: でなければ許容される
        assert_eq!(
            parse_peer_scoped_id("peer::pc_01::ns::item"),
            Some(("pc_01", "ns::item"))
        );

        // Scratch センチネルも問題なく扱える
        let scratch = format_peer_scoped_id("pc-2", PEER_SCRATCH_WORKSPACE_SENTINEL);
        assert_eq!(
            parse_peer_scoped_id(&scratch),
            Some(("pc-2", PEER_SCRATCH_WORKSPACE_SENTINEL))
        );
    }

    #[test]
    fn 不正または二重接頭辞のピアスコープidを拒否する() {
        // 接頭辞なし / 欠損
        assert_eq!(parse_peer_scoped_id("sess-123"), None);
        assert_eq!(parse_peer_scoped_id("peer::pc_01"), None);
        assert_eq!(parse_peer_scoped_id("peer::::sess-123"), None);
        assert_eq!(parse_peer_scoped_id("peer::pc_01::"), None);

        // 不正 peer_id
        assert_eq!(parse_peer_scoped_id("peer::pc/01::sess-1"), None);
        assert_eq!(parse_peer_scoped_id("peer::pc 01::sess-1"), None);
        let too_long = format!("peer::{}::sess-1", "x".repeat(65));
        assert_eq!(parse_peer_scoped_id(&too_long), None);

        // 二重接頭辞（リレーループ防止）
        let nested = format_peer_scoped_id("pc_a", &format_peer_scoped_id("pc_b", "sess-1"));
        assert_eq!(parse_peer_scoped_id(&nested), None);

        // 空白・制御文字混入（トリム経由の二重接頭辞すり抜け防止を含む）
        assert_eq!(
            parse_peer_scoped_id("peer::pc_a:: peer::pc_b::sess-1"),
            None
        );
        assert_eq!(parse_peer_scoped_id("peer::pc_a::   "), None);
        assert_eq!(parse_peer_scoped_id("peer::pc_a::sess-1\r\n"), None);
        assert_eq!(parse_peer_scoped_id("peer::pc_a::\0"), None);
        assert_eq!(parse_peer_scoped_id("peer::pc_a::sess 1"), None);
    }

    #[test]
    fn 招待結果と参加パラメータのdebug出力に秘密情報が露出しない() {
        let invite = PeerGroupCreateInviteResult {
            invite_code: "secret-code-999".to_owned(),
            invite_uri: "nexum-group://secret-uri-888".to_owned(),
            join_url: "https://hub.example.ts.net".to_owned(),
            candidate_urls: vec!["https://hub.example.ts.net".to_owned()],
            expires_at_ms: 1_700_000_000_000,
            qr_svg: "<svg>secret-qr-777</svg>".to_owned(),
            granted_role: PeerGroupRole::Viewer,
        };
        let invite_dbg = format!("{invite:?}");
        assert!(!invite_dbg.contains("secret-code-999"));
        assert!(!invite_dbg.contains("secret-uri-888"));
        assert!(!invite_dbg.contains("secret-qr-777"));
        assert!(invite_dbg.contains("[redacted]"));
        assert!(invite_dbg.contains("https://hub.example.ts.net"));

        let join = PeerGroupJoinParams {
            invite_uri: Some("nexum-group://secret-uri-join".to_owned()),
            coordinator_url: Some("https://hub.example.ts.net".to_owned()),
            invite_code: Some("secret-code-join".to_owned()),
            display_name: Some("Laptop".to_owned()),
        };
        let join_dbg = format!("{join:?}");
        assert!(!join_dbg.contains("secret-uri-join"));
        assert!(!join_dbg.contains("secret-code-join"));
        assert!(join_dbg.contains("[redacted]"));
        assert!(join_dbg.contains("Laptop"));
    }

    #[test]
    fn 新規エラーコードとdaemonイベントのjsonラウンドトリップとts型bigint不在を検証する() {
        use crate::{DaemonEvent, ErrorCode, NormalizedAgentEvent};

        for (code, expected) in [
            (ErrorCode::PeerUnavailable, "\"peer_unavailable\""),
            (ErrorCode::PeerInviteInvalid, "\"peer_invite_invalid\""),
        ] {
            let encoded = serde_json::to_string(&code).expect("serialize ErrorCode");
            assert_eq!(encoded, expected);
            let decoded: ErrorCode = serde_json::from_str(&encoded).expect("deserialize ErrorCode");
            assert_eq!(decoded, code);
        }

        let changed = DaemonEvent::PeerGroupChanged {
            local_peer: LocalPeerInfo {
                peer_id: "pc_local".to_owned(),
                display_name: "Local".to_owned(),
                detected_lan_urls: vec![],
                lan_listener_active: false,
                lan_listen_port: None,
            },
            group: None,
            members: vec![],
        };
        let changed_json = serde_json::to_string(&changed).expect("serialize PeerGroupChanged");
        assert!(changed_json.contains("\"type\":\"peer_group_changed\""));
        assert!(!changed_json.contains("\"group\":"));
        let decoded_changed: DaemonEvent =
            serde_json::from_str(&changed_json).expect("deserialize PeerGroupChanged");
        assert_eq!(decoded_changed, changed);

        let agent_ev = DaemonEvent::PeerAgentEvent {
            peer_id: "pc_remote".to_owned(),
            session_id: format_peer_scoped_id("pc_remote", "sess-1"),
            event: NormalizedAgentEvent::TextDelta {
                turn_id: "turn-1".to_owned(),
                delta: "hello".to_owned(),
            },
        };
        let agent_json = serde_json::to_string(&agent_ev).expect("serialize PeerAgentEvent");
        assert!(agent_json.contains("\"type\":\"peer_agent_event\""));
        let decoded_agent: DaemonEvent =
            serde_json::from_str(&agent_json).expect("deserialize PeerAgentEvent");
        assert_eq!(decoded_agent, agent_ev);

        let deleted = DaemonEvent::PeerSessionDeleted {
            peer_id: "pc_remote".to_owned(),
            session_id: format_peer_scoped_id("pc_remote", "sess-1"),
        };
        let deleted_json = serde_json::to_string(&deleted).expect("serialize PeerSessionDeleted");
        let decoded_deleted: DaemonEvent =
            serde_json::from_str(&deleted_json).expect("deserialize PeerSessionDeleted");
        assert_eq!(decoded_deleted, deleted);

        // ts-rs 生成定義に bigint が混入していないこと
        let rendered = crate::render_typescript_definitions();
        assert!(
            !rendered.contains("bigint"),
            "generated TS must not contain bigint"
        );
        assert!(rendered.contains("clear_lan_port?: boolean"));
    }

    #[test]
    fn peer_group型がスネークケースでシリアライズされる() {
        assert_eq!(
            serde_json::to_string(&PeerGroupRole::Owner).expect("serialize"),
            "\"owner\""
        );
        assert_eq!(
            serde_json::to_string(&PeerGroupRole::Viewer).expect("serialize"),
            "\"viewer\""
        );
        assert_eq!(
            serde_json::to_string(&PeerMemberStatus::Connecting).expect("serialize"),
            "\"connecting\""
        );
        assert_eq!(PeerGroupRole::parse("owner"), Some(PeerGroupRole::Owner));
        assert_eq!(PeerGroupRole::parse("member"), Some(PeerGroupRole::Member));
        assert_eq!(PeerGroupRole::parse("viewer"), Some(PeerGroupRole::Viewer));
        assert_eq!(PeerGroupRole::parse("admin"), None);
    }

    #[test]
    fn peer_member_summaryのclient_only既定値とラウンドトリップが互換性を保つ() {
        let legacy_json = r#"{
            "peer_id": "pc-01",
            "display_name": "Desktop",
            "role": "member",
            "is_self": false,
            "status": "online",
            "workspace_count": 1,
            "session_count": 2,
            "drivers": []
        }"#;
        let legacy: PeerMemberSummary =
            serde_json::from_str(legacy_json).expect("decode legacy PeerMemberSummary");
        assert!(!legacy.client_only);
        let reencoded = serde_json::to_string(&legacy).expect("encode legacy PeerMemberSummary");
        assert!(!reencoded.contains("client_only"));

        let client_only_member = PeerMemberSummary {
            client_only: true,
            ..legacy
        };
        let encoded = serde_json::to_string(&client_only_member).expect("encode client_only");
        assert!(encoded.contains("\"client_only\":true"));
        let decoded: PeerMemberSummary =
            serde_json::from_str(&encoded).expect("decode client_only");
        assert!(decoded.client_only);
    }

    #[test]
    fn ピアプロバイダ接続フィールドの有無でjsonラウンドトリップと旧版互換が成立する() {
        use crate::{
            AuthLayer, DaemonEvent, ProviderAuthStatus, ProviderConnectionKind,
            ProviderModelDescriptor, ProviderModelsSource,
        };

        let sample_provider = ProviderConnectionView {
            provider_id: "codex-acp".to_owned(),
            driver_id: "codex-acp".to_owned(),
            kind: ProviderConnectionKind::PlanCli,
            auth_layer: AuthLayer::PlanCli,
            default_display_name: "Codex".to_owned(),
            display_name: "Codex".to_owned(),
            enabled: true,
            usable: true,
            installed: true,
            detected_version: Some("1.0.0".to_owned()),
            latest_version: None,
            update_available: None,
            update_supported: false,
            update_command_label: None,
            models_source: Some(ProviderModelsSource::Live),
            resolved_binary_path: None,
            default_command: Some("codex-acp".to_owned()),
            binary_path_override: None,
            home_dir_env_name: None,
            home_dir_override: None,
            default_home_dir: None,
            usage_access_enabled: true,
            has_api_key: false,
            default_endpoint: None,
            endpoint_override: None,
            auth_status: ProviderAuthStatus::Authenticated {
                plan_label: Some("Pro".to_owned()),
                detail: None,
            },
            login_command_hint: None,
            available_models: vec![ProviderModelDescriptor {
                model_id: "gpt-5.4".to_owned(),
                display_name: "GPT-5.4".to_owned(),
                provider_id: "codex-acp".to_owned(),
                driver_id: "codex-acp".to_owned(),
                supports_reasoning: true,
                context_window_tokens: Some(256_000),
                is_default: true,
                source: "live_probe".to_owned(),
            }],
            default_model_id: Some("gpt-5.4".to_owned()),
            default_reasoning_effort: Some("high".to_owned()),
            checked_at_ms: 1_700_000_000_000,
        };

        let mut map = BTreeMap::new();
        map.insert("pc_remote".to_owned(), vec![sample_provider.clone()]);

        let status = PeerGroupStatusResult {
            local_peer: LocalPeerInfo {
                peer_id: "pc_local".to_owned(),
                display_name: "Local".to_owned(),
                detected_lan_urls: vec![],
                lan_listener_active: false,
                lan_listen_port: None,
            },
            group: None,
            members: vec![],
            peer_workspaces: vec![],
            peer_sessions: vec![],
            peer_attentions: vec![],
            peer_provider_connections: Some(map),
        };
        let status_json = serde_json::to_string(&status).expect("serialize PeerGroupStatusResult");
        assert!(status_json.contains("\"peer_provider_connections\""));
        let decoded_status: PeerGroupStatusResult =
            serde_json::from_str(&status_json).expect("deserialize PeerGroupStatusResult");
        assert_eq!(decoded_status, status);

        // 旧版 JSON（peer_provider_connections 欠落）をデシリアライズできること
        let legacy_status_json = r#"{"local_peer":{"peer_id":"pc_local","display_name":"Local","lan_listener_active":false}}"#;
        let legacy_status: PeerGroupStatusResult = serde_json::from_str(legacy_status_json)
            .expect("deserialize legacy PeerGroupStatusResult");
        assert_eq!(legacy_status.peer_provider_connections, None);
        let reencoded = serde_json::to_string(&legacy_status).expect("re-serialize legacy status");
        assert!(!reencoded.contains("peer_provider_connections"));

        // PeerSnapshotSynced（provider_connections あり / なし）
        let synced = DaemonEvent::PeerSnapshotSynced {
            peer_id: "pc_remote".to_owned(),
            peer_name: "Remote".to_owned(),
            workspaces: vec![],
            sessions: vec![],
            drivers: vec![],
            attentions: vec![],
            provider_connections: Some(vec![sample_provider]),
        };
        let synced_json = serde_json::to_string(&synced).expect("serialize PeerSnapshotSynced");
        assert!(synced_json.contains("\"provider_connections\""));
        let decoded_synced: DaemonEvent =
            serde_json::from_str(&synced_json).expect("deserialize PeerSnapshotSynced");
        assert_eq!(decoded_synced, synced);

        let legacy_synced_json =
            r#"{"type":"peer_snapshot_synced","peer_id":"pc_remote","peer_name":"Remote"}"#;
        let legacy_synced: DaemonEvent = serde_json::from_str(legacy_synced_json)
            .expect("deserialize legacy PeerSnapshotSynced");
        match legacy_synced {
            DaemonEvent::PeerSnapshotSynced {
                provider_connections,
                ..
            } => assert_eq!(provider_connections, None),
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}

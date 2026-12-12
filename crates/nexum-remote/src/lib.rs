//! Nexum SSH/SFTP・クラウドトランスポート層 (`nexum-remote`)。
//!
//! `russh 0.66.1` (`ring` バックエンド) と `russh-sftp 4.0.0` を用いた
//! 統一トランスポートパイプライン、フォーク境界 #2 クラウドプリセット、
//! ホスト鍵検証、ローカル Loopback ポートフォワード、およびフェンシング強制ゲートを提供する。

pub mod forward;
pub mod host_key;
pub mod manager;
pub mod presets;
pub mod sftp;
pub mod transport;

pub use host_key::{
    constant_time_eq, format_known_hosts_host, known_hosts_file_path,
    public_key_sha256_fingerprint, verify_server_host_key,
};
pub use manager::{FencedRemoteManager, RemoteManagerConfig};
pub use nexum_contracts::{LeaseToken, RemoteTargetRecord, RemoteTransportKind};
pub use presets::{
    CloudPresetRegistry, RawCloudPreset, RawCloudPresetProfile, ResolvedCommandSpec,
    build_profile_command_spec, is_binary_available, validate_cloud_param,
    validate_proxy_command_argv,
};
pub use sftp::{MAX_SFTP_RPC_BYTES, validate_sftp_path};
pub use transport::{
    AsyncTransportStream, BoxedTransportStream, ChildKillHandle, ChildStdioStream, CommandOverride,
    EstablishedSshConnection, InMemoryTargetResolver, TargetResolver,
};

//! フェンシング強制ゲート付きリモート接続マネージャ (`FencedRemoteManager`)。
//!
//! 以下の 3 境界トレイトをすべて実装し、Wave 3 で `nexumd` / `nexum-harness` / `nexum-db-inspector` へ結線される:
//! - `nexum_core::lease::LeaseFenceObserver`
//! - `nexum_core::lease::FencedTunnelProvider`
//! - `nexum_core::lease::RemoteTargetExecPort`

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as SyncMutex, RwLock};
use std::time::{Duration, Instant};

use nexum_contracts::{
    CloudPresetListResult, ErrorCode, LeaseKey, LeaseToken, RemoteExecParams, RemoteExecResult,
    RemoteTargetRecord, RemoteTargetTestResult, RemoteTransportKind, SftpEntry, SftpListDirParams,
    SftpListDirResult, SftpMkdirParams, SftpMutationResult, SftpReadFileParams, SftpReadFileResult,
    SftpRemoveParams, SftpRenameParams, SftpStatParams, SftpWriteFileParams, SftpWriteFileResult,
};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::lease::{
    FencedTunnelProvider, LeaseFenceObserver, LeaseFenceVerifier, LoopbackForwardHandle,
    RemoteExecOutput, RemoteTargetExecPort,
};
use nexum_core::secrets::SecretStore;
use russh::ChannelMsg;
use russh_sftp::client::SftpSession;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::forward::spawn_loopback_forward;
use crate::host_key::known_hosts_file_path;
use crate::presets::CloudPresetRegistry;
use crate::sftp::{
    sftp_list_dir, sftp_mkdir, sftp_read_file, sftp_remove, sftp_rename, sftp_stat, sftp_write_file,
};
use crate::transport::{
    CommandOverride, EstablishedSshConnection, MAX_EXEC_OUTPUT_BYTES, TargetResolver,
    TransportContext, connect_ssh_target, exec_aws_ssm_shell, shell_single_quote,
};

/// 既定の SSH 接続タイムアウト。
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// 失効台帳 (`invalidated_leases`) の最大保持件数（メモリ無制限増加防止）。
const MAX_INVALIDATED_LEASES: usize = 1024;

/// `(target_id, os_user, scope, lease_id, lease_epoch)` 5 つ組のフェンシングスロットキー。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LeaseSlotKey {
    target_id: String,
    os_user: String,
    scope: String,
    lease_id: String,
    lease_epoch: u64,
}

/// アクティブリースに紐づく接続・SFTP・子プロセス PID・キャンセル管理スロット。
struct ActiveLeaseSlot {
    cancel: CancellationToken,
    state: AsyncMutex<SlotInner>,
    active_child_pids: Arc<SyncMutex<Vec<u32>>>,
}

#[derive(Default)]
struct SlotInner {
    ssh_conn: Option<Arc<EstablishedSshConnection>>,
    sftp_session: Option<Arc<SftpSession>>,
}

/// `slots` と失効台帳 `invalidated_leases` を同一ロック配下で管理するレジストリ。
#[derive(Default)]
struct SlotRegistry {
    slots: HashMap<LeaseSlotKey, Arc<ActiveLeaseSlot>>,
    /// `lease_id -> (max_invalidated_epoch, last_updated_seq)`。
    invalidated_leases: HashMap<String, (u64, u64)>,
    invalidation_seq: u64,
}

impl SlotRegistry {
    fn record_invalidation(&mut self, lease_id: &str, invalidated_epoch: u64) {
        self.invalidation_seq = self.invalidation_seq.saturating_add(1);
        let seq = self.invalidation_seq;

        if let Some(entry) = self.invalidated_leases.get_mut(lease_id) {
            entry.0 = entry.0.max(invalidated_epoch);
            entry.1 = seq;
            return;
        }

        if self.invalidated_leases.len() >= MAX_INVALIDATED_LEASES
            && let Some(oldest_key) = self
                .invalidated_leases
                .iter()
                .min_by_key(|(_, (_, s))| *s)
                .map(|(k, _)| k.clone())
        {
            self.invalidated_leases.remove(&oldest_key);
        }

        self.invalidated_leases
            .insert(lease_id.to_owned(), (invalidated_epoch, seq));
    }

    fn is_invalidated(&self, lease_id: &str, lease_epoch: u64) -> bool {
        self.invalidated_leases
            .get(lease_id)
            .is_some_and(|&(max_epoch, _)| lease_epoch <= max_epoch)
    }

    fn remove_slot_if_same(&mut self, key: &LeaseSlotKey, slot: &Arc<ActiveLeaseSlot>) {
        if self
            .slots
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            self.slots.remove(key);
        }
    }
}

/// `FencedRemoteManager` の構成オプション。
#[derive(Clone)]
pub struct RemoteManagerConfig {
    /// `known_hosts` を保存するデータディレクトリ。
    pub data_dir: PathBuf,
    /// SSH 接続・ハンドシェイクタイムアウト。
    pub connect_timeout: Duration,
    /// クラウド接続プリセットレジストリ（フォーク境界 #2）。
    pub presets: CloudPresetRegistry,
    /// テスト・カスタム環境向けのコマンド差し替えマップ（キー: バイナリ名または `"*"`）。
    pub command_overrides: HashMap<String, CommandOverride>,
}

impl RemoteManagerConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            presets: CloudPresetRegistry::builtin(),
            command_overrides: HashMap::new(),
        }
    }

    /// 特定バイナリ名（例: `"gcloud"`, `"aws"`, `"ssh"`）の起動先を上書きする。
    pub fn with_command_override(
        mut self,
        program_key: impl Into<String>,
        override_cfg: CommandOverride,
    ) -> Self {
        self.command_overrides
            .insert(program_key.into(), override_cfg);
        self
    }
}

/// フェンシング強制ゲートを備えた SSH/SFTP/ポートフォワード統合マネージャ。
pub struct FencedRemoteManager {
    known_hosts_path: PathBuf,
    connect_timeout: Duration,
    presets: RwLock<CloudPresetRegistry>,
    command_overrides: RwLock<HashMap<String, CommandOverride>>,
    fence_verifier: Arc<dyn LeaseFenceVerifier>,
    targets: Arc<dyn TargetResolver>,
    secrets: Arc<dyn SecretStore>,
    registry: RwLock<SlotRegistry>,
}

impl FencedRemoteManager {
    /// 新しい `FencedRemoteManager` を構築する。
    pub fn new(
        config: RemoteManagerConfig,
        fence_verifier: Arc<dyn LeaseFenceVerifier>,
        targets: Arc<dyn TargetResolver>,
        secrets: Arc<dyn SecretStore>,
    ) -> Self {
        let known_hosts_path = known_hosts_file_path(&config.data_dir);
        Self {
            known_hosts_path,
            connect_timeout: config.connect_timeout,
            presets: RwLock::new(config.presets),
            command_overrides: RwLock::new(config.command_overrides),
            fence_verifier,
            targets,
            secrets,
            registry: RwLock::new(SlotRegistry::default()),
        }
    }

    /// 実行時にコマンド上書き設定を追加する（テスト用）。
    pub fn set_command_override(
        &self,
        program_key: impl Into<String>,
        override_cfg: CommandOverride,
    ) {
        let mut guard = self
            .command_overrides
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(program_key.into(), override_cfg);
    }

    /// クラウド接続プリセット一覧とバイナリ利用可否を返す (`remote.preset.list`)。
    pub fn list_cloud_presets(&self) -> CloudPresetListResult {
        let presets = self.presets.read().unwrap_or_else(|e| e.into_inner());
        CloudPresetListResult {
            presets: presets.list_descriptors(),
        }
    }

    /// プリセットレジストリへカスタムプリセットを追加する（フォーク境界 #3 向け）。
    pub fn register_cloud_preset(&self, preset: crate::presets::RawCloudPreset) {
        let mut presets = self.presets.write().unwrap_or_else(|e| e.into_inner());
        presets.register_preset(preset);
    }

    /// リース取得前のターゲット疎通確認・サーバーホスト鍵指紋取得を実行する (`remote.target.test`)。
    ///
    /// 短命接続を張り、指紋を取得した直後に即座に切断する。
    pub async fn test_connection(
        &self,
        target: &RemoteTargetRecord,
        os_user_override: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> RemoteTargetTestResult {
        let start = Instant::now();
        let os_user = os_user_override.unwrap_or(&target.default_os_user);
        let timeout = timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.connect_timeout);

        if target.transport == RemoteTransportKind::AwsSsmShell {
            let presets = self
                .presets
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let Some((preset, _)) =
                presets.find_profile(target.cloud_preset_id.as_deref(), target.transport)
            else {
                return RemoteTargetTestResult {
                    reachable: false,
                    server_fingerprint_sha256: None,
                    latency_ms: start.elapsed().as_millis() as u64,
                    message: Some(format!(
                        "cloud preset profile not found for transport={:?}, id={:?}",
                        target.transport, target.cloud_preset_id
                    )),
                };
            };
            return match presets.build_command_spec(
                target.cloud_preset_id.as_deref(),
                target.transport,
                &target.cloud_params,
                None,
            ) {
                Ok(spec) => {
                    let mut missing: Vec<String> = preset
                        .required_binaries
                        .iter()
                        .filter(|bin| !crate::presets::is_binary_available(bin))
                        .cloned()
                        .collect();
                    if !preset.required_binaries.iter().any(|b| b == &spec.program)
                        && !crate::presets::is_binary_available(&spec.program)
                    {
                        missing.push(spec.program.clone());
                    }
                    let available = missing.is_empty();
                    RemoteTargetTestResult {
                        reachable: available,
                        server_fingerprint_sha256: None,
                        latency_ms: start.elapsed().as_millis() as u64,
                        message: if available {
                            Some("aws-ssm-shell command configuration valid".to_owned())
                        } else {
                            Some(format!(
                                "required binaries not found in PATH: {}",
                                missing.join(", ")
                            ))
                        },
                    }
                }
                Err(err) => RemoteTargetTestResult {
                    reachable: false,
                    server_fingerprint_sha256: None,
                    latency_ms: start.elapsed().as_millis() as u64,
                    message: Some(err.to_string()),
                },
            };
        }

        let presets = self
            .presets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let overrides = self
            .command_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let ctx = TransportContext {
            known_hosts_path: &self.known_hosts_path,
            presets: &presets,
            secrets: &self.secrets,
            targets: &self.targets,
            command_overrides: &overrides,
            connect_timeout: timeout,
        };

        match connect_ssh_target(&ctx, target, os_user).await {
            Ok(conn) => {
                let fp = conn.server_fingerprint_sha256.clone();
                conn.disconnect_all().await;
                RemoteTargetTestResult {
                    reachable: true,
                    server_fingerprint_sha256: fp,
                    latency_ms: start.elapsed().as_millis() as u64,
                    message: Some("SSH connection and authentication succeeded".to_owned()),
                }
            }
            Err(err) => RemoteTargetTestResult {
                reachable: false,
                server_fingerprint_sha256: None,
                latency_ms: start.elapsed().as_millis() as u64,
                message: Some(err.to_string()),
            },
        }
    }

    /// `remote.exec` RPC 向けエントリポイント。
    pub async fn exec(&self, params: &RemoteExecParams) -> Result<RemoteExecResult, DriverError> {
        let out = self
            .exec_fenced_impl(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
                &params.command,
                params.working_dir.as_deref(),
                params.timeout_ms,
            )
            .await?;
        Ok(RemoteExecResult {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            duration_ms: out.duration_ms,
            truncated: out.truncated,
        })
    }

    /// `sftp.list_dir` RPC 実装（入口フェンシング検証 + 実行中即時中断）。
    pub async fn sftp_list_dir(
        &self,
        params: &SftpListDirParams,
    ) -> Result<SftpListDirResult, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(&slot.cancel, sftp_list_dir(&sftp, &params.path)).await
    }

    /// `sftp.stat` RPC 実装（入口フェンシング検証 + 実行中即時中断）。
    pub async fn sftp_stat(&self, params: &SftpStatParams) -> Result<SftpEntry, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(&slot.cancel, sftp_stat(&sftp, &params.path)).await
    }

    /// `sftp.read_file` RPC 実装（入口フェンシング検証 + 4 MiB 上限 + 実行中即時中断）。
    pub async fn sftp_read_file(
        &self,
        params: &SftpReadFileParams,
    ) -> Result<SftpReadFileResult, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(
            &slot.cancel,
            sftp_read_file(&sftp, &params.path, params.offset, params.max_bytes),
        )
        .await
    }

    /// `sftp.write_file` RPC 実装（入口フェンシング検証 + 4 MiB 上限 + 実行中即時中断）。
    pub async fn sftp_write_file(
        &self,
        params: &SftpWriteFileParams,
    ) -> Result<SftpWriteFileResult, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(
            &slot.cancel,
            sftp_write_file(
                &sftp,
                &params.path,
                &params.content_base64,
                params.create_parents,
                params.atomic,
            ),
        )
        .await
    }

    /// `sftp.mkdir` RPC 実装（入口フェンシング検証 + 実行中即時中断）。
    pub async fn sftp_mkdir(
        &self,
        params: &SftpMkdirParams,
    ) -> Result<SftpMutationResult, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(
            &slot.cancel,
            sftp_mkdir(&sftp, &params.path, params.recursive),
        )
        .await
    }

    /// `sftp.remove` RPC 実装（入口フェンシング検証 + 実行中即時中断）。
    pub async fn sftp_remove(
        &self,
        params: &SftpRemoveParams,
    ) -> Result<SftpMutationResult, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(
            &slot.cancel,
            sftp_remove(&sftp, &params.path, params.recursive),
        )
        .await
    }

    /// `sftp.rename` RPC 実装（入口フェンシング検証 + 実行中即時中断）。
    pub async fn sftp_rename(
        &self,
        params: &SftpRenameParams,
    ) -> Result<SftpMutationResult, DriverError> {
        let (slot, sftp) = self
            .prepare_fenced_sftp(
                &params.target_id,
                &params.os_user,
                &params.scope,
                &params.lease_token,
            )
            .await?;
        run_cancellable(
            &slot.cancel,
            sftp_rename(&sftp, &params.from_path, &params.to_path),
        )
        .await
    }

    /// デーモン終了時等に全アクティブ接続・フォワード・トンネル子プロセスをグレースフル切断する。
    pub async fn shutdown_all(&self) {
        let drained: Vec<Arc<ActiveLeaseSlot>> = {
            let mut guard = self.registry.write().unwrap_or_else(|e| e.into_inner());
            guard.slots.drain().map(|(_, v)| v).collect()
        };
        for slot in drained {
            teardown_slot(&slot).await;
        }
    }

    /// アクティブなスロットに紐づくトンネル子プロセスの PID 一覧を返す（テスト検証用）。
    pub async fn active_tunnel_pids(&self, token: &LeaseToken) -> Vec<u32> {
        let matching_slots: Vec<Arc<ActiveLeaseSlot>> = {
            let guard = self.registry.read().unwrap_or_else(|e| e.into_inner());
            guard
                .slots
                .iter()
                .filter(|(k, _)| k.lease_id == token.lease_id && k.lease_epoch == token.lease_epoch)
                .map(|(_, v)| Arc::clone(v))
                .collect()
        };

        let mut pids = Vec::new();
        for slot in matching_slots {
            let inner = slot.state.lock().await;
            if let Some(conn) = &inner.ssh_conn {
                for k in &conn.child_killers {
                    if let Some(pid) = k.pid() {
                        pids.push(pid);
                    }
                }
            }
            drop(inner);

            let child_pids = slot
                .active_child_pids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pids.extend(child_pids.iter().copied());
        }
        pids
    }

    // -----------------------------------------------------------------------
    // 内部ヘルパー
    // -----------------------------------------------------------------------

    async fn verify_fence_entry(
        &self,
        target_id: &str,
        os_user: &str,
        scope: &str,
        token: &LeaseToken,
    ) -> Result<(), DriverError> {
        let key = LeaseKey {
            target_id: target_id.to_owned(),
            os_user: os_user.to_owned(),
            scope: scope.to_owned(),
        };
        self.fence_verifier.verify_fence(&key, token).await
    }

    async fn resolve_target(&self, target_id: &str) -> Result<RemoteTargetRecord, DriverError> {
        self.targets
            .get_target(target_id)
            .await?
            .ok_or_else(|| DriverError::Coded {
                code: ErrorCode::NotFound,
                message: format!("remote target '{target_id}' not found"),
            })
    }

    fn get_or_create_slot(
        &self,
        target_id: &str,
        os_user: &str,
        scope: &str,
        token: &LeaseToken,
    ) -> Result<(LeaseSlotKey, Arc<ActiveLeaseSlot>), DriverError> {
        let key = LeaseSlotKey {
            target_id: target_id.to_owned(),
            os_user: os_user.to_owned(),
            scope: scope.to_owned(),
            lease_id: token.lease_id.clone(),
            lease_epoch: token.lease_epoch,
        };
        let mut guard = self.registry.write().unwrap_or_else(|e| e.into_inner());
        if guard.is_invalidated(&token.lease_id, token.lease_epoch) {
            return Err(fence_invalidated_error());
        }
        let slot = guard
            .slots
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(ActiveLeaseSlot {
                    cancel: CancellationToken::new(),
                    state: AsyncMutex::new(SlotInner::default()),
                    active_child_pids: Arc::new(SyncMutex::new(Vec::new())),
                })
            })
            .clone();
        if slot.cancel.is_cancelled() {
            return Err(fence_invalidated_error());
        }
        Ok((key, slot))
    }

    /// スロット登録後にフェンシングを再検証し、登録前失効レース（TOCTOU）を防ぐ。
    async fn acquire_verified_slot(
        &self,
        target_id: &str,
        os_user: &str,
        scope: &str,
        token: &LeaseToken,
    ) -> Result<(LeaseSlotKey, Arc<ActiveLeaseSlot>), DriverError> {
        let (key, slot) = self.get_or_create_slot(target_id, os_user, scope, token)?;
        if self
            .verify_fence_entry(target_id, os_user, scope, token)
            .await
            .is_err()
            || slot.cancel.is_cancelled()
        {
            {
                let mut guard = self.registry.write().unwrap_or_else(|e| e.into_inner());
                guard.remove_slot_if_same(&key, &slot);
            }
            teardown_slot(&slot).await;
            return Err(fence_invalidated_error());
        }
        Ok((key, slot))
    }

    async fn ensure_ssh_connection(
        &self,
        key: &LeaseSlotKey,
        slot: &Arc<ActiveLeaseSlot>,
        target: &RemoteTargetRecord,
        os_user: &str,
        scope: &str,
        token: &LeaseToken,
    ) -> Result<Arc<EstablishedSshConnection>, DriverError> {
        if slot.cancel.is_cancelled() {
            return Err(fence_invalidated_error());
        }

        let mut inner = slot.state.lock().await;
        if slot.cancel.is_cancelled() {
            return Err(fence_invalidated_error());
        }
        if let Some(existing) = &inner.ssh_conn
            && !existing.handle.is_closed()
        {
            return Ok(Arc::clone(existing));
        }

        let presets = self
            .presets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let overrides = self
            .command_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let ctx = TransportContext {
            known_hosts_path: &self.known_hosts_path,
            presets: &presets,
            secrets: &self.secrets,
            targets: &self.targets,
            command_overrides: &overrides,
            connect_timeout: self.connect_timeout,
        };

        let conn = tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => {
                return Err(fence_invalidated_error());
            }
            res = connect_ssh_target(&ctx, target, os_user) => res?,
        };

        // 新規 SSH 接続確立直後にフェンシングを再検証し、失効していればスロット撤去＋即切断する
        let post_verify = self
            .verify_fence_entry(&key.target_id, os_user, scope, token)
            .await;
        if slot.cancel.is_cancelled() || post_verify.is_err() {
            {
                let mut guard = self.registry.write().unwrap_or_else(|e| e.into_inner());
                guard.remove_slot_if_same(key, slot);
            }
            slot.cancel.cancel();
            conn.disconnect_all().await;
            return Err(fence_invalidated_error());
        }

        let conn = Arc::new(conn);
        inner.ssh_conn = Some(Arc::clone(&conn));
        inner.sftp_session = None;
        Ok(conn)
    }

    async fn prepare_fenced_sftp(
        &self,
        target_id: &str,
        os_user: &str,
        scope: &str,
        token: &LeaseToken,
    ) -> Result<(Arc<ActiveLeaseSlot>, Arc<SftpSession>), DriverError> {
        // 入口フェンス検証（通信前に必ず実行）
        self.verify_fence_entry(target_id, os_user, scope, token)
            .await?;

        let target = self.resolve_target(target_id).await?;
        if target.transport == RemoteTransportKind::AwsSsmShell {
            return Err(DriverError::Coded {
                code: ErrorCode::UnsupportedTarget,
                message: "SFTP is not supported on aws_ssm_shell transport".to_owned(),
            });
        }

        let (key, slot) = self
            .acquire_verified_slot(target_id, os_user, scope, token)
            .await?;
        let conn = self
            .ensure_ssh_connection(&key, &slot, &target, os_user, scope, token)
            .await?;

        let mut inner = slot.state.lock().await;
        if slot.cancel.is_cancelled() {
            return Err(fence_invalidated_error());
        }
        if let Some(existing) = &inner.sftp_session {
            return Ok((Arc::clone(&slot), Arc::clone(existing)));
        }

        let channel = tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => return Err(fence_invalidated_error()),
            res = conn.handle.channel_open_session() => {
                res.map_err(|err| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!("failed to open SFTP session channel: {err}"),
                })?
            }
        };

        tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => {
                let _ = channel.close().await;
                return Err(fence_invalidated_error());
            }
            res = channel.request_subsystem(true, "sftp") => {
                res.map_err(|err| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!("failed to start SFTP subsystem: {err}"),
                })?;
            }
        }

        let sftp = tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => {
                return Err(fence_invalidated_error());
            }
            res = SftpSession::new(channel.into_stream()) => {
                res.map_err(|err| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!("failed to initialize SFTP session: {err}"),
                })?
            }
        };

        if slot.cancel.is_cancelled() {
            let _ = sftp.close().await;
            return Err(fence_invalidated_error());
        }

        let sftp = Arc::new(sftp);
        inner.sftp_session = Some(Arc::clone(&sftp));
        Ok((Arc::clone(&slot), sftp))
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_fenced_impl(
        &self,
        target_id: &str,
        os_user: &str,
        scope: &str,
        token: &LeaseToken,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<RemoteExecOutput, DriverError> {
        // 入口フェンス検証（通信前に必ず実行）
        self.verify_fence_entry(target_id, os_user, scope, token)
            .await?;

        let target = self.resolve_target(target_id).await?;
        let (key, slot) = self
            .acquire_verified_slot(target_id, os_user, scope, token)
            .await?;

        if target.transport == RemoteTransportKind::AwsSsmShell {
            let presets = self
                .presets
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let overrides = self
                .command_overrides
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            return exec_aws_ssm_shell(
                &presets,
                &overrides,
                &target,
                command,
                working_dir,
                timeout_ms,
                slot.cancel.clone(),
                Some(Arc::clone(&slot.active_child_pids)),
            )
            .await;
        }

        let conn = self
            .ensure_ssh_connection(&key, &slot, &target, os_user, scope, token)
            .await?;
        let start = Instant::now();

        let mut channel = tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => return Err(fence_invalidated_error()),
            res = conn.handle.channel_open_session() => {
                res.map_err(|err| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!("failed to open SSH exec channel: {err}"),
                })?
            }
        };

        let full_command = if let Some(dir) = working_dir {
            format!("cd {} && {}", shell_single_quote(dir), command)
        } else {
            command.to_owned()
        };

        tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => {
                let _ = channel.close().await;
                return Err(fence_invalidated_error());
            }
            res = channel.exec(true, full_command.as_bytes()) => {
                res.map_err(|err| DriverError::Coded {
                    code: ErrorCode::RemoteConnectionFailed,
                    message: format!("failed to send SSH exec request: {err}"),
                })?;
            }
        }

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut truncated = false;
        let mut exit_code: Option<i32> = None;

        let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

        loop {
            let next_msg = if let Some(dl) = deadline {
                tokio::select! {
                    biased;
                    _ = slot.cancel.cancelled() => {
                        let _ = channel.close().await;
                        return Err(fence_invalidated_error());
                    }
                    _ = tokio::time::sleep_until(dl) => {
                        let _ = channel.close().await;
                        return Err(DriverError::Coded {
                            code: ErrorCode::RemoteConnectionFailed,
                            message: format!(
                                "remote command timed out after {} ms",
                                timeout_ms.unwrap_or_default()
                            ),
                        });
                    }
                    msg = channel.wait() => msg,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = slot.cancel.cancelled() => {
                        let _ = channel.close().await;
                        return Err(fence_invalidated_error());
                    }
                    msg = channel.wait() => msg,
                }
            };

            match next_msg {
                Some(ChannelMsg::Data { data }) => {
                    append_capped(&mut stdout, &data, &mut truncated);
                }
                Some(ChannelMsg::ExtendedData { data, ext }) => {
                    if ext == 1 {
                        append_capped(&mut stderr, &data, &mut truncated);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status as i32);
                }
                Some(ChannelMsg::Close) | None => {
                    break;
                }
                Some(_) => {}
            }
        }

        // 切断直前にキャンセルされていた場合はフェンシング拒否を優先返却
        if slot.cancel.is_cancelled() {
            return Err(fence_invalidated_error());
        }

        Ok(RemoteExecOutput {
            exit_code: exit_code.unwrap_or(0),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            duration_ms: start.elapsed().as_millis() as u64,
            truncated,
        })
    }
}

impl LeaseFenceObserver for FencedRemoteManager {
    fn on_fence_invalidated<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        lease_id: &'a str,
        invalidated_epoch: u64,
        new_floor_epoch: u64,
    ) -> BoxFuture<'a, ()> {
        let target_id = target_id.to_owned();
        let os_user = os_user.to_owned();
        let lease_id = lease_id.to_owned();

        Box::pin(async move {
            let invalidated_slots: Vec<Arc<ActiveLeaseSlot>> = {
                let mut guard = self.registry.write().unwrap_or_else(|e| e.into_inner());
                // 同一ロック内で失効台帳を更新し、登録前失効レース（TOCTOU）を防止する
                guard.record_invalidation(&lease_id, invalidated_epoch);

                // (target_id, os_user, lease_id) 一致かつ lease_epoch <= invalidated_epoch のみ対象。
                // 別 lease_id の並列サブスコープは一切巻き添え切断しない。
                let keys_to_remove: Vec<LeaseSlotKey> = guard
                    .slots
                    .keys()
                    .filter(|k| {
                        k.target_id == target_id
                            && k.os_user == os_user
                            && k.lease_id == lease_id
                            && k.lease_epoch <= invalidated_epoch
                    })
                    .cloned()
                    .collect();

                keys_to_remove
                    .into_iter()
                    .filter_map(|k| guard.slots.remove(&k))
                    .collect()
            };

            // まず全対象スロットの CancellationToken を同期発火し、進行中 I/O とフォワードを即時中断
            if !invalidated_slots.is_empty() {
                tracing::debug!(
                    target_id = %target_id,
                    os_user = %os_user,
                    lease_id = %lease_id,
                    invalidated_epoch,
                    new_floor_epoch,
                    slot_count = invalidated_slots.len(),
                    "invalidating active remote lease slots"
                );
            }
            for slot in &invalidated_slots {
                slot.cancel.cancel();
            }

            // 続いて SFTP・SSH セッション・トンネル子プロセスを連鎖終了
            for slot in &invalidated_slots {
                teardown_slot(slot).await;
            }
        })
    }
}

impl FencedTunnelProvider for FencedRemoteManager {
    fn open_loopback_forward<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        scope: &'a str,
        token: &'a LeaseToken,
        remote_host: &'a str,
        remote_port: u16,
    ) -> BoxFuture<'a, Result<LoopbackForwardHandle, DriverError>> {
        let target_id = target_id.to_owned();
        let os_user = os_user.to_owned();
        let scope = scope.to_owned();
        let token = token.clone();
        let remote_host = remote_host.to_owned();

        Box::pin(async move {
            self.verify_fence_entry(&target_id, &os_user, &scope, &token)
                .await?;
            let target = self.resolve_target(&target_id).await?;
            if target.transport == RemoteTransportKind::AwsSsmShell {
                return Err(DriverError::Coded {
                    code: ErrorCode::UnsupportedTarget,
                    message: "port forwarding is not supported on aws_ssm_shell transport"
                        .to_owned(),
                });
            }

            let (key, slot) = self
                .acquire_verified_slot(&target_id, &os_user, &scope, &token)
                .await?;
            let conn = self
                .ensure_ssh_connection(&key, &slot, &target, &os_user, &scope, &token)
                .await?;

            spawn_loopback_forward(
                Arc::clone(&conn.handle),
                remote_host,
                remote_port,
                slot.cancel.clone(),
            )
            .await
        })
    }
}

impl RemoteTargetExecPort for FencedRemoteManager {
    fn exec_fenced<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        scope: &'a str,
        token: &'a LeaseToken,
        command: &'a str,
        working_dir: Option<&'a str>,
        timeout_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, DriverError>> {
        let target_id = target_id.to_owned();
        let os_user = os_user.to_owned();
        let scope = scope.to_owned();
        let token = token.clone();
        let command = command.to_owned();
        let working_dir = working_dir.map(ToOwned::to_owned);

        Box::pin(async move {
            self.exec_fenced_impl(
                &target_id,
                &os_user,
                &scope,
                &token,
                &command,
                working_dir.as_deref(),
                timeout_ms,
            )
            .await
        })
    }
}

async fn teardown_slot(slot: &ActiveLeaseSlot) {
    slot.cancel.cancel();

    let (sftp_opt, conn_opt) = {
        let mut inner = slot.state.lock().await;
        (inner.sftp_session.take(), inner.ssh_conn.take())
    };

    if let Some(sftp) = sftp_opt {
        let _ = sftp.close().await;
    }
    if let Some(conn) = conn_opt {
        conn.disconnect_all().await;
    }
}

async fn run_cancellable<T, F>(cancel: &CancellationToken, fut: F) -> Result<T, DriverError>
where
    F: std::future::Future<Output = Result<T, DriverError>>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(fence_invalidated_error()),
        res = fut => res,
    }
}

fn fence_invalidated_error() -> DriverError {
    DriverError::Coded {
        code: ErrorCode::LeaseFencingRejected,
        message: "remote operation aborted: lease fence invalidated".to_owned(),
    }
}

fn append_capped(dst: &mut Vec<u8>, src: &[u8], truncated: &mut bool) {
    let remaining = MAX_EXEC_OUTPUT_BYTES.saturating_sub(dst.len());
    if remaining > 0 {
        dst.extend_from_slice(&src[..src.len().min(remaining)]);
    }
    if src.len() > remaining {
        *truncated = true;
    }
}

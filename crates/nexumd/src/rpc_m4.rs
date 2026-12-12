//! M4 JSON-RPC 2.0 ハンドラ群（`remote.*` / `lease.*` / `sftp.*` / `db.*` 全 27 メソッド、
//! `AttentionKind::LeaseConflict`・SQL 承認ゲート解決、および Canvas `WorkflowLeaseBadge` 投影）。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use nexum_contracts::{
    AttentionDecision, AttentionItem, AttentionKind, AttentionOption, AttentionOptionTone,
    AttentionStatus, DaemonEvent, DbClassifySqlParams, DbEngineKind, DbInspectSchemaParams,
    DbProfileCreateParams, DbProfileDeleteParams, DbProfileDeleteResult, DbProfileListParams,
    DbProfileListResult, DbProfileRecord, DbQueryParams, ErrorCode, LeaseAcquireParams,
    LeaseAcquireResult, LeaseConflictPolicy, LeaseHeartbeatParams, LeaseListParams,
    LeaseListResult, LeaseQueueParams, LeaseRecord, LeaseReleaseParams, LeaseRevokeParams,
    LeaseRevokeResult, LeaseState, LeaseToken, RemoteAuditAction, RemoteAuditListParams,
    RemoteAuditListResult, RemoteAuditOutcome, RemoteAuthConfig, RemoteExecParams,
    RemotePresetListParams, RemoteTargetCreateParams, RemoteTargetDeleteParams,
    RemoteTargetDeleteResult, RemoteTargetListParams, RemoteTargetListResult, RemoteTargetRecord,
    RemoteTargetTestParams, RemoteTargetUpdateParams, SftpListDirParams, SftpMkdirParams,
    SftpReadFileParams, SftpRemoveParams, SftpRenameParams, SftpStatParams, SftpWriteFileParams,
    WorkflowLeaseBadge, WorkflowNodeTone, rpc_methods,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::secrets::SecretString;
use nexum_db_inspector::classify_sql;
use nexum_lease::{LeaseAcquireRequest, LeaseError, LeaseListFilter, scopes_conflict};
use serde_json::{Value, json};

use crate::AppState;
use crate::m4::{
    db_profile_password_keyring_ref, ensure_attention_session_id, publish_lease_and_queue_events,
    record_and_publish_audit, remote_target_key_keyring_ref, remote_target_passphrase_keyring_ref,
};
use crate::rpc::{RpcError, parse_optional_params, parse_params, to_json_value};

impl From<LeaseError> for RpcError {
    fn from(err: LeaseError) -> Self {
        Self::new(err.error_code(), err.to_string())
    }
}

/// M4 JSON-RPC メソッド（全 27 メソッド）をディスパッチする。該当なしなら `None` を返す。
pub(crate) async fn try_dispatch_m4_method(
    state: &Arc<AppState>,
    method: &str,
    params: Option<Value>,
) -> Option<Result<Value, RpcError>> {
    let res = match method {
        // remote.* (8 methods)
        rpc_methods::REMOTE_PRESET_LIST => {
            match parse_optional_params::<RemotePresetListParams>(params) {
                Ok(_p) => to_json_value(state.remote_manager.list_cloud_presets()),
                Err(e) => Err(e),
            }
        }
        rpc_methods::REMOTE_TARGET_LIST => match parse_optional_params(params) {
            Ok(p) => handle_remote_target_list(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::REMOTE_TARGET_CREATE => match parse_params(params) {
            Ok(p) => handle_remote_target_create(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::REMOTE_TARGET_UPDATE => match parse_params(params) {
            Ok(p) => handle_remote_target_update(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::REMOTE_TARGET_DELETE => match parse_params(params) {
            Ok(p) => handle_remote_target_delete(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::REMOTE_TARGET_TEST => match parse_params(params) {
            Ok(p) => handle_remote_target_test(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::REMOTE_EXEC => match parse_params(params) {
            Ok(p) => handle_remote_exec(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::REMOTE_AUDIT_LIST => match parse_optional_params(params) {
            Ok(p) => handle_remote_audit_list(state, p).await,
            Err(e) => Err(e),
        },

        // lease.* (6 methods)
        rpc_methods::LEASE_ACQUIRE => match parse_params(params) {
            Ok(p) => handle_lease_acquire(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::LEASE_HEARTBEAT => match parse_params(params) {
            Ok(p) => handle_lease_heartbeat(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::LEASE_RELEASE => match parse_params(params) {
            Ok(p) => handle_lease_release(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::LEASE_REVOKE => match parse_params(params) {
            Ok(p) => handle_lease_revoke(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::LEASE_LIST => match parse_optional_params(params) {
            Ok(p) => handle_lease_list(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::LEASE_QUEUE => match parse_params(params) {
            Ok(p) => handle_lease_queue(state, p).await,
            Err(e) => Err(e),
        },

        // sftp.* (7 methods)
        rpc_methods::SFTP_LIST_DIR => match parse_params(params) {
            Ok(p) => handle_sftp_list_dir(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::SFTP_STAT => match parse_params(params) {
            Ok(p) => handle_sftp_stat(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::SFTP_READ_FILE => match parse_params(params) {
            Ok(p) => handle_sftp_read_file(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::SFTP_WRITE_FILE => match parse_params(params) {
            Ok(p) => handle_sftp_write_file(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::SFTP_MKDIR => match parse_params(params) {
            Ok(p) => handle_sftp_mkdir(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::SFTP_REMOVE => match parse_params(params) {
            Ok(p) => handle_sftp_remove(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::SFTP_RENAME => match parse_params(params) {
            Ok(p) => handle_sftp_rename(state, p).await,
            Err(e) => Err(e),
        },

        // db.* (6 methods)
        rpc_methods::DB_PROFILE_LIST => match parse_params(params) {
            Ok(p) => handle_db_profile_list(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::DB_PROFILE_CREATE => match parse_params(params) {
            Ok(p) => handle_db_profile_create(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::DB_PROFILE_DELETE => match parse_params(params) {
            Ok(p) => handle_db_profile_delete(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::DB_INSPECT_SCHEMA => match parse_params(params) {
            Ok(p) => handle_db_inspect_schema(state, p).await,
            Err(e) => Err(e),
        },
        rpc_methods::DB_CLASSIFY_SQL => match parse_params(params) {
            Ok(p) => handle_db_classify_sql(p),
            Err(e) => Err(e),
        },
        rpc_methods::DB_QUERY => match parse_params(params) {
            Ok(p) => handle_db_query(state, p).await,
            Err(e) => Err(e),
        },

        _ => return None,
    };
    Some(res)
}

// ---------------------------------------------------------------------------
// remote.* ハンドラ
// ---------------------------------------------------------------------------

async fn handle_remote_target_list(
    state: &Arc<AppState>,
    params: RemoteTargetListParams,
) -> Result<Value, RpcError> {
    let targets = state
        .ledger
        .list_remote_targets(params.workspace_id.as_deref())
        .await?;
    to_json_value(RemoteTargetListResult { targets })
}

async fn handle_remote_target_create(
    state: &Arc<AppState>,
    params: RemoteTargetCreateParams,
) -> Result<Value, RpcError> {
    if let Some(ws_id) = params.workspace_id.as_deref()
        && state.storage.get_workspace(ws_id).await?.is_none()
    {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("workspace not found: {ws_id}"),
        ));
    }

    let target_id = new_id("tgt");
    let mut auth = params.auth;
    let journal = store_remote_target_secrets(
        state,
        &target_id,
        &mut auth,
        params.private_key_pem.as_deref(),
        params.passphrase.as_deref(),
    )?;

    let now = unix_time_ms();
    let record = RemoteTargetRecord {
        target_id,
        workspace_id: params.workspace_id,
        name: params.name,
        transport: params.transport,
        host: params.host,
        port: params.port,
        default_os_user: params.default_os_user,
        allow_subscopes: params.allow_subscopes,
        default_conflict_policy: params.default_conflict_policy,
        default_ttl_ms: params.default_ttl_ms,
        default_grace_period_ms: params.default_grace_period_ms,
        auth,
        host_key_policy: params.host_key_policy,
        jump_target_id: params.jump_target_id,
        proxy_command_argv: params.proxy_command_argv,
        cloud_preset_id: params.cloud_preset_id,
        cloud_params: params.cloud_params,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let created = match state.ledger.create_remote_target(&record).await {
        Ok(created) => created,
        Err(err) => {
            journal.rollback(state);
            return Err(err.into());
        }
    };
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::RemoteTargetUpdated {
                target: Box::new(created.clone()),
            },
        )
        .await;
    to_json_value(created)
}

async fn handle_remote_target_update(
    state: &Arc<AppState>,
    mut params: RemoteTargetUpdateParams,
) -> Result<Value, RpcError> {
    let existing = state
        .ledger
        .get_remote_target(&params.target_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("remote target not found: {}", params.target_id),
            )
        })?;

    let old_secret_refs = collect_remote_auth_secret_refs(&existing.auth);
    let journal = if params.private_key_pem.is_some() || params.passphrase.is_some() {
        let mut auth = params.auth.clone().unwrap_or_else(|| existing.auth.clone());
        let journal = store_remote_target_secrets(
            state,
            &params.target_id,
            &mut auth,
            params.private_key_pem.as_deref(),
            params.passphrase.as_deref(),
        )?;
        params.auth = Some(auth);
        journal
    } else {
        SecretWriteJournal::default()
    };

    let updated = match state
        .ledger
        .update_remote_target(&params, unix_time_ms())
        .await
    {
        Ok(updated) => updated,
        Err(err) => {
            journal.rollback(state);
            return Err(err.into());
        }
    };

    let new_secret_refs = collect_remote_auth_secret_refs(&updated.auth);
    for old_ref in old_secret_refs {
        if !new_secret_refs.contains(&old_ref) {
            let _ = state.secret_store.delete_provider_key(&old_ref);
        }
    }

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::RemoteTargetUpdated {
                target: Box::new(updated.clone()),
            },
        )
        .await;
    to_json_value(updated)
}

async fn handle_remote_target_delete(
    state: &Arc<AppState>,
    params: RemoteTargetDeleteParams,
) -> Result<Value, RpcError> {
    let existing = state.ledger.get_remote_target(&params.target_id).await?;
    let deleted = state.ledger.delete_remote_target(&params.target_id).await?;
    if deleted {
        if let Some(target) = existing {
            cleanup_remote_target_secrets(state, &target);
        }
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::RemoteTargetDeleted {
                    target_id: params.target_id,
                },
            )
            .await;
    }
    to_json_value(RemoteTargetDeleteResult { deleted })
}

async fn handle_remote_target_test(
    state: &Arc<AppState>,
    params: RemoteTargetTestParams,
) -> Result<Value, RpcError> {
    let target = state
        .ledger
        .get_remote_target(&params.target_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("remote target not found: {}", params.target_id),
            )
        })?;

    let result = state
        .remote_manager
        .test_connection(&target, params.os_user.as_deref(), params.timeout_ms)
        .await;
    let os_user = params.os_user.as_deref().unwrap_or(&target.default_os_user);
    record_and_publish_audit(
        &state.ledger,
        &state.events,
        &target.target_id,
        os_user,
        "*",
        None,
        None,
        target.workspace_id.as_deref(),
        None,
        RemoteAuditAction::TargetTest,
        &format!("test {}:{}", target.host, target.port),
        if result.reachable {
            RemoteAuditOutcome::Ok
        } else {
            RemoteAuditOutcome::Error
        },
        Some(result.latency_ms),
    )
    .await;

    to_json_value(result)
}

async fn handle_remote_exec(
    state: &Arc<AppState>,
    params: RemoteExecParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.exec(&params).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let outcome = audit_outcome_from_result(&res);
    let lease_meta = state
        .lease_engine
        .get_lease(&params.lease_token.lease_id)
        .await
        .ok()
        .flatten();
    record_and_publish_audit(
        &state.ledger,
        &state.events,
        &params.target_id,
        &params.os_user,
        &params.scope,
        Some(&params.lease_token.lease_id),
        Some(params.lease_token.lease_epoch),
        lease_meta.as_ref().and_then(|l| l.workspace_id.as_deref()),
        lease_meta.as_ref().and_then(|l| l.session_id.as_deref()),
        RemoteAuditAction::RemoteExec,
        &params.command,
        outcome,
        Some(duration_ms),
    )
    .await;

    let result = res?;
    to_json_value(result)
}

async fn handle_remote_audit_list(
    state: &Arc<AppState>,
    params: RemoteAuditListParams,
) -> Result<Value, RpcError> {
    let (entries, has_more) = state.ledger.list_remote_audit_logs(&params).await?;
    to_json_value(RemoteAuditListResult { entries, has_more })
}

// ---------------------------------------------------------------------------
// lease.* ハンドラ
// ---------------------------------------------------------------------------

async fn handle_lease_acquire(
    state: &Arc<AppState>,
    params: LeaseAcquireParams,
) -> Result<Value, RpcError> {
    let target = state
        .ledger
        .get_remote_target(&params.target_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("remote target not found: {}", params.target_id),
            )
        })?;

    let os_user = params
        .os_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.default_os_user)
        .to_owned();
    let scope = params
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("*")
        .to_owned();
    let conflict_policy = params
        .conflict_policy
        .unwrap_or(target.default_conflict_policy);
    let ttl_ms = params.ttl_ms.unwrap_or(target.default_ttl_ms);
    let grace_period_ms = params
        .grace_period_ms
        .unwrap_or(target.default_grace_period_ms);

    let req = LeaseAcquireRequest {
        lease_id: new_id("lse"),
        target_id: target.target_id.clone(),
        os_user: os_user.clone(),
        scope: scope.clone(),
        owner_daemon_id: state.lease_engine.owner_daemon_id().to_owned(),
        workspace_id: params.workspace_id.or_else(|| target.workspace_id.clone()),
        session_id: params.session_id,
        holder_label: params.holder_label,
        conflict_policy,
        conflict_attention_id: None,
        ttl_ms,
        grace_period_ms,
        allow_subscopes: Some(target.allow_subscopes),
    };

    let now = unix_time_ms();
    let mut outcome = state.lease_engine.acquire(req, now).await?;

    let mut conflict_attention_id = None;
    if outcome.conflict_attention_needed
        && let Some(att_id) = create_lease_conflict_attention(state, &target, &outcome.lease).await
    {
        let _ = state
            .lease_engine
            .set_conflict_attention_id(&outcome.lease.lease_id, &att_id, unix_time_ms())
            .await;
        outcome.lease.conflict_attention_id = Some(att_id.clone());
        conflict_attention_id = Some(att_id);
    }

    record_and_publish_audit(
        &state.ledger,
        &state.events,
        &outcome.lease.key.target_id,
        &outcome.lease.key.os_user,
        &outcome.lease.key.scope,
        Some(&outcome.lease.lease_id),
        Some(outcome.lease.lease_epoch),
        outcome.lease.workspace_id.as_deref(),
        outcome.lease.session_id.as_deref(),
        RemoteAuditAction::LeaseAcquire,
        &format!("acquire state={:?}", outcome.lease.state),
        RemoteAuditOutcome::Ok,
        None,
    )
    .await;

    publish_lease_and_queue_events(
        &state.lease_engine,
        &state.events,
        std::slice::from_ref(&outcome.lease),
    )
    .await;

    let queue_position = outcome.lease.queue_position;
    to_json_value(LeaseAcquireResult {
        lease: outcome.lease,
        token: outcome.token,
        queue_position,
        conflict_attention_id,
    })
}

async fn handle_lease_heartbeat(
    state: &Arc<AppState>,
    params: LeaseHeartbeatParams,
) -> Result<Value, RpcError> {
    let record = state
        .lease_engine
        .heartbeat(&params.token, None, params.extend_ttl_ms, unix_time_ms())
        .await?;

    record_and_publish_audit(
        &state.ledger,
        &state.events,
        &record.key.target_id,
        &record.key.os_user,
        &record.key.scope,
        Some(&record.lease_id),
        Some(record.lease_epoch),
        record.workspace_id.as_deref(),
        record.session_id.as_deref(),
        RemoteAuditAction::LeaseHeartbeat,
        "heartbeat",
        RemoteAuditOutcome::Ok,
        None,
    )
    .await;

    publish_lease_and_queue_events(
        &state.lease_engine,
        &state.events,
        std::slice::from_ref(&record),
    )
    .await;

    to_json_value(record)
}

async fn handle_lease_release(
    state: &Arc<AppState>,
    params: LeaseReleaseParams,
) -> Result<Value, RpcError> {
    let expected_epoch = if params.token.lease_epoch == 0 {
        None
    } else {
        Some(params.token.lease_epoch)
    };
    let outcome = state
        .lease_engine
        .release(
            &params.token.lease_id,
            expected_epoch,
            params.reason.as_deref(),
            unix_time_ms(),
        )
        .await?;

    record_and_publish_audit(
        &state.ledger,
        &state.events,
        &outcome.released.key.target_id,
        &outcome.released.key.os_user,
        &outcome.released.key.scope,
        Some(&outcome.released.lease_id),
        Some(outcome.released.lease_epoch),
        outcome.released.workspace_id.as_deref(),
        outcome.released.session_id.as_deref(),
        RemoteAuditAction::LeaseRelease,
        params.reason.as_deref().unwrap_or("released"),
        RemoteAuditOutcome::Ok,
        None,
    )
    .await;

    let mut changed = vec![outcome.released.clone()];
    changed.extend(outcome.promoted);
    publish_lease_and_queue_events(&state.lease_engine, &state.events, &changed).await;

    to_json_value(outcome.released)
}

async fn handle_lease_revoke(
    state: &Arc<AppState>,
    params: LeaseRevokeParams,
) -> Result<Value, RpcError> {
    let outcome = state
        .lease_engine
        .revoke(&params.lease_id, params.reason.as_deref(), unix_time_ms())
        .await?;

    record_and_publish_audit(
        &state.ledger,
        &state.events,
        &outcome.revoked.key.target_id,
        &outcome.revoked.key.os_user,
        &outcome.revoked.key.scope,
        Some(&outcome.revoked.lease_id),
        Some(outcome.invalidated_epoch),
        outcome.revoked.workspace_id.as_deref(),
        outcome.revoked.session_id.as_deref(),
        RemoteAuditAction::LeaseRevoke,
        params.reason.as_deref().unwrap_or("revoked"),
        RemoteAuditOutcome::Ok,
        None,
    )
    .await;

    let mut changed = vec![outcome.revoked.clone()];
    changed.extend(outcome.promoted.clone());
    publish_lease_and_queue_events(&state.lease_engine, &state.events, &changed).await;

    to_json_value(LeaseRevokeResult {
        revoked: outcome.revoked,
        new_fencing_epoch: outcome.new_fencing_epoch,
        promoted_leases: outcome.promoted,
    })
}

async fn handle_lease_list(
    state: &Arc<AppState>,
    params: LeaseListParams,
) -> Result<Value, RpcError> {
    let filter = LeaseListFilter {
        target_id: params.target_id,
        os_user: params.os_user,
        workspace_id: params.workspace_id,
        session_id: params.session_id,
        state: params.state,
        include_ended: params.include_ended,
    };
    let leases = state.lease_engine.list_leases(&filter).await?;
    to_json_value(LeaseListResult { leases })
}

async fn handle_lease_queue(
    state: &Arc<AppState>,
    params: LeaseQueueParams,
) -> Result<Value, RpcError> {
    let snapshot = state
        .lease_engine
        .get_queue_snapshot(&params.target_id, &params.os_user)
        .await?;
    to_json_value(snapshot)
}

// ---------------------------------------------------------------------------
// sftp.* ハンドラ
// ---------------------------------------------------------------------------

async fn handle_sftp_list_dir(
    state: &Arc<AppState>,
    params: SftpListDirParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_list_dir(&params).await;
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpListDir,
        &params.path,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

async fn handle_sftp_stat(
    state: &Arc<AppState>,
    params: SftpStatParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_stat(&params).await;
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpStat,
        &params.path,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

async fn handle_sftp_read_file(
    state: &Arc<AppState>,
    params: SftpReadFileParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_read_file(&params).await;
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpReadFile,
        &params.path,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

async fn handle_sftp_write_file(
    state: &Arc<AppState>,
    params: SftpWriteFileParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_write_file(&params).await;
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpWriteFile,
        &params.path,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

async fn handle_sftp_mkdir(
    state: &Arc<AppState>,
    params: SftpMkdirParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_mkdir(&params).await;
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpMkdir,
        &params.path,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

async fn handle_sftp_remove(
    state: &Arc<AppState>,
    params: SftpRemoveParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_remove(&params).await;
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpRemove,
        &params.path,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

async fn handle_sftp_rename(
    state: &Arc<AppState>,
    params: SftpRenameParams,
) -> Result<Value, RpcError> {
    let started = Instant::now();
    let res = state.remote_manager.sftp_rename(&params).await;
    let summary = format!("{} -> {}", params.from_path, params.to_path);
    audit_sftp_op(
        state,
        &params.target_id,
        &params.os_user,
        &params.scope,
        &params.lease_token,
        RemoteAuditAction::SftpRename,
        &summary,
        &res,
        started,
    )
    .await;
    to_json_value(res?)
}

#[allow(clippy::too_many_arguments)]
async fn audit_sftp_op<T>(
    state: &Arc<AppState>,
    target_id: &str,
    os_user: &str,
    scope: &str,
    token: &LeaseToken,
    action: RemoteAuditAction,
    path_summary: &str,
    res: &Result<T, nexum_core::driver::DriverError>,
    started: Instant,
) {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let lease_meta = state
        .lease_engine
        .get_lease(&token.lease_id)
        .await
        .ok()
        .flatten();
    record_and_publish_audit(
        &state.ledger,
        &state.events,
        target_id,
        os_user,
        scope,
        Some(&token.lease_id),
        Some(token.lease_epoch),
        lease_meta.as_ref().and_then(|l| l.workspace_id.as_deref()),
        lease_meta.as_ref().and_then(|l| l.session_id.as_deref()),
        action,
        path_summary,
        audit_outcome_from_result(res),
        Some(duration_ms),
    )
    .await;
}

// ---------------------------------------------------------------------------
// db.* ハンドラ
// ---------------------------------------------------------------------------

async fn handle_db_profile_list(
    state: &Arc<AppState>,
    params: DbProfileListParams,
) -> Result<Value, RpcError> {
    if state
        .storage
        .get_workspace(&params.workspace_id)
        .await?
        .is_none()
    {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("workspace not found: {}", params.workspace_id),
        ));
    }
    let profiles = state.storage.list_db_profiles(&params.workspace_id).await?;
    to_json_value(DbProfileListResult { profiles })
}

async fn handle_db_profile_create(
    state: &Arc<AppState>,
    params: DbProfileCreateParams,
) -> Result<Value, RpcError> {
    if state
        .storage
        .get_workspace(&params.workspace_id)
        .await?
        .is_none()
    {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("workspace not found: {}", params.workspace_id),
        ));
    }

    if params.engine == DbEngineKind::Sqlite
        && params
            .sqlite_path
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "sqlite_path is required for sqlite db profile",
        ));
    }

    let database_name =
        if params.engine == DbEngineKind::Sqlite && params.database_name.trim().is_empty() {
            resolve_sqlite_database_name(params.sqlite_path.as_deref(), &params.name)
        } else {
            params.database_name
        };

    let profile_id = new_id("dbp");
    let password_keyring_ref =
        if let Some(password) = params.password.as_deref().filter(|p| !p.is_empty()) {
            let keyring_ref = db_profile_password_keyring_ref(&profile_id);
            state
                .secret_store
                .set_provider_key(&keyring_ref, SecretString::from(password))?;
            Some(keyring_ref)
        } else {
            None
        };

    let now = unix_time_ms();
    let record = DbProfileRecord {
        profile_id,
        workspace_id: params.workspace_id,
        name: params.name,
        engine: params.engine,
        host: params.host,
        port: params.port,
        database_name,
        username: params.username,
        sqlite_path: params.sqlite_path,
        password_keyring_ref: password_keyring_ref.clone(),
        tunnel: params.tunnel,
        read_only_mode: params.read_only_mode,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let created = match state.storage.create_db_profile(&record).await {
        Ok(created) => created,
        Err(err) => {
            if let Some(key_ref) = &password_keyring_ref {
                let _ = state.secret_store.delete_provider_key(key_ref);
            }
            return Err(err.into());
        }
    };

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::DbProfileUpdated {
                profile: Box::new(created.clone()),
            },
        )
        .await;
    to_json_value(created)
}

async fn handle_db_profile_delete(
    state: &Arc<AppState>,
    params: DbProfileDeleteParams,
) -> Result<Value, RpcError> {
    let existing = state.storage.get_db_profile(&params.profile_id).await?;
    let deleted = state
        .storage
        .delete_db_profile(&params.workspace_id, &params.profile_id)
        .await?;
    if deleted {
        if let Some(profile) = existing
            && let Some(key_ref) = profile.password_keyring_ref.as_deref()
        {
            let _ = state.secret_store.delete_provider_key(key_ref);
        }
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::DbProfileDeleted {
                    workspace_id: params.workspace_id,
                    profile_id: params.profile_id,
                },
            )
            .await;
    }
    to_json_value(DbProfileDeleteResult { deleted })
}

async fn handle_db_inspect_schema(
    state: &Arc<AppState>,
    params: DbInspectSchemaParams,
) -> Result<Value, RpcError> {
    let profile = state
        .storage
        .get_db_profile(&params.profile_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("DB profile not found: {}", params.profile_id),
            )
        })?;

    let snapshot = state
        .db_inspector
        .inspect_schema(
            &profile,
            params.table_filter.as_deref(),
            params.lease_token.as_ref(),
        )
        .await?;
    to_json_value(snapshot)
}

fn handle_db_classify_sql(params: DbClassifySqlParams) -> Result<Value, RpcError> {
    let classification = classify_sql(params.engine, &params.sql);
    to_json_value(classification)
}

async fn handle_db_query(state: &Arc<AppState>, params: DbQueryParams) -> Result<Value, RpcError> {
    let profile = state
        .storage
        .get_db_profile(&params.profile_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("DB profile not found: {}", params.profile_id),
            )
        })?;

    let outcome = state
        .db_inspector
        .handle_db_query(&profile, &params, None)
        .await?;
    to_json_value(outcome)
}

// ---------------------------------------------------------------------------
// Attention Inbox 連携（LeaseConflict / SQL 承認ゲート）
// ---------------------------------------------------------------------------

async fn create_lease_conflict_attention(
    state: &Arc<AppState>,
    target: &RemoteTargetRecord,
    queued_lease: &LeaseRecord,
) -> Option<String> {
    let workspace_id = match queued_lease
        .workspace_id
        .clone()
        .or_else(|| target.workspace_id.clone())
    {
        Some(ws) => ws,
        None => {
            state
                .storage
                .list_workspaces()
                .await
                .ok()?
                .into_iter()
                .next()?
                .workspace_id
        }
    };

    let session_id = ensure_attention_session_id(
        &state.storage,
        &workspace_id,
        queued_lease.session_id.as_deref(),
    )
    .await
    .ok()?;

    let queue = state
        .lease_engine
        .get_queue_snapshot(&queued_lease.key.target_id, &queued_lease.key.os_user)
        .await
        .ok();
    let holder_lease_ids: Vec<String> = queue
        .as_ref()
        .map(|q| q.active_leases.iter().map(|l| l.lease_id.clone()).collect())
        .unwrap_or_default();

    let attention_id = new_id("att");
    let payload = json!({
        "kind": "lease_conflict",
        "lease_id": queued_lease.lease_id,
        "target_id": queued_lease.key.target_id,
        "target_name": target.name,
        "os_user": queued_lease.key.os_user,
        "scope": queued_lease.key.scope,
        "queue_position": queued_lease.queue_position,
        "holder_lease_ids": holder_lease_ids,
    });

    let item = AttentionItem {
        attention_id: attention_id.clone(),
        workspace_id,
        session_id: session_id.clone(),
        turn_id: None,
        kind: AttentionKind::LeaseConflict,
        status: AttentionStatus::Pending,
        title: format!(
            "SSH lease conflict on {} ({}@{})",
            target.name, queued_lease.key.os_user, target.host
        ),
        description: Some(format!(
            "Lease '{}' is queued (policy: {:?}). Choose how to resolve the conflict.",
            queued_lease.holder_label,
            LeaseConflictPolicy::AskAttention
        )),
        payload_json: Some(payload.to_string()),
        options: vec![
            AttentionOption {
                option_id: "wait_in_queue".to_owned(),
                label: "Wait in queue".to_owned(),
                description: Some(
                    "Keep waiting in FIFO queue until current holder releases".to_owned(),
                ),
                tone: AttentionOptionTone::Neutral,
            },
            AttentionOption {
                option_id: "force_revoke_holder".to_owned(),
                label: "Force revoke holder".to_owned(),
                description: Some(
                    "Revoke active lease holder immediately and promote queued request".to_owned(),
                ),
                tone: AttentionOptionTone::ApproveOnce,
            },
            AttentionOption {
                option_id: "cancel_lease_request".to_owned(),
                label: "Cancel lease request".to_owned(),
                description: Some("Remove this request from the wait queue".to_owned()),
                tone: AttentionOptionTone::Deny,
            },
        ],
        blocked_downstream_count: 0,
        resolution_summary: None,
        created_at_ms: unix_time_ms(),
        resolved_at_ms: None,
    };

    let created = state.storage.create_attention_item(&item).await.ok()?;
    let _ = state
        .events
        .publish_daemon_event(
            Some(&session_id),
            DaemonEvent::AttentionCreated {
                item: Box::new(created),
            },
        )
        .await;
    Some(attention_id)
}

/// `attention.resolve` 完了後に M4 固有副作用（`LeaseConflict` 3 択 / SQL 承認ゲート通知）を実行する。
pub(crate) async fn handle_m4_attention_resolved(
    state: &Arc<AppState>,
    item: &AttentionItem,
    decision: &AttentionDecision,
) -> Result<(), RpcError> {
    if item.kind == AttentionKind::LeaseConflict {
        let Some(raw) = item.payload_json.as_deref() else {
            return Ok(());
        };
        let Ok(payload) = serde_json::from_str::<Value>(raw) else {
            return Ok(());
        };
        let queued_lease_id = payload
            .get("lease_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let action = match decision {
            AttentionDecision::SelectOption { option_id } => option_id.as_str(),
            AttentionDecision::Approve => "force_revoke_holder",
            AttentionDecision::Deny { .. } => "cancel_lease_request",
            _ => "wait_in_queue",
        };
        match action {
            "force_revoke_holder" => {
                // 解決時点で対象リースが依然 Queued であることを再検証し、
                // 最新の active_leases から衝突スコープのみを限定回収する。
                if queued_lease_id.is_empty() {
                    return Ok(());
                }
                let Ok(Some(queued_lease)) = state.lease_engine.get_lease(queued_lease_id).await
                else {
                    return Ok(());
                };
                if queued_lease.state != LeaseState::Queued {
                    return Ok(());
                }

                let holder_ids: Vec<String> = match state
                    .lease_engine
                    .get_queue_snapshot(&queued_lease.key.target_id, &queued_lease.key.os_user)
                    .await
                {
                    Ok(q) => q
                        .active_leases
                        .into_iter()
                        .filter(|active| {
                            scopes_conflict(&active.key.scope, &queued_lease.key.scope)
                        })
                        .map(|l| l.lease_id)
                        .collect(),
                    Err(_) => Vec::new(),
                };

                let now = unix_time_ms();
                for holder_id in holder_ids {
                    if let Ok(outcome) = state
                        .lease_engine
                        .revoke(&holder_id, Some("force_revoke_holder via attention"), now)
                        .await
                    {
                        record_and_publish_audit(
                            &state.ledger,
                            &state.events,
                            &outcome.revoked.key.target_id,
                            &outcome.revoked.key.os_user,
                            &outcome.revoked.key.scope,
                            Some(&outcome.revoked.lease_id),
                            Some(outcome.invalidated_epoch),
                            outcome.revoked.workspace_id.as_deref(),
                            outcome.revoked.session_id.as_deref(),
                            RemoteAuditAction::LeaseRevoke,
                            "force_revoke_holder via attention",
                            RemoteAuditOutcome::Ok,
                            None,
                        )
                        .await;
                        let mut changed = vec![outcome.revoked];
                        changed.extend(outcome.promoted);
                        publish_lease_and_queue_events(
                            &state.lease_engine,
                            &state.events,
                            &changed,
                        )
                        .await;
                    }
                }
            }
            "cancel_lease_request" => {
                if !queued_lease_id.is_empty()
                    && let Ok(outcome) = state
                        .lease_engine
                        .release(
                            queued_lease_id,
                            None,
                            Some("cancel_lease_request via attention"),
                            unix_time_ms(),
                        )
                        .await
                {
                    let mut changed = vec![outcome.released];
                    changed.extend(outcome.promoted);
                    publish_lease_and_queue_events(&state.lease_engine, &state.events, &changed)
                        .await;
                }
            }
            _ => {
                // wait_in_queue: FIFO 待機列のまま維持する
            }
        }
        return Ok(());
    }

    if is_sql_write_approval(item) {
        let approved = matches!(decision, AttentionDecision::Approve)
            || matches!(
                decision,
                AttentionDecision::SelectOption { option_id } if option_id == "approve"
            );
        if approved {
            let _ = state.db_inspector.mark_approval_granted(&item.attention_id);
            state
                .sql_approval_requester
                .notify_resolution(&item.attention_id, true, None)
                .await;
        } else {
            let reason = match decision {
                AttentionDecision::Deny { reason } => reason.clone(),
                _ => Some("operator denied SQL execution".to_owned()),
            };
            let _ = state.db_inspector.mark_approval_denied(&item.attention_id);
            state
                .sql_approval_requester
                .notify_resolution(&item.attention_id, false, reason)
                .await;
        }
    }

    Ok(())
}

/// `attention.dismiss` 完了後に M4 固有副作用（SQL 承認拒否通知）を実行する。
pub(crate) async fn handle_m4_attention_dismissed(
    state: &Arc<AppState>,
    item: &AttentionItem,
    reason: Option<String>,
) {
    if is_sql_write_approval(item) {
        let _ = state.db_inspector.mark_approval_denied(&item.attention_id);
        state
            .sql_approval_requester
            .notify_resolution(&item.attention_id, false, reason)
            .await;
    }
}

pub(crate) fn is_sql_write_approval(item: &AttentionItem) -> bool {
    if item.kind != AttentionKind::ToolApproval {
        return false;
    }
    item.payload_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|v| v.get("kind").and_then(Value::as_str) == Some("sql_write_approval"))
}

// ---------------------------------------------------------------------------
// Canvas WorkflowLeaseBadge / LeaseWait 投影ヘルパー
// ---------------------------------------------------------------------------

/// 指定ワークスペース配下のセッション ID -> 最優先 `WorkflowLeaseBadge` マップを構築する。
///
/// 同一セッションに複数リースがある場合は `Queued`（待機中）を `Active` / `GracePeriod` より優先表示する。
pub(crate) async fn build_session_lease_badges(
    state: &Arc<AppState>,
    workspace_id: &str,
) -> HashMap<String, WorkflowLeaseBadge> {
    let filter = LeaseListFilter {
        workspace_id: Some(workspace_id.to_owned()),
        include_ended: false,
        ..Default::default()
    };
    let Ok(leases) = state.lease_engine.list_leases(&filter).await else {
        return HashMap::new();
    };
    if leases.is_empty() {
        return HashMap::new();
    }

    let targets: HashMap<String, String> = state
        .ledger
        .list_remote_targets(Some(workspace_id))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|t| (t.target_id, t.name))
        .collect();

    let mut badges: HashMap<String, WorkflowLeaseBadge> = HashMap::new();
    for lease in leases {
        let Some(session_id) = lease.session_id.as_ref() else {
            continue;
        };
        if !matches!(
            lease.state,
            LeaseState::Queued | LeaseState::Active | LeaseState::GracePeriod
        ) {
            continue;
        }
        let target_name = targets
            .get(&lease.key.target_id)
            .cloned()
            .unwrap_or_else(|| lease.key.target_id.clone());
        let candidate = WorkflowLeaseBadge {
            lease_id: lease.lease_id,
            target_id: lease.key.target_id,
            target_name,
            os_user: lease.key.os_user,
            scope: lease.key.scope,
            state: lease.state,
            lease_epoch: lease.lease_epoch,
            queue_position: lease.queue_position,
        };
        let replace = match badges.get(session_id) {
            None => true,
            Some(existing) => {
                lease_badge_priority(candidate.state) < lease_badge_priority(existing.state)
            }
        };
        if replace {
            badges.insert(session_id.clone(), candidate);
        }
    }
    badges
}

fn lease_badge_priority(state: LeaseState) -> u8 {
    match state {
        LeaseState::Queued => 0,
        LeaseState::GracePeriod => 1,
        LeaseState::Active => 2,
        _ => 3,
    }
}

/// リースバッジ状態を加味した Canvas ノードトーンを決定する。
pub(crate) fn resolve_node_tone_with_lease(
    base_tone: WorkflowNodeTone,
    pending_attention_count: u32,
    lease_badge: Option<&WorkflowLeaseBadge>,
) -> WorkflowNodeTone {
    if pending_attention_count > 0 {
        return WorkflowNodeTone::Attention;
    }
    if lease_badge.is_some_and(|b| b.state == LeaseState::Queued) {
        return WorkflowNodeTone::LeaseWait;
    }
    base_tone
}

// ---------------------------------------------------------------------------
// 内部ヘルパー
// ---------------------------------------------------------------------------

fn resolve_sqlite_database_name(sqlite_path: Option<&str>, profile_name: &str) -> String {
    if let Some(raw_path) = sqlite_path.map(str::trim).filter(|s| !s.is_empty())
        && let Some(stem) = Path::new(raw_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return stem.to_owned();
    }
    let trimmed_name = profile_name.trim();
    if !trimmed_name.is_empty() {
        return trimmed_name.to_owned();
    }
    "main".to_owned()
}

#[derive(Default)]
struct SecretWriteJournal {
    /// `(keyring_ref, previous_secret_if_any)`
    entries: Vec<(String, Option<SecretString>)>,
}

impl SecretWriteJournal {
    fn write(
        &mut self,
        state: &Arc<AppState>,
        keyring_ref: String,
        new_value: SecretString,
    ) -> Result<(), RpcError> {
        let previous = state
            .secret_store
            .get_provider_key(&keyring_ref)
            .ok()
            .flatten();
        state
            .secret_store
            .set_provider_key(&keyring_ref, new_value)?;
        self.entries.push((keyring_ref, previous));
        Ok(())
    }

    fn rollback(self, state: &Arc<AppState>) {
        for (keyring_ref, previous) in self.entries.into_iter().rev() {
            match previous {
                Some(old) => {
                    let _ = state.secret_store.set_provider_key(&keyring_ref, old);
                }
                None => {
                    let _ = state.secret_store.delete_provider_key(&keyring_ref);
                }
            }
        }
    }
}

fn collect_remote_auth_secret_refs(auth: &RemoteAuthConfig) -> HashSet<String> {
    let mut refs = HashSet::new();
    match auth {
        RemoteAuthConfig::KeyringPrivateKey { keyring_ref } => {
            refs.insert(keyring_ref.clone());
        }
        RemoteAuthConfig::PrivateKeyFile {
            passphrase_keyring_ref: Some(pass_ref),
            ..
        } => {
            refs.insert(pass_ref.clone());
        }
        _ => {}
    }
    refs
}

fn store_remote_target_secrets(
    state: &Arc<AppState>,
    target_id: &str,
    auth: &mut RemoteAuthConfig,
    private_key_pem: Option<&str>,
    passphrase: Option<&str>,
) -> Result<SecretWriteJournal, RpcError> {
    let mut journal = SecretWriteJournal::default();
    if let Some(pem) = private_key_pem.filter(|s| !s.is_empty()) {
        let key_ref = remote_target_key_keyring_ref(target_id);
        if let Err(err) = journal.write(state, key_ref.clone(), SecretString::from(pem)) {
            journal.rollback(state);
            return Err(err);
        }
        *auth = RemoteAuthConfig::KeyringPrivateKey {
            keyring_ref: key_ref,
        };
    }
    // `passphrase` は `PrivateKeyFile` のみで使用される。
    // `private_key_pem` 同時指定で `KeyringPrivateKey` になった場合は不要な `rem_pass_*` を作成しない。
    if let Some(pass) = passphrase.filter(|s| !s.is_empty())
        && let RemoteAuthConfig::PrivateKeyFile {
            passphrase_keyring_ref,
            ..
        } = auth
    {
        let pass_ref = remote_target_passphrase_keyring_ref(target_id);
        if let Err(err) = journal.write(state, pass_ref.clone(), SecretString::from(pass)) {
            journal.rollback(state);
            return Err(err);
        }
        *passphrase_keyring_ref = Some(pass_ref);
    }
    Ok(journal)
}

pub(crate) fn cleanup_remote_target_secrets(state: &Arc<AppState>, target: &RemoteTargetRecord) {
    let mut refs = collect_remote_auth_secret_refs(&target.auth);
    refs.insert(remote_target_key_keyring_ref(&target.target_id));
    refs.insert(remote_target_passphrase_keyring_ref(&target.target_id));
    for key_ref in refs {
        let _ = state.secret_store.delete_provider_key(&key_ref);
    }
}

fn audit_outcome_from_result<T>(
    res: &Result<T, nexum_core::driver::DriverError>,
) -> RemoteAuditOutcome {
    match res {
        Ok(_) => RemoteAuditOutcome::Ok,
        Err(err) if err.error_code() == ErrorCode::LeaseFencingRejected => {
            RemoteAuditOutcome::Fenced
        }
        Err(err)
            if matches!(
                err.error_code(),
                ErrorCode::PathDenied | ErrorCode::Unauthorized
            ) =>
        {
            RemoteAuditOutcome::Denied
        }
        Err(_) => RemoteAuditOutcome::Error,
    }
}

//! `v1.2` 略語・専門用語ハイブリッドアシスト委譲フック（Wave 1 最小スタブ）。
//!
//! Wave 2 の Issue #93 で専用解説エージェント実行エンジン (`GlossaryExplainer`) を本モジュール内に実装する。

use std::sync::Arc;

use nexum_contracts::{
    ErrorCode, GlossaryDeleteParams, GlossaryDeleteResult, GlossaryListParams, GlossaryListResult,
    GlossarySettingsUpdateParams, GlossaryUpsertParams, GlossaryUpsertResult, rpc_methods,
};
use nexum_core::id::unix_time_ms;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::AppState;
use crate::rpc::RpcError;

/// 専用解説エージェント実行管理サービス（Wave 1 最小スタブ）。
#[derive(Debug, Default)]
pub struct GlossaryExplainer;

impl GlossaryExplainer {
    /// 空の `GlossaryExplainer` インスタンスを生成する。
    pub fn new() -> Self {
        Self
    }

    /// デーモンシャットダウン時に実行中の一時解説セッションを全件終了する。
    pub async fn shutdown_all(&self) {}
}

/// `glossary.*` JSON-RPC 2.0 メソッドの委譲ディスパッチ。
pub(crate) async fn try_dispatch_glossary_method(
    state: &Arc<AppState>,
    _auth_ctx: &crate::auth::AuthContext,
    method: &str,
    params: Option<Value>,
) -> Option<Result<Value, RpcError>> {
    match method {
        rpc_methods::GLOSSARY_LIST => Some(handle_glossary_list(state, params).await),
        rpc_methods::GLOSSARY_UPSERT => Some(handle_glossary_upsert(state, params).await),
        rpc_methods::GLOSSARY_DELETE => Some(handle_glossary_delete(state, params).await),
        rpc_methods::GLOSSARY_SETTINGS_GET => Some(handle_glossary_settings_get(state).await),
        rpc_methods::GLOSSARY_SETTINGS_UPDATE => {
            Some(handle_glossary_settings_update(state, params).await)
        }
        rpc_methods::GLOSSARY_EXPLAIN => Some(Err(RpcError::new(
            ErrorCode::DriverUnavailable,
            "glossary.explain is not yet enabled in Wave 1",
        ))),
        _ => None,
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    let value = params
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing required params object"))?;
    serde_json::from_value(value)
        .map_err(|err| RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}")))
}

fn parse_optional_params<T: DeserializeOwned + Default>(
    params: Option<Value>,
) -> Result<T, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value).map_err(|err| {
            RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}"))
        }),
    }
}

fn to_json_value<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize RPC result: {err}"),
        )
    })
}

async fn handle_glossary_list(
    state: &Arc<AppState>,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let parsed: GlossaryListParams = parse_optional_params(params)?;
    let include_global = parsed.include_global.unwrap_or(true);
    let entries = state
        .storage
        .list_glossary_entries(parsed.workspace_id.as_deref(), include_global)
        .await?;
    to_json_value(GlossaryListResult { entries })
}

async fn handle_glossary_upsert(
    state: &Arc<AppState>,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let parsed: GlossaryUpsertParams = parse_params(params)?;
    let entry = state
        .storage
        .upsert_glossary_entry(&parsed, None, None, unix_time_ms())
        .await?;
    to_json_value(GlossaryUpsertResult { entry })
}

async fn handle_glossary_delete(
    state: &Arc<AppState>,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let parsed: GlossaryDeleteParams = parse_params(params)?;
    let deleted = state
        .storage
        .delete_glossary_entry(&parsed.entry_id)
        .await?;
    to_json_value(GlossaryDeleteResult { deleted })
}

async fn handle_glossary_settings_get(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let settings = state.storage.get_glossary_settings().await?;
    to_json_value(settings)
}

async fn handle_glossary_settings_update(
    state: &Arc<AppState>,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let parsed: GlossarySettingsUpdateParams = parse_params(params)?;
    let settings = state
        .storage
        .update_glossary_settings(&parsed, unix_time_ms())
        .await?;
    to_json_value(settings)
}

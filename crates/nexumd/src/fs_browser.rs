//! `fs.browse_local` RPC ディスパッチ骨格（Wave 2 で本実装）。

use std::sync::Arc;

use nexum_contracts::{ErrorCode, rpc_methods};
use serde_json::Value;

use crate::AppState;
use crate::auth::AuthContext;
use crate::rpc::RpcError;

/// ローカルファイルシステム参照系 RPC メソッドをディスパッチする。
pub(crate) async fn try_dispatch_fs_browser_method(
    _state: &Arc<AppState>,
    _auth_ctx: &AuthContext,
    method: &str,
    _params: Option<Value>,
) -> Option<Result<Value, RpcError>> {
    match method {
        rpc_methods::FS_BROWSE_LOCAL => Some(Err(RpcError::new(
            ErrorCode::InternalError,
            "fs.browse_local not yet implemented",
        ))),
        _ => None,
    }
}

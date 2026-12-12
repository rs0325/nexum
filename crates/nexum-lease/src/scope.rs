//! 排他リーススコープ検証・正規化・衝突判定。

use nexum_storage::lease_scope;

use crate::LeaseError;

/// スコープ文字列を検証・正規化する。
///
/// - `allow_subscopes == false` で `scope != "*"` の場合は `LeaseError::InvalidScope`（`ErrorCode::InvalidParams`）で拒否する。
/// - `"*"` は無条件に許可する。
/// - `workdir:<path>` は POSIX 正規化し、`..`・`.`・ヌルバイト・バックスラッシュ・制御文字を拒否する。
/// - `resource:<kind>:<id>` は `<kind>` が `^[a-z0-9_-]{1,32}$`、`<id>` が `*` または `^[A-Za-z0-9._:-]{1,64}$` を検証する。
pub fn validate_scope(scope: &str, allow_subscopes: bool) -> Result<String, LeaseError> {
    lease_scope::validate_scope(scope, allow_subscopes)
        .map_err(|err| LeaseError::InvalidScope(err.to_string()))
}

/// 2 つのスコープが排他衝突するか判定する。
///
/// 原則として [`validate_scope`] で正規化済みのスコープを渡すことを推奨するが、
/// 未正規化の `workdir:<path>`（連続 `/` や末尾 `/` 等）が渡された場合も安全に POSIX 正規化して判定する。
pub fn scopes_conflict(a: &str, b: &str) -> bool {
    lease_scope::scopes_conflict(a, b)
}

/// 飢餓防止付き FIFO 昇格対象インデックスを選出する。
pub fn select_promotable_indices(active_scopes: &[&str], queued_scopes: &[&str]) -> Vec<usize> {
    lease_scope::select_promotable_indices(active_scopes, queued_scopes)
}

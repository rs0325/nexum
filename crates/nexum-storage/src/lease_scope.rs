//! 排他リーススコープの検証・正規化・衝突判定および飢餓防止 FIFO 昇格ロジック。

use crate::StorageError;

/// スコープ文字列を検証・正規化する。
///
/// - `allow_subscopes == false` で `scope != "*"` の場合は拒否する。
/// - `"*"` は無条件に許可する。
/// - `workdir:<path>` は先頭 `/` 必須、連続 `/`・末尾 `/` を POSIX 正規化し、
///   `..`・`.`・ヌルバイト・制御文字・バックスラッシュを拒否する。
/// - `resource:<kind>:<id>` は `<kind>` が `^[a-z0-9_-]{1,32}$`、
///   `<id>` が `*` または `^[A-Za-z0-9._:-]{1,64}$` であることを検証する。
pub fn validate_scope(scope: &str, allow_subscopes: bool) -> Result<String, StorageError> {
    if scope == "*" {
        return Ok("*".to_owned());
    }

    if !allow_subscopes {
        return Err(StorageError::InvalidData(format!(
            "subscopes are disabled for this target; only '*' is allowed (got '{scope}')"
        )));
    }

    if let Some(raw_path) = scope.strip_prefix("workdir:") {
        let normalized = normalize_workdir_path(raw_path)?;
        return Ok(format!("workdir:{normalized}"));
    }

    if let Some(rest) = scope.strip_prefix("resource:") {
        let Some((kind, id)) = rest.split_once(':') else {
            return Err(StorageError::InvalidData(format!(
                "invalid resource scope format (expected 'resource:<kind>:<id>'): '{scope}'"
            )));
        };
        if !is_valid_resource_kind(kind) {
            return Err(StorageError::InvalidData(format!(
                "invalid resource kind '{kind}' (expected ^[a-z0-9_-]{{1,32}}$)"
            )));
        }
        if !is_valid_resource_id(id) {
            return Err(StorageError::InvalidData(format!(
                "invalid resource id '{id}' (expected '*' or ^[A-Za-z0-9._:-]{{1,64}}$)"
            )));
        }
        return Ok(format!("resource:{kind}:{id}"));
    }

    Err(StorageError::InvalidData(format!(
        "unsupported lease scope '{scope}' (expected '*', 'workdir:<path>', or 'resource:<kind>:<id>')"
    )))
}

fn normalize_workdir_path(raw_path: &str) -> Result<String, StorageError> {
    if raw_path.is_empty() || !raw_path.starts_with('/') {
        return Err(StorageError::InvalidData(format!(
            "workdir scope path must start with '/': '{raw_path}'"
        )));
    }
    if raw_path.contains('\0') || raw_path.contains('\\') || raw_path.chars().any(char::is_control)
    {
        return Err(StorageError::InvalidData(
            "workdir scope path must not contain null bytes, backslashes, or control characters"
                .to_owned(),
        ));
    }

    let mut segments = Vec::new();
    for segment in raw_path.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            return Err(StorageError::InvalidData(format!(
                "workdir scope path must not contain '.' or '..' segments: '{raw_path}'"
            )));
        }
        if segment.trim().is_empty() {
            return Err(StorageError::InvalidData(format!(
                "workdir scope path must not contain whitespace-only segments: '{raw_path}'"
            )));
        }
        segments.push(segment);
    }

    if segments.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

fn is_valid_resource_kind(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= 32
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn is_valid_resource_id(id: &str) -> bool {
    if id == "*" {
        return true;
    }
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// 2 つのスコープが排他衝突するか判定する。
///
/// 原則として [`validate_scope`] で正規化済みのスコープを渡すことを推奨するが、
/// 未正規化の `workdir:<path>`（連続 `/` や末尾 `/` 等）が渡された場合も安全に POSIX 正規化して判定する。
pub fn scopes_conflict(a: &str, b: &str) -> bool {
    if a == "*" || b == "*" || a == b {
        return true;
    }

    if let (Some(pa), Some(pb)) = (a.strip_prefix("workdir:"), b.strip_prefix("workdir:")) {
        return workdir_paths_conflict(pa, pb);
    }

    if let (Some(ra), Some(rb)) = (a.strip_prefix("resource:"), b.strip_prefix("resource:"))
        && let (Some((ka, ia)), Some((kb, ib))) = (ra.split_once(':'), rb.split_once(':'))
    {
        return ka == kb && (ia == "*" || ib == "*" || ia == ib);
    }

    false
}

fn workdir_paths_conflict(raw_a: &str, raw_b: &str) -> bool {
    let norm_a = normalize_workdir_path(raw_a);
    let norm_b = normalize_workdir_path(raw_b);
    let a = norm_a
        .as_deref()
        .unwrap_or_else(|_| trim_trailing_slash(raw_a));
    let b = norm_b
        .as_deref()
        .unwrap_or_else(|_| trim_trailing_slash(raw_b));
    if a == b || a == "/" || b == "/" {
        return true;
    }
    is_segment_prefix(a, b) || is_segment_prefix(b, a)
}

fn trim_trailing_slash(path: &str) -> &str {
    if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    }
}

fn is_segment_prefix(parent: &str, child: &str) -> bool {
    child.len() > parent.len()
        && child.starts_with(parent)
        && child.as_bytes().get(parent.len()) == Some(&b'/')
}

/// 飢餓防止付き FIFO 昇格判定。
///
/// `queued_scopes` は `queue_order ASC, lease_id ASC` 順で渡されることを前提とし、
/// 候補 `W` が:
/// 1. 現在 `Active` / `GracePeriod` のすべてのスコープ (`active_scopes`) と非衝突
/// 2. `W` より先頭側に残っている未昇格 `Queued` スコープすべてとも非衝突
/// 3. 先行して今回昇格が決定したスコープとも非衝突
///
/// 上記の条件をすべて満たす場合のみ、昇格対象インデックスとして返す。
pub fn select_promotable_indices(active_scopes: &[&str], queued_scopes: &[&str]) -> Vec<usize> {
    let mut blocking_scopes: Vec<&str> =
        Vec::with_capacity(active_scopes.len() + queued_scopes.len());
    blocking_scopes.extend_from_slice(active_scopes);

    let mut promoted = Vec::new();
    for (idx, candidate) in queued_scopes.iter().enumerate() {
        let conflicts = blocking_scopes
            .iter()
            .any(|existing| scopes_conflict(existing, candidate));
        if !conflicts {
            promoted.push(idx);
        }
        // 昇格した場合（新規 Active として後続をブロック）も、
        // 未昇格のまま残る場合（先頭待機者として後続の追い越し飢餓を防止）も
        // blocking_scopes に追加する。
        blocking_scopes.push(candidate);
    }
    promoted
}

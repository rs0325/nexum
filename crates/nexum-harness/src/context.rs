//! 軸 2: スクラッチ退避・自動/手動コンパクション・`pinned_files` 保護。

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use nexum_contracts::{
    CompactionStrategy, CompactionTriggerKind, ContextAxisConfig, ModelRouteSpec, ScratchFileRef,
    SessionCompactionRecord,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::presets::builtin_compaction_prompt;
use walkdir::WalkDir;

use crate::config::{
    is_windows_reserved_device_name, resolve_confined_existing_file,
    resolve_confined_existing_file_in_workspace, validate_relative_confined_path,
    workspace_harnesses_dir,
};
use crate::ports::{ChatMessage, ChatRole, HarnessError, LlmTokenUsage, SummaryGenerator};
use crate::prompt::estimate_tokens;

const PINNED_FILE_MAX_BYTES: usize = 16 * 1024;
const PINNED_TOTAL_MAX_BYTES: usize = 64 * 1024;

/// ツール出力のスクラッチ退避・切り詰め結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputOffloadResult {
    /// モデルへ返却するテキスト（抜粋または全文）。
    pub model_content: String,
    /// スクラッチ領域へ退避した場合のファイル参照情報。
    pub offloaded: Option<ScratchFileRef>,
    /// 出力が切り詰めまたは退避されたか。
    pub truncated: bool,
}

/// ワークスペース外 `<data_dir>/scratch/<session_id>/` への長大ツール出力退避器。
#[derive(Debug, Default, Clone, Copy)]
pub struct ScratchOffloader;

impl ScratchOffloader {
    /// セッション専用スクラッチディレクトリ（`<data_dir>/scratch/<safe_session_id>`）を返す。
    pub fn session_scratch_dir(data_dir: &Path, session_id: &str) -> PathBuf {
        data_dir
            .join("scratch")
            .join(sanitize_path_component(session_id))
    }

    /// 長大なツール出力を検査し、上限超過時はワークスペース外スクラッチ領域へ退避する。
    pub fn offload_tool_output(
        data_dir: &Path,
        session_id: &str,
        call_id: &str,
        tool_name: &str,
        content: &str,
        config: &ContextAxisConfig,
    ) -> Result<ToolOutputOffloadResult, HarnessError> {
        let byte_len = content.len() as u64;
        let line_count = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);

        if byte_len <= config.max_tool_output_bytes && line_count <= config.max_tool_output_lines {
            return Ok(ToolOutputOffloadResult {
                model_content: content.to_owned(),
                offloaded: None,
                truncated: false,
            });
        }

        let (head, tail) = build_head_tail_excerpt(
            content,
            config.max_tool_output_bytes,
            config.max_tool_output_lines,
        );

        if !config.scratch_offload_enabled {
            let model_content = format!(
                "{head}\n\n... [output truncated: {byte_len} bytes, {line_count} lines] ...\n\n{tail}"
            );
            return Ok(ToolOutputOffloadResult {
                model_content,
                offloaded: None,
                truncated: true,
            });
        }

        let safe_session = sanitize_path_component(session_id);
        let safe_call = sanitize_path_component(call_id);
        let dir = data_dir.join("scratch").join(&safe_session);
        fs::create_dir_all(&dir).map_err(|err| {
            HarnessError::Io(format!("failed to create scratch directory: {err}"))
        })?;
        restrict_dir_permissions(&dir)?;

        let file_name = format!("{safe_call}.txt");
        let file_path = dir.join(&file_name);
        fs::write(&file_path, content.as_bytes()).map_err(|err| {
            HarnessError::Io(format!("failed to write scratch offload file: {err}"))
        })?;
        restrict_file_permissions(&file_path)?;

        let relative_path = format!("scratch/{safe_session}/{file_name}");
        let scratch_ref = ScratchFileRef {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            relative_path: relative_path.clone(),
            byte_len,
            line_count,
        };

        let model_content = format!(
            "{head}\n\n... [output offloaded to {relative_path} ({byte_len} bytes, {line_count} lines); use fs_read with this path to inspect full content] ...\n\n{tail}"
        );

        Ok(ToolOutputOffloadResult {
            model_content,
            offloaded: Some(scratch_ref),
            truncated: true,
        })
    }
}

/// コンパクション実行入力。
pub struct CompactionInput<'a> {
    pub messages: &'a [ChatMessage],
    pub system_prompt: &'a str,
    pub workspace_root: &'a Path,
    pub config: &'a ContextAxisConfig,
    pub compactor_route: &'a ModelRouteSpec,
    pub summary_generator: Option<&'a dyn SummaryGenerator>,
    pub custom_instructions: Option<&'a str>,
    pub trigger_kind: CompactionTriggerKind,
    pub session_id: &'a str,
    pub turn_id: Option<&'a str>,
    pub seq_id: u64,
    pub scratch_files: Vec<ScratchFileRef>,
}

/// コンパクション実行結果。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOutcome {
    pub messages: Vec<ChatMessage>,
    pub record: SessionCompactionRecord,
    pub compactor_usage: Option<LlmTokenUsage>,
}

/// コンテキスト自動・手動コンパクションおよび `pinned_files` 保護マネージャ。
#[derive(Debug, Default, Clone, Copy)]
pub struct ContextManager;

impl ContextManager {
    /// メッセージ配列の決定論的推定トークン総数を返す。
    pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> u64 {
        messages
            .iter()
            .map(|msg| {
                let mut tokens = estimate_tokens(&msg.content);
                for call in &msg.tool_calls {
                    tokens += estimate_tokens(&call.tool_name);
                    tokens += estimate_tokens(&call.arguments_json);
                }
                if tokens == 0 { 4 } else { tokens }
            })
            .sum()
    }

    /// 累積推定トークン数が自動コンパクション閾値に達したか判定する。
    pub fn should_auto_compact(
        messages: &[ChatMessage],
        system_prompt_tokens: u64,
        config: &ContextAxisConfig,
    ) -> bool {
        if config.auto_compact_threshold_tokens == 0 {
            return false;
        }
        let total = system_prompt_tokens.saturating_add(Self::estimate_messages_tokens(messages));
        total >= config.auto_compact_threshold_tokens
    }

    /// 戦略（`sliding_window` / `structured_summary`）に従い会話履歴を圧縮し、`pinned_files` を再注入する。
    pub async fn compact(input: CompactionInput<'_>) -> Result<CompactionOutcome, HarnessError> {
        let system_tokens = estimate_tokens(input.system_prompt);
        let tokens_before =
            system_tokens.saturating_add(Self::estimate_messages_tokens(input.messages));

        let split_idx =
            find_eviction_split_index(input.messages, input.config.keep_recent_turns as usize);
        let evicted = &input.messages[..split_idx];
        let kept = &input.messages[split_idx..];

        let (summary_text, compactor_model, compactor_usage) = match input.config.strategy {
            CompactionStrategy::SlidingWindow => {
                let text = build_sliding_window_summary(evicted, input.custom_instructions);
                (text, None, None)
            }
            CompactionStrategy::StructuredSummary => {
                if evicted.is_empty() {
                    let text = build_sliding_window_summary(evicted, input.custom_instructions);
                    (
                        text,
                        Some(format!(
                            "{}/{}",
                            input.compactor_route.provider_id, input.compactor_route.model_id
                        )),
                        None,
                    )
                } else {
                    let generator = input.summary_generator.ok_or_else(|| {
                        HarnessError::Internal(
                            "SummaryGenerator is required for structured_summary compaction"
                                .to_owned(),
                        )
                    })?;
                    let prompt = resolve_compaction_prompt(
                        input.workspace_root,
                        input.config,
                        input.custom_instructions,
                    )?;
                    let (generated, usage) = generator
                        .summarize(&prompt, evicted, input.compactor_route)
                        .await?;
                    (
                        generated,
                        Some(format!(
                            "{}/{}",
                            input.compactor_route.provider_id, input.compactor_route.model_id
                        )),
                        Some(usage),
                    )
                }
            }
        };

        let (pinned_paths, pinned_snapshot) =
            collect_pinned_files(input.workspace_root, &input.config.pinned_files)?;

        let mut context_blocks = vec![format!("## Compacted Conversation Summary\n{summary_text}")];
        if !pinned_snapshot.is_empty() {
            context_blocks.push(format!("## Pinned Workspace Files\n{pinned_snapshot}"));
        }

        let kept_without_leading_compaction = if evicted.is_empty()
            && kept.first().is_some_and(|m| {
                m.role == ChatRole::System && m.name.as_deref() == Some("context_compaction")
            }) {
            &kept[1..]
        } else {
            kept
        };

        let mut new_messages = Vec::with_capacity(kept_without_leading_compaction.len() + 1);
        new_messages.push(ChatMessage {
            role: ChatRole::System,
            content: context_blocks.join("\n\n"),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: Some("context_compaction".to_owned()),
        });
        new_messages.extend_from_slice(kept_without_leading_compaction);

        let tokens_after =
            system_tokens.saturating_add(Self::estimate_messages_tokens(&new_messages));

        let record = SessionCompactionRecord {
            compaction_id: new_id("cmp"),
            session_id: input.session_id.to_owned(),
            turn_id: input.turn_id.map(str::to_owned),
            trigger_kind: input.trigger_kind,
            strategy: input.config.strategy,
            compactor_model,
            tokens_before,
            tokens_after,
            evicted_messages_count: u32::try_from(evicted.len()).unwrap_or(u32::MAX),
            pinned_files: pinned_paths,
            scratch_files: input.scratch_files,
            summary_text,
            seq_id: input.seq_id,
            created_at_ms: unix_time_ms(),
        };

        Ok(CompactionOutcome {
            messages: new_messages,
            record,
            compactor_usage,
        })
    }
}

fn find_eviction_split_index(messages: &[ChatMessage], keep_recent_turns: usize) -> usize {
    if keep_recent_turns == 0 {
        return messages.len();
    }

    let mut user_turns_seen = 0usize;
    for idx in (0..messages.len()).rev() {
        if messages[idx].role == ChatRole::User {
            user_turns_seen += 1;
            if user_turns_seen == keep_recent_turns {
                return idx;
            }
        }
    }

    // 履歴内のユーザータン数が keep_recent_turns 以下の場合は退避対象なし
    0
}

fn build_sliding_window_summary(
    evicted: &[ChatMessage],
    custom_instructions: Option<&str>,
) -> String {
    if evicted.is_empty() {
        return "No earlier messages were evicted.".to_owned();
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "Evicted {} earlier messages via sliding_window compaction:",
        evicted.len()
    ));

    for msg in evicted.iter().take(20) {
        let role = match msg.role {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
        };
        let snippet = truncate_chars(msg.content.trim(), 160).replace('\n', " ");
        lines.push(format!("- [{role}] {snippet}"));
    }

    if evicted.len() > 20 {
        lines.push(format!(
            "- ... ({} more messages omitted)",
            evicted.len() - 20
        ));
    }

    if let Some(extra) = custom_instructions.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("Focus notes: {extra}"));
    }

    lines.join("\n")
}

fn resolve_compaction_prompt(
    workspace_root: &Path,
    config: &ContextAxisConfig,
    custom_instructions: Option<&str>,
) -> Result<String, HarnessError> {
    let base = if let Some(inline) = config
        .summary_prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        inline.to_owned()
    } else if let Some(rel_file) = config.summary_prompt_file.as_deref() {
        let harnesses_dir = workspace_harnesses_dir(workspace_root);
        if let Some(path) = resolve_confined_existing_file_in_workspace(
            workspace_root,
            &harnesses_dir,
            rel_file,
            "context.summary_prompt_file",
        )? {
            fs::read_to_string(&path).map_err(|err| {
                HarnessError::Io(format!("failed to read summary_prompt_file: {err}"))
            })?
        } else {
            builtin_compaction_prompt().to_owned()
        }
    } else {
        builtin_compaction_prompt().to_owned()
    };

    if let Some(extra) = custom_instructions.map(str::trim).filter(|s| !s.is_empty()) {
        Ok(format!("{base}\n\nAdditional instructions:\n{extra}"))
    } else {
        Ok(base)
    }
}

fn collect_pinned_files(
    workspace_root: &Path,
    patterns: &[String],
) -> Result<(Vec<String>, String), HarnessError> {
    if patterns.is_empty() || !workspace_root.is_dir() {
        return Ok((Vec::new(), String::new()));
    }

    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| HarnessError::Io(format!("failed to canonicalize workspace_root: {err}")))?;

    let mut matched_rel_paths: BTreeSet<String> = BTreeSet::new();
    let mut compiled_globs = Vec::new();

    for (idx, raw) in patterns.iter().enumerate() {
        let field = format!("context.pinned_files[{idx}]");
        validate_relative_confined_path(raw, &field)?;

        let normalized_raw = raw.replace('\\', "/");
        if contains_glob_meta(&normalized_raw) {
            let pat = glob::Pattern::new(&normalized_raw).map_err(|err| {
                HarnessError::InvalidConfig(format!("invalid glob in {field}: {err}"))
            })?;
            compiled_globs.push(pat);
        } else if resolve_confined_existing_file(workspace_root, raw, &field)?.is_some() {
            matched_rel_paths.insert(normalized_raw);
        }
    }

    if !compiled_globs.is_empty() {
        for entry in WalkDir::new(&canonical_root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                name != ".git" && name != "node_modules" && name != "target"
            })
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(&canonical_root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if compiled_globs.iter().any(|pat| pat.matches(&rel_str)) {
                matched_rel_paths.insert(rel_str);
            }
        }
    }

    let mut included_paths = Vec::new();
    let mut blocks = Vec::new();
    let mut total_bytes = 0usize;

    for rel in matched_rel_paths {
        if total_bytes >= PINNED_TOTAL_MAX_BYTES {
            break;
        }
        let Some(abs_path) =
            resolve_confined_existing_file(workspace_root, &rel, "context.pinned_files")?
        else {
            continue;
        };
        let remaining = PINNED_TOTAL_MAX_BYTES.saturating_sub(total_bytes);
        let budget = remaining.min(PINNED_FILE_MAX_BYTES);
        if budget == 0 {
            break;
        }
        let Ok(file) = fs::File::open(&abs_path) else {
            continue;
        };
        let mut buf = Vec::with_capacity(budget.min(4096));
        if file.take(budget as u64).read_to_end(&mut buf).is_err() {
            continue;
        }
        let snippet = match std::str::from_utf8(&buf) {
            Ok(valid) => valid,
            Err(err) if err.error_len().is_none() => {
                // 末尾マルチバイト UTF-8 の途中切断のみ有効な前方スライスを採用
                match std::str::from_utf8(&buf[..err.valid_up_to()]) {
                    Ok(valid) => valid,
                    Err(_) => continue,
                }
            }
            Err(_) => {
                // 真の不正 UTF-8 / バイナリファイルはスキップ
                continue;
            }
        };
        total_bytes += snippet.len();
        included_paths.push(rel.clone());
        blocks.push(format!("### {rel}\n{snippet}"));
    }

    Ok((included_paths, blocks.join("\n\n")))
}

fn contains_glob_meta(raw: &str) -> bool {
    raw.contains('*') || raw.contains('?') || raw.contains('[')
}

fn build_head_tail_excerpt(content: &str, max_bytes: u64, max_lines: u32) -> (String, String) {
    let lines: Vec<&str> = content.lines().collect();
    let max_lines_usize = (max_lines as usize).max(2);
    let half_lines = (max_lines_usize / 2).max(1);

    let (head_raw, tail_raw) = if lines.len() > max_lines_usize {
        let head_slice = lines[..half_lines].join("\n");
        let tail_slice = lines[lines.len() - half_lines..].join("\n");
        (head_slice, tail_slice)
    } else {
        let half_bytes = (max_bytes as usize / 2).max(64);
        let head_slice = truncate_bytes_utf8(content, half_bytes).to_owned();
        let tail_slice = truncate_tail_bytes_utf8(content, half_bytes).to_owned();
        (head_slice, tail_slice)
    };

    let half_byte_cap = (max_bytes as usize / 2).max(64);
    let head = truncate_bytes_utf8(&head_raw, half_byte_cap).to_owned();
    let tail = truncate_tail_bytes_utf8(&tail_raw, half_byte_cap).to_owned();
    (head, tail)
}

fn truncate_bytes_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate_tail_bytes_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn sanitize_path_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unknown".to_owned()
    } else if is_windows_reserved_device_name(&cleaned) {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

#[cfg(unix)]
fn restrict_dir_permissions(path: &Path) -> Result<(), HarnessError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|err| HarnessError::Io(format!("failed to chmod scratch dir: {err}")))
}

#[cfg(not(unix))]
fn restrict_dir_permissions(_path: &Path) -> Result<(), HarnessError> {
    Ok(())
}

#[cfg(unix)]
fn restrict_file_permissions(path: &Path) -> Result<(), HarnessError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|err| HarnessError::Io(format!("failed to chmod scratch file: {err}")))
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) -> Result<(), HarnessError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn パス要素サニタイズが危険文字を安全に置換する() {
        assert_eq!(sanitize_path_component("../ses/1"), "___ses_1");
        assert_eq!(sanitize_path_component(""), "unknown");
        assert_eq!(sanitize_path_component("call_123-abc"), "call_123-abc");
    }
}

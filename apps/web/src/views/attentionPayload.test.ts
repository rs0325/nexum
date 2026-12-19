import type { AttentionItem } from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import { extractAttentionDetails, formatStructuredValue } from "./attentionPayload";

function makeItem(overrides: Partial<AttentionItem>): AttentionItem {
  return {
    attention_id: "att_1",
    workspace_id: "ws_1",
    session_id: "sess_1",
    kind: "tool_approval",
    status: "pending",
    title: "Test attention",
    options: [],
    blocked_downstream_count: 0,
    created_at_ms: 1,
    ...overrides,
  };
}

describe("extractAttentionDetails", () => {
  it("clarification_question の Claude AskUserQuestion ペイロードは常に非表示にする", () => {
    const item = makeItem({
      kind: "clarification_question",
      title: "#252 水車: 流れのない海水で水車を回せるようにしますか？",
      description: "Question 1/3",
      payload_json: JSON.stringify({
        request_id: "req-1234",
        tool_name: "AskUserQuestion",
        question_index: 0,
        total_questions: 3,
        question: { header: "#252 水車", question: "流れのない海水で水車を回せるようにしますか？" },
      }),
    });
    expect(extractAttentionDetails(item)).toBeNull();
  });

  it("clarification_question の Codex requestUserInput ペイロードも非表示にする", () => {
    const item = makeItem({
      kind: "clarification_question",
      title: "デプロイ先",
      description: "どの環境へ反映しますか？",
      payload_json: JSON.stringify({
        request_method: "item/tool/requestUserInput",
        raw_id: "q_1",
        header: "デプロイ先",
        question: "どの環境へ反映しますか？",
        is_other: true,
        is_secret: false,
      }),
    });
    expect(extractAttentionDetails(item)).toBeNull();
  });

  it("secret_input と agent_task は常に非表示にする", () => {
    expect(
      extractAttentionDetails(
        makeItem({
          kind: "secret_input",
          payload_json: JSON.stringify({ prompt: "token", request_id: "r1" }),
        }),
      ),
    ).toBeNull();
    expect(
      extractAttentionDetails(
        makeItem({
          kind: "agent_task",
          payload_json: JSON.stringify({ non_blocking: true, internal: "x" }),
        }),
      ),
    ).toBeNull();
  });

  it("破損した JSON や非オブジェクトの payload_json はフェイルクローズで非表示にする", () => {
    expect(extractAttentionDetails(makeItem({ payload_json: "{invalid json" }))).toBeNull();
    expect(extractAttentionDetails(makeItem({ payload_json: "[\"a\", \"b\"]" }))).toBeNull();
    expect(extractAttentionDetails(makeItem({ payload_json: "\"raw string\"" }))).toBeNull();
  });

  it("Claude tool_approval では内部キーを除き、重複しない補足パラメータのみ構造化する", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "Approve tool: Bash (rm -rf dist)",
      description: "Command: rm -rf dist",
      payload_json: JSON.stringify({
        request_id: "req-secret-id",
        tool_name: "Bash",
        is_dangerous: true,
        input: {
          command: "rm -rf dist",
          timeout: 30000,
        },
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details).toEqual({
      dangerous: true,
      fields: [],
      blocks: [],
      extraParams: "timeout: 30000",
      hideRawJsonDescription: false,
    });
  });

  it("Codex コマンド実行承認ではフルコマンドと cwd を抽出し request_method や item_id を隠す", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "コマンド実行: cargo test --workspace",
      description: "Workspace test run",
      payload_json: JSON.stringify({
        request_method: "item/commandExecution/requestApproval",
        command: "cargo test --workspace",
        cwd: "/repo/app",
        dangerous: false,
        item_id: "item_99",
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details).toEqual({
      dangerous: false,
      fields: [{ labelKey: "cwd", value: "/repo/app", mono: true }],
      blocks: [{ labelKey: "command", content: "cargo test --workspace" }],
      extraParams: undefined,
      hideRawJsonDescription: false,
    });
  });

  it("Codex ファイル変更承認で grant_root がタイトルに既に含まれる場合は重複表示しない", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "ファイル変更の承認 (/repo/src)",
      payload_json: JSON.stringify({
        request_method: "item/fileChange/requestApproval",
        grant_root: "/repo/src",
        item_id: "item_42",
      }),
    });
    expect(extractAttentionDetails(item)).toBeNull();
  });

  it("Codex 追加権限承認では request_method を隠し権限構造を読みやすく整形する", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "追加権限の承認",
      payload_json: JSON.stringify({
        request_method: "item/permissions/requestApproval",
        permissions: {
          fileSystem: { write: ["/tmp/out"] },
          network: { enabled: true },
        },
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details?.blocks).toEqual([
      {
        labelKey: "permissions",
        content: "fileSystem:\n  write:\n    - /tmp/out\nnetwork:\n  enabled: true",
      },
    ]);
  });

  it("ACP ツール承認では toolCallId を隠し rawInput と locations を構造化する", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "Edit file",
      description: "Tool call 'tc_1' requires approval.",
      payload_json: JSON.stringify({
        toolCallId: "tc_1",
        title: "Edit file",
        kind: "edit",
        status: "pending",
        rawInput: { file_path: "src/app.ts", old_string: "a", new_string: "b" },
        locations: [{ path: "src/app.ts", line: 12 }],
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details).toEqual({
      dangerous: false,
      fields: [{ labelKey: "targetPath", value: "src/app.ts", mono: true }],
      blocks: [],
      extraParams: "old_string: a\nnew_string: b",
      hideRawJsonDescription: false,
    });
  });

  it("内蔵ハーネス tool_approval で description が生 JSON の場合は構造化詳細に置き換える", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "Approve tool: shell_exec",
      description: 'shell_exec {"command":"git status","cwd":"/repo"}',
      payload_json: JSON.stringify({
        call_id: "call_1",
        tool_name: "shell_exec",
        arguments: { command: "git status", cwd: "/repo" },
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details).toEqual({
      dangerous: false,
      fields: [{ labelKey: "cwd", value: "/repo", mono: true }],
      blocks: [{ labelKey: "command", content: "git status" }],
      extraParams: undefined,
      hideRawJsonDescription: true,
    });
  });

  it("DB MCP SQL 書込承認では profile_id / sql_sha256 を隠し、重複 SQL を二重表示しない", () => {
    const item = makeItem({
      kind: "tool_approval",
      title: "Approve SQL write on analytics",
      description: "UPDATE events SET processed = 1",
      payload_json: JSON.stringify({
        kind: "sql_write_approval",
        profile_id: "prof_1",
        profile_name: "analytics",
        sql: "UPDATE events SET processed = 1",
        sql_sha256: "deadbeef",
        classification: "DML",
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details).toEqual({
      dangerous: false,
      fields: [{ labelKey: "classification", value: "DML", mono: true }],
      blocks: [],
    });
  });

  it("lease_conflict では lease_id や target_id を隠しスコープ・待機順位・保持数のみ返す", () => {
    const item = makeItem({
      kind: "lease_conflict",
      title: "SSH lease conflict on build-box (ci@example.invalid)",
      payload_json: JSON.stringify({
        kind: "lease_conflict",
        lease_id: "lease_abc",
        target_id: "target_1",
        target_name: "build-box",
        os_user: "ci",
        scope: "exclusive",
        queue_position: 2,
        holder_lease_ids: ["lease_h1", "lease_h2"],
      }),
    });
    const details = extractAttentionDetails(item);
    expect(details).toEqual({
      dangerous: false,
      fields: [
        { labelKey: "scope", value: "exclusive", mono: true },
        { labelKey: "queuePosition", value: "#2", mono: true },
        { labelKey: "activeHolders", value: "2", count: 2 },
      ],
      blocks: [],
    });
  });

  it("stage_or_budget_gate では workflow_run_id を隠し予算や未重複ステージ名のみ返す", () => {
    const budget = extractAttentionDetails(
      makeItem({
        kind: "stage_or_budget_gate",
        title: "Budget limit reached",
        payload_json: JSON.stringify({ current: 1000, limit: 2000 }),
      }),
    );
    expect(budget?.fields).toEqual([{ labelKey: "budget", value: "1,000 / 2,000", mono: true }]);

    const stage = extractAttentionDetails(
      makeItem({
        kind: "stage_or_budget_gate",
        title: "Approval required",
        description: "Approve stage 'deploy' to continue workflow?",
        payload_json: JSON.stringify({ workflow_run_id: "run_999", stage_id: "deploy" }),
      }),
    );
    expect(stage).toBeNull();
  });

  it("formatStructuredValue は深い入れ子と長文を安全に丸める", () => {
    let nested: Record<string, unknown> = { leaf: "ok" };
    for (let i = 0; i < 10; i += 1) {
      nested = { child: nested };
    }
    const formatted = formatStructuredValue(nested);
    expect(formatted).toContain("…");

    const huge = formatStructuredValue({ body: "x".repeat(5_000) });
    expect(huge!.length).toBeLessThanOrEqual(4_001);
    expect(huge!.endsWith("…")).toBe(true);
  });
});

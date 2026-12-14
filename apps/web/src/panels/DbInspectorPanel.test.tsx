import type { AttentionItem, DbProfileRecord, DbSchemaSnapshot, SqlClassification } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import DbInspectorPanel, { CLASSIFY_DEBOUNCE_MS } from "./DbInspectorPanel";
import { dbProfile, deferred, lease, mountPanel, settle } from "./remoteTestSupport";

const waitDebounce = () =>
  act(async () => {
    await new Promise((resolve) => setTimeout(resolve, CLASSIFY_DEBOUNCE_MS + 30));
  });

const input = (label: string) => screen.getByLabelText(label) as HTMLInputElement;

function classify(sql: string): SqlClassification {
  return /^\s*select/i.test(sql)
    ? { kind: "read_only", statement_kind: "select" }
    : { kind: "write_gated", reason: "mutating_dml", statement_kinds: ["delete"] };
}

function sqlApproval(overrides: Partial<AttentionItem> = {}): AttentionItem {
  return {
    attention_id: "att-1",
    workspace_id: "w1",
    session_id: "db-inspector",
    kind: "tool_approval",
    status: "pending",
    title: "Approve SQL write",
    payload_json: JSON.stringify({ kind: "sql_write_approval" }),
    options: [
      { option_id: "approve", label: "Approve once", tone: "approve_once" },
      { option_id: "deny", label: "Deny", tone: "deny" },
    ],
    blocked_downstream_count: 0,
    created_at_ms: 1,
    ...overrides,
  };
}

const pendingOutcome = {
  status: "approval_pending",
  attention_id: "att-1",
  classification: classify("DELETE"),
  sql_sha256: "abc123",
};

describe("DbInspectorPanel", () => {
  afterEach(cleanup);

  it("プロファイルを作成し、パスワードは送信時に入力欄から消してストア・DOM に残さない", async () => {
    const created = deferred<DbProfileRecord>();
    const { store, callsOf } = await mountPanel(
      { "db.profile.list": () => ({ profiles: [] }), "db.profile.create": () => created.promise },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "プロファイルを追加" }));
    const form = screen.getByRole("form", { name: "プロファイルを追加" });
    fireEvent.change(input("名前"), { target: { value: "main" } });
    fireEvent.change(input("ホスト"), { target: { value: "db.internal" } });
    fireEvent.change(input("データベース"), { target: { value: "app" } });
    const password = input("パスワード");
    expect(password.type).toBe("password");
    expect(password.autocomplete).toBe("off");
    fireEvent.change(password, { target: { value: "pg-p@ss" } });
    fireEvent.submit(form);
    // RPC の完了を待たずに消す。
    expect(password.value).toBe("");
    expect(callsOf("db.profile.create")).toEqual([
      expect.objectContaining({
        workspace_id: "w1",
        engine: "postgres",
        host: "db.internal",
        port: 5432,
        database_name: "app",
        password: "pg-p@ss",
        tunnel: { kind: "direct" },
        read_only_mode: true,
      }),
    ]);
    await act(async () => created.resolve(dbProfile("p1", { name: "main", password_keyring_ref: "kr:p1" })));
    expect(store.getState().dbProfilesByWorkspace.w1.map((p) => p.profile_id)).toEqual(["p1"]);
    expect(JSON.stringify(store.getState())).not.toContain("pg-p@ss");
    expect(document.body.innerHTML).not.toContain("pg-p@ss");
  });

  it("SQLite のパスはワークスペースのルートから SQLite フィルタ付きで参照できる", async () => {
    const invoke = vi.fn(async () => ({ canceled: false, path: "/w/data/app.sqlite" }));
    window.__TAURI_INTERNALS__ = { invoke } as unknown as TauriInternals;
    try {
      const { callsOf } = await mountPanel(
        { "db.profile.list": () => ({ profiles: [] }), "db.profile.create": () => dbProfile("p1") },
        <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
      );
      fireEvent.click(screen.getByRole("button", { name: "プロファイルを追加" }));
      const form = screen.getByRole("form", { name: "プロファイルを追加" });
      fireEvent.change(input("名前"), { target: { value: "local" } });
      fireEvent.change(input("エンジン"), { target: { value: "sqlite" } });
      fireEvent.click(screen.getByRole("button", { name: "SQLite ファイルのパスを参照" }));
      await settle();
      expect(invoke).toHaveBeenCalledWith("desktop_pick_file", {
        title: "ファイルを選択",
        defaultPath: "/w",
        filters: [{ name: "SQLite Database", extensions: ["sqlite", "db", "sqlite3"] }],
      });
      expect(input("SQLite ファイルのパス").value).toBe("/w/data/app.sqlite");
      fireEvent.submit(form);
      expect(callsOf("db.profile.create")).toEqual([expect.objectContaining({ engine: "sqlite", sqlite_path: "/w/data/app.sqlite" })]);
    } finally {
      delete window.__TAURI_INTERNALS__;
    }
  });

  it("入力中の SQL をデバウンスして判定し、READ-ONLY / WRITE-GATED のピルを切り替える", async () => {
    const { callsOf } = await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [dbProfile("p1")] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
    );
    const sql = screen.getByRole("textbox", { name: "SQL" });
    fireEvent.change(sql, { target: { value: "SEL" } });
    fireEvent.change(sql, { target: { value: "SELECT 1" } });
    await waitDebounce();
    expect(callsOf("db.classify_sql")).toEqual([{ engine: "postgres", sql: "SELECT 1" }]);
    const pill = () => document.querySelector(".rp-pill") as HTMLElement;
    expect(pill().dataset.kind).toBe("read_only");
    expect(pill().textContent).toBe("READ-ONLY");

    fireEvent.change(sql, { target: { value: "DELETE FROM users" } });
    expect(document.querySelector(".rp-pill")).toBeNull();
    await waitDebounce();
    expect(pill().dataset.kind).toBe("write_gated");
    expect(pill().textContent).toBe("WRITE-GATED: 要承認 · データ変更");
  });

  it("ApprovalPending では承認待ちカードを出し、Attention Inbox へ遷移できる", async () => {
    const onOpenInbox = vi.fn();
    const { callsOf } = await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [dbProfile("p1")] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
        "db.query": () => ({
          status: "approval_pending",
          attention_id: "att-1",
          classification: classify("DELETE"),
          sql_sha256: "abc123",
        }),
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={onOpenInbox} />,
    );
    fireEvent.change(screen.getByRole("textbox", { name: "SQL" }), { target: { value: "DELETE FROM users" } });
    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    expect(callsOf("db.query")).toEqual([{ profile_id: "p1", sql: "DELETE FROM users", max_rows: 500 }]);
    const card = document.querySelector('[data-approval-pending="att-1"]') as HTMLElement;
    expect(card.textContent).toContain("承認待ち");
    fireEvent.click(within(card).getByRole("button", { name: "Inbox で承認" }));
    expect(onOpenInbox).toHaveBeenCalledWith("att-1");
  });

  it("承認された SQL を approval_attention_id 付きで 1 回だけ再実行し、結果を表示する", async () => {
    const { callsOf, emit } = await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [dbProfile("p1")] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
        "db.query": (params) =>
          (params as { approval_attention_id?: string }).approval_attention_id
            ? { status: "executed", columns: [], rows: [], rows_affected: 3, truncated: false, elapsed_ms: 4 }
            : pendingOutcome,
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={() => {}} />,
    );
    fireEvent.change(screen.getByRole("textbox", { name: "SQL" }), { target: { value: "DELETE FROM users" } });
    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    emit({ type: "attention_created", item: sqlApproval() });
    expect(document.querySelector('[data-approval-pending="att-1"]')).toBeTruthy();

    emit({ type: "attention_updated", item: sqlApproval({ status: "resolved", resolution_summary: "approved" }) });
    const granted = document.querySelector('[data-approval-granted="att-1"]') as HTMLElement;
    fireEvent.click(within(granted).getByRole("button", { name: "承認済みの SQL を実行" }));
    await settle();
    expect(callsOf("db.query")).toEqual([
      { profile_id: "p1", sql: "DELETE FROM users", max_rows: 500 },
      { profile_id: "p1", sql: "DELETE FROM users", max_rows: 500, approval_attention_id: "att-1" },
    ]);
    expect(screen.getByText(/影響行数 3/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    expect(callsOf("db.query")[2]).toEqual({ profile_id: "p1", sql: "DELETE FROM users", max_rows: 500 });
  });

  it("SQL 編集・拒否で古い承認を破棄し、approval_attention_id を送らない", async () => {
    const { callsOf, emit } = await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [dbProfile("p1")] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
        "db.query": () => pendingOutcome,
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={() => {}} />,
    );
    const textbox = screen.getByRole("textbox", { name: "SQL" });
    fireEvent.change(textbox, { target: { value: "DELETE FROM users" } });
    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    fireEvent.change(textbox, { target: { value: "DELETE FROM users WHERE id = 1" } });
    emit({ type: "attention_created", item: sqlApproval({ status: "resolved", resolution_summary: "approved" }) });
    expect(document.querySelector('[data-approval-granted="att-1"]')).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    expect(callsOf("db.query")[1]).toEqual({ profile_id: "p1", sql: "DELETE FROM users WHERE id = 1", max_rows: 500 });

    emit({ type: "attention_updated", item: sqlApproval({ status: "resolved", resolution_summary: "denied" }) });
    expect(document.querySelector('[data-approval-rejected="att-1"]')).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    expect(callsOf("db.query")[2]).toEqual({ profile_id: "p1", sql: "DELETE FROM users WHERE id = 1", max_rows: 500 });
  });

  it("スキーマツリーと実行結果（切り詰め警告・経過時間・影響行数）を表示する", async () => {
    await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [dbProfile("p1")] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
        "db.inspect_schema": () => ({
          profile_id: "p1",
          engine: "postgres",
          inspected_at_ms: 1,
          tables: [
            {
              schema: "public",
              name: "users",
              columns: [
                { name: "id", data_type: "int8", nullable: false, is_primary_key: true },
                { name: "org_id", data_type: "int8", nullable: true, is_primary_key: false },
              ],
              foreign_keys: [{ columns: ["org_id"], referenced_table: "orgs", referenced_columns: ["id"] }],
              indexes: [{ name: "users_org_idx", columns: ["org_id"], unique: false }],
            },
          ],
        }),
        "db.query": () => ({
          status: "executed",
          columns: [{ name: "id", data_type: "int8", nullable: false, is_primary_key: true }],
          rows: [[1], [null]],
          rows_affected: 2,
          truncated: true,
          elapsed_ms: 12,
        }),
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "スキーマ取得" }));
    await settle();
    const table = document.querySelector('[data-table="public.users"]') as HTMLElement;
    expect(table.textContent).toContain("id int8 NOT NULL");
    expect(table.textContent).toContain("PK");
    expect(table.textContent).toContain("FK (org_id) → orgs (id)");
    expect(table.textContent).toContain("INDEX users_org_idx (org_id)");

    fireEvent.change(screen.getByRole("textbox", { name: "SQL" }), { target: { value: "SELECT id FROM users" } });
    fireEvent.click(screen.getByRole("button", { name: "実行" }));
    await settle();
    expect(screen.getByText("12 ms · 影響行数 2")).toBeTruthy();
    expect(screen.getByRole("note").textContent).toContain("500 行を超えたため切り詰めました");
    expect(screen.getByText("NULL")).toBeTruthy();
  });

  const viaLease = dbProfile("p1", {
    tunnel: { kind: "via_ssh_lease", target_id: "t1", os_user: "deploy", scope: "*", remote_host: "127.0.0.1", remote_port: 5432 },
  });
  const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;
  const schema = (id: string, table: string): DbSchemaSnapshot => ({
    profile_id: id,
    engine: "postgres",
    inspected_at_ms: 1,
    tables: [{ name: table, columns: [], foreign_keys: [], indexes: [] }],
  });

  it("SSH リース経由のプロファイルは保持中リースのトークンを添え、未保持ならスキーマ取得・実行を無効にする", async () => {
    const { callsOf, emit } = await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [viaLease] }),
        "lease.list": () => ({ leases: [] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
        "db.inspect_schema": () => schema("p1", "users"),
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
    );
    fireEvent.change(screen.getByRole("textbox", { name: "SQL" }), { target: { value: "SELECT 1" } });
    expect(button("スキーマ取得").disabled).toBe(true);
    expect(button("実行").disabled).toBe(true);

    emit({ type: "lease_updated", lease: lease("l1", { lease_epoch: 7 }) });
    expect(button("実行").disabled).toBe(false);
    fireEvent.click(button("スキーマ取得"));
    await settle();
    expect(callsOf("db.inspect_schema")).toEqual([{ profile_id: "p1", lease_token: { lease_id: "l1", lease_epoch: 7 } }]);
  });

  it("プロファイル切替後に届いた旧プロファイルの応答・エラーを破棄し、新プロファイルの操作を待たせない", async () => {
    const staleSchema = deferred<DbSchemaSnapshot>();
    const staleQuery = deferred<never>();
    const { callsOf } = await mountPanel(
      {
        "db.profile.list": () => ({ profiles: [dbProfile("p1"), dbProfile("p2")] }),
        "db.classify_sql": (params) => classify((params as { sql: string }).sql),
        "db.inspect_schema": (params) =>
          (params as { profile_id: string }).profile_id === "p1" ? staleSchema.promise : schema("p2", "fresh"),
        "db.query": () => staleQuery.promise,
      },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
    );
    fireEvent.change(screen.getByRole("textbox", { name: "SQL" }), { target: { value: "SELECT 1" } });
    fireEvent.click(button("スキーマ取得"));
    fireEvent.click(button("実行"));
    expect(button("スキーマ取得").disabled).toBe(true);

    fireEvent.click(document.querySelector('[data-profile-id="p2"] input') as HTMLInputElement);
    await settle();
    expect(button("スキーマ取得").disabled).toBe(false);
    expect(button("実行").disabled).toBe(false);
    fireEvent.click(button("スキーマ取得"));
    await settle();
    expect(callsOf("db.inspect_schema")).toEqual([{ profile_id: "p1" }, { profile_id: "p2" }]);

    await act(async () => {
      staleSchema.resolve(schema("p1", "stale"));
      staleQuery.reject(new Error("old failure"));
    });
    expect(document.querySelector('[data-table="fresh"]')).toBeTruthy();
    expect(document.querySelector('[data-table="stale"]')).toBeNull();
    expect(screen.queryByText("old failure")).toBeNull();
  });

  it("範囲外のポートはフォームエラーにして送信しない", async () => {
    const { callsOf } = await mountPanel(
      { "db.profile.list": () => ({ profiles: [] }) },
      <DbInspectorPanel workspaceId="w1" onOpenInbox={vi.fn()} />,
    );
    fireEvent.click(button("プロファイルを追加"));
    const form = screen.getByRole("form", { name: "プロファイルを追加" });
    fireEvent.change(input("ポート"), { target: { value: "70000" } });
    fireEvent.change(input("パスワード"), { target: { value: "secret" } });
    fireEvent.submit(form);
    expect(within(form).getByRole("alert").textContent).toBe("ポートは 1〜65535 の整数で指定してください。");
    expect(input("パスワード").value).toBe("");

    fireEvent.change(input("ポート"), { target: { value: "5432" } });
    fireEvent.change(screen.getByLabelText("接続経路"), { target: { value: "via_ssh_lease" } });
    fireEvent.change(input("リモート側ポート"), { target: { value: "0" } });
    fireEvent.submit(form);
    expect(within(form).getByRole("alert")).toBeTruthy();
    expect(callsOf("db.profile.create")).toEqual([]);
  });
});

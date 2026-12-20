import type { DriverDescriptor, GlossaryEntryRecord, GlossarySettings } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import GlossaryModal from "./GlossaryModal";
import { glossaryStoreFor, type GlossaryModalRequest } from "./glossaryStore";

const SETTINGS: GlossarySettings = {
  annotations_enabled: true,
  highlight_unknown_acronyms: true,
  auto_extract_conversation: true,
  agent_enabled: false,
  auto_cache: true,
  max_context_chars: 300,
  timeout_secs: 25,
  updated_at_ms: 1,
};

function driver(driverId: string, authLayer: DriverDescriptor["capabilities"]["auth_layer"]): DriverDescriptor {
  return {
    driver_id: driverId,
    display_name: driverId.toUpperCase(),
    capabilities: {
      supports_streaming: true,
      supports_native_resume: false,
      supports_fork_session: false,
      supports_cancel: true,
      supports_remote_target: false,
      supports_mid_turn_steer: false,
      auth_layer: authLayer,
    },
    availability: { available: true },
  };
}

function entry(overrides: Partial<GlossaryEntryRecord>): GlossaryEntryRecord {
  return {
    entry_id: "e1",
    scope: "workspace",
    workspace_id: "w1",
    term: "DRP",
    term_key: "DRP",
    aliases: [],
    summary: "災害復旧計画。",
    category: "architecture",
    extra_senses: [],
    source: "manual",
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

const ENTRIES = [
  entry({}),
  entry({ entry_id: "e2", term: "SLO", term_key: "SLO", summary: "サービスレベル目標。", source: "agent_cache" }),
  entry({ entry_id: "g1", scope: "global", workspace_id: undefined, term: "KPI", term_key: "KPI", summary: "重要業績評価指標。" }),
];

async function renderModal(request: GlossaryModalRequest = { tab: "settings" }, failTerm?: string) {
  const calls: { method: string; params: unknown }[] = [];
  let seq = 0;
  const handlers: Record<string, (params: never) => unknown> = {
    "workspace.list": () => ({
      workspaces: [{ workspace_id: "w1", name: "Alpha", root_path: "/w", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 }],
    }),
    "driver.list": () => ({ drivers: [driver("plan-cli", "plan_cli"), driver("nexum-harness", "api_key_or_iam")] }),
    "session.list": () => ({ sessions: [] }),
    "attention.list": () => ({ items: [] }),
    "pty.list": () => ({ ptys: [] }),
    "glossary.settings.get": () => SETTINGS,
    "glossary.settings.update": (params: object) => ({ ...SETTINGS, ...(params as object), updated_at_ms: 2 }),
    "glossary.list": () => ({ entries: ENTRIES }),
    "glossary.upsert": (params: Record<string, unknown>) => {
      if (params.term === failTerm) throw new Error("upsert rejected");
      return {
      entry: entry({ ...(params as Partial<GlossaryEntryRecord>), entry_id: `n${(seq += 1)}`, term_key: String(params.term) }),
      };
    },
    "glossary.delete": () => ({ deleted: true }),
  };
  const rpc = (async (method: string, params?: never) => {
    calls.push({ method, params });
    return handlers[method]?.(params as never);
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "1.2", current_seq_id: 1 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const onClose = vi.fn();
  const view = render(
    <CoreProvider value={{ store, connection: { callRpc: rpc } as unknown as DaemonConnection }}>
      <GlossaryModal request={request} onClose={onClose} />
    </CoreProvider>,
  );
  await act(async () => {});
  const callsOf = (method: string) => calls.filter((call) => call.method === method).map((call) => call.params);
  return { view, onClose, callsOf };
}

function importFile(content: string) {
  const file = new File([content], "glossary.json", { type: "application/json" });
  fireEvent.change(screen.getByTestId("glossary-import-input"), { target: { files: [file] } });
}

describe("GlossaryModal", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("3 タブを切り替え、内部ルートに検出用属性を持つ", async () => {
    const { view } = await renderModal();
    expect(view.container.querySelector("[data-glossary-modal-root]")).toBeTruthy();
    expect(screen.getByRole("dialog", { name: "略語・専門用語アシスト" })).toBeTruthy();
    const tab = (name: string) => screen.getByRole("tab", { name });
    expect(tab("アシスト・専用エージェント設定").getAttribute("aria-selected")).toBe("true");
    expect(await screen.findByLabelText(/略語ハイライトを有効にする/)).toBeTruthy();

    fireEvent.click(tab("カスタム辞書・キャッシュ"));
    expect(tab("カスタム辞書・キャッシュ").getAttribute("aria-selected")).toBe("true");
    expect(await screen.findByText("DRP")).toBeTruthy();

    fireEvent.click(tab("内蔵辞書プレビュー"));
    expect(await screen.findByRole("searchbox", { name: /内蔵辞書（約 \d+ 語）を検索/ })).toBeTruthy();
  });

  it("設定を保存し、内蔵ハーネス以外のドライバーでは harness_name を送らない", async () => {
    const { callsOf } = await renderModal();
    fireEvent.click(await screen.findByLabelText(/専用エージェントで詳しく調べる/));
    const driverSelect = screen.getByLabelText("使用するドライバー");
    expect(within(driverSelect).getByRole("option", { name: "PLAN-CLI · 定額 CLI" })).toBeTruthy();
    fireEvent.change(driverSelect, { target: { value: "nexum-harness" } });
    expect(screen.getByText("APIキー / IAM (内蔵ハーネス)", { selector: ".nx-glossary-badge" })).toBeTruthy();
    const harness = screen.getByLabelText("内蔵ハーネス設定名") as HTMLInputElement;
    expect(harness.disabled).toBe(false);
    fireEvent.change(harness, { target: { value: "default" } });
    fireEvent.change(screen.getByLabelText(/最大文字数/), { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました。");
    expect(callsOf("glossary.settings.update")[0]).toMatchObject({
      agent_enabled: true,
      driver_id: "nexum-harness",
      harness_name: "default",
      max_context_chars: 80,
    });

    fireEvent.change(driverSelect, { target: { value: "plan-cli" } });
    expect(harness.disabled).toBe(true);
    expect(harness.value).toBe("");
    fireEvent.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(() => expect(callsOf("glossary.settings.update")).toHaveLength(2));
    const second = callsOf("glossary.settings.update")[1] as Record<string, unknown>;
    expect(second.driver_id).toBe("plan-cli");
    expect(second.harness_name).toBeUndefined();
  });

  it("カスタム辞書を検索・追加・編集・削除し、AI キャッシュを手動定義として確定する", async () => {
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const { callsOf } = await renderModal({ tab: "custom" });
    await screen.findByText("DRP");
    expect(screen.queryByText("KPI")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "グローバル辞書" }));
    expect(screen.getByText("KPI")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "ワークスペース辞書 (Alpha)" }));

    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "サービス" } });
    expect(screen.queryByText("DRP")).toBeNull();
    expect(screen.getByText("SLO")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "手動定義として確定" }));
    await waitFor(() => expect(callsOf("glossary.upsert")).toHaveLength(1));
    expect(callsOf("glossary.upsert")[0]).toMatchObject({ term: "SLO", scope: "workspace", workspace_id: "w1", source: "manual" });
    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "" } });

    fireEvent.click(screen.getByRole("button", { name: "用語を追加" }));
    fireEvent.change(screen.getByLabelText("略語・用語"), { target: { value: "MTTR" } });
    fireEvent.change(screen.getByLabelText("簡潔な解説"), { target: { value: "平均復旧時間。" } });
    fireEvent.change(screen.getByLabelText("別表記（カンマ区切り・任意）"), { target: { value: "mttr, 復旧時間" } });
    fireEvent.click(screen.getByRole("button", { name: "辞書に保存" }));
    await screen.findByText("MTTR");
    expect(callsOf("glossary.upsert")[1]).toMatchObject({ term: "MTTR", aliases: ["mttr", "復旧時間"], source: "manual" });

    const drpRow = screen.getByText("DRP").closest("li")!;
    fireEvent.click(within(drpRow).getByRole("button", { name: "編集" }));
    expect((screen.getByLabelText("略語・用語") as HTMLInputElement).readOnly).toBe(true);
    fireEvent.change(screen.getByLabelText("簡潔な解説"), { target: { value: "改訂版" } });
    fireEvent.click(screen.getByRole("button", { name: "辞書に保存" }));
    await waitFor(() => expect(callsOf("glossary.upsert")).toHaveLength(3));
    expect(callsOf("glossary.upsert")[2]).toMatchObject({ term: "DRP", summary: "改訂版" });

    const deleteRow = (await screen.findByText("MTTR")).closest("li")!;
    fireEvent.click(within(deleteRow).getByRole("button", { name: "削除" }));
    await waitFor(() => expect(callsOf("glossary.delete")).toHaveLength(1));
    expect(window.confirm).toHaveBeenCalledWith("用語「MTTR」を辞書から削除しますか？");
  });

  it("JSON インポートは上限超過・不正形式を拒否し、正しい内容だけを順に保存する", async () => {
    const { callsOf } = await renderModal({ tab: "custom" });
    await screen.findByText("DRP");
    const tooMany = JSON.stringify(Array.from({ length: 2001 }, (_, i) => ({ term: `T${i}`, summary: "x" })));
    importFile(tooMany);
    expect(await screen.findByText("JSON 形式が不正か、上限（1 MiB / 2,000 件・各項目の文字数や件数）を超えています。")).toBeTruthy();
    importFile('[{"term": "X"}]');
    await screen.findByText("JSON 形式が不正か、上限（1 MiB / 2,000 件・各項目の文字数や件数）を超えています。");
    importFile("x".repeat(1024 * 1024 + 1));
    await screen.findByText("JSON 形式が不正か、上限（1 MiB / 2,000 件・各項目の文字数や件数）を超えています。");
    expect(callsOf("glossary.upsert")).toHaveLength(0);

    importFile(JSON.stringify({ entries: [{ term: "RTO", summary: "目標復旧時間。", category: "nope" }, { term: "RPO", summary: "目標復旧時点。" }] }));
    expect(await screen.findByText("2 件の用語をインポートしました。")).toBeTruthy();
    expect(callsOf("glossary.upsert")).toEqual([
      expect.objectContaining({ term: "RTO", category: "custom", source: "imported", scope: "workspace", workspace_id: "w1" }),
      expect.objectContaining({ term: "RPO", source: "imported" }),
    ]);
  });

  it("JSON インポートはサーバー側の文字数・件数制約を事前に検証し、1 件でも違反があれば何も保存しない", async () => {
    const { callsOf } = await renderModal({ tab: "custom" });
    await screen.findByText("DRP");
    const invalid = [
      { term: "RTO", summary: "目標復旧時間。", aliases: ["rto", " "] },
      { term: "RTO", summary: "目標復旧時間。", aliases: Array.from({ length: 13 }, (_, i) => `a${i}`) },
      { term: "RTO", summary: "目標復旧時間。", aliases: ["a".repeat(33)] },
      { term: "T".repeat(33), summary: "長すぎる用語。" },
      { term: "R\u0007TO", summary: "制御文字入り。" },
      { term: "RTO", summary: "x".repeat(601) },
      { term: "RTO", summary: "目標復旧時間。", expansion: "e".repeat(161) },
      { term: "RTO", summary: "目標復旧時間。", context_note: "n".repeat(301) },
      { term: "RTO", summary: "目標復旧時間。", extra_senses: Array.from({ length: 7 }, () => ({ summary: "s" })) },
    ];
    for (const item of invalid) {
      importFile(JSON.stringify([{ term: "OK", summary: "正常。" }, item]));
      await screen.findByText("JSON 形式が不正か、上限（1 MiB / 2,000 件・各項目の文字数や件数）を超えています。");
    }
    expect(callsOf("glossary.upsert")).toHaveLength(0);

    const limits = { term: "T".repeat(32), summary: "x".repeat(600), aliases: Array.from({ length: 12 }, (_, i) => `a${i}`) };
    importFile(JSON.stringify([limits]));
    expect(await screen.findByText("1 件の用語をインポートしました。")).toBeTruthy();
    expect(callsOf("glossary.upsert")[0]).toMatchObject({ term: limits.term, aliases: limits.aliases });
  });

  it("JSON インポートの途中で保存に失敗したら、取り込み済み件数と失敗した用語を示して中断する", async () => {
    const { callsOf } = await renderModal({ tab: "custom" }, "RPO");
    await screen.findByText("DRP");
    importFile(
      JSON.stringify([
        { term: "RTO", summary: "目標復旧時間。" },
        { term: "RPO", summary: "目標復旧時点。" },
        { term: "MTTR", summary: "平均復旧時間。" },
      ]),
    );
    expect(await screen.findByText("3 件中 1 件を取り込んだ後、「RPO」の保存に失敗したため中断しました。")).toBeTruthy();
    expect(screen.getByText("upsert rejected")).toBeTruthy();
    expect(callsOf("glossary.upsert").map((params) => (params as { term: string }).term)).toEqual(["RTO", "RPO"]);
  });

  it("内蔵辞書を日英・カテゴリで検索し、ワークスペース辞書へコピーして編集できる", async () => {
    await renderModal({ tab: "builtin" });
    const search = await screen.findByRole("searchbox");
    fireEvent.change(search, { target: { value: "Continuous Integration" } });
    const ciRow = (await screen.findByText("CI", { selector: "strong" })).closest("li")!;
    expect(ciRow.textContent).toContain("継続的インテグレーション");

    fireEvent.click(screen.getByRole("button", { name: "セキュリティ・認証" }));
    expect(screen.getByText("該当する用語はありません。")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "全カテゴリ" }));

    fireEvent.click(within(screen.getByText("CI", { selector: "strong" }).closest("li")!).getByRole("button", { name: "ワークスペース辞書へコピーして編集" }));
    expect(screen.getByRole("tab", { name: "カスタム辞書・キャッシュ" }).getAttribute("aria-selected")).toBe("true");
    expect((screen.getByLabelText("略語・用語") as HTMLInputElement).value).toBe("CI");
    expect((screen.getByLabelText("簡潔な解説") as HTMLTextAreaElement).value).not.toBe("");
  });

  it("用語付きの起動要求では辞書タブの追加フォームへ事前入力する", async () => {
    await renderModal({ tab: "custom", term: "F4" });
    expect((await screen.findByLabelText("略語・用語") as HTMLInputElement).value).toBe("F4");
  });

  it("4 スコープ（プロジェクト・セッション含む）切替とスコープ間インポート（skip / overwrite）を実行できる", async () => {
    const calls: { method: string; params: unknown }[] = [];
    const projEntry = entry({
      entry_id: "p1",
      scope: "project",
      project_id: "prj-1",
      workspace_id: undefined,
      term: "ECS",
      term_key: "ECS",
      summary: "Amazon ECS。",
      category: "cloud_infra",
    });
    const sessEntry = entry({
      entry_id: "s1",
      scope: "session",
      session_id: "ses-1",
      workspace_id: undefined,
      term: "EKS",
      term_key: "EKS",
      summary: "Amazon EKS。",
      category: "cloud_infra",
    });
    const handlers: Record<string, (params: never) => unknown> = {
      "workspace.list": () => ({
        workspaces: [{ workspace_id: "w1", name: "Alpha", root_path: "/w", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 }],
      }),
      "project.list": () => ({
        projects: [{ project_id: "prj-1", name: "CoreProj", sort_order: 0, is_collapsed: false, created_at_ms: 1, updated_at_ms: 1 }],
      }),
      "driver.list": () => ({ drivers: [] }),
      "session.list": () => ({
        sessions: [
          {
            session_id: "ses-1",
            workspace_id: "w1",
            driver_id: "mock",
            title: "Session One",
            status: "idle",
            target: { kind: "local", working_dir: "/w" },
            created_at_ms: 1,
            updated_at_ms: 1,
          },
        ],
      }),
      "attention.list": () => ({ items: [] }),
      "pty.list": () => ({ ptys: [] }),
      "glossary.settings.get": () => SETTINGS,
      "glossary.list": (params: { scope?: string }) => {
        if (params?.scope === "global") return { entries: [ENTRIES[2]] };
        if (params?.scope === "project") return { entries: [projEntry] };
        return { entries: [...ENTRIES, projEntry, sessEntry] };
      },
      "glossary.import_scope": (params: { conflict_policy: string }) =>
        params.conflict_policy === "overwrite"
          ? { imported_count: 0, overwritten_count: 1, skipped_count: 0 }
          : { imported_count: 1, overwritten_count: 0, skipped_count: 0 },
    };
    const rpc = (async (method: string, params?: never) => {
      calls.push({ method, params });
      return handlers[method]?.(params as never);
    }) as RpcCaller;
    const store = new CoreStore(rpc);
    store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "1.5", current_seq_id: 1 } });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    render(
      <CoreProvider value={{ store, connection: { callRpc: rpc } as unknown as DaemonConnection }}>
        <GlossaryModal request={{ tab: "custom" }} onClose={() => {}} />
      </CoreProvider>,
    );
    await screen.findByText("DRP");

    fireEvent.click(screen.getByRole("button", { name: "プロジェクト" }));
    expect(await screen.findByText("ECS")).toBeTruthy();
    expect(screen.getByText("クラウド・インフラ")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "セッション" }));
    expect(await screen.findByText("EKS")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "別スコープから取り込む" }));
    const panel = await screen.findByRole("region", { name: "別スコープから取り込む" });
    await within(panel).findByText("KPI");
    fireEvent.click(within(panel).getByRole("button", { name: "取り込みを実行" }));
    expect(await screen.findByText("1 件追加・0 件上書き・0 件スキップしました。")).toBeTruthy();
    expect(calls.filter((c) => c.method === "glossary.import_scope")[0]?.params).toEqual({
      source: { scope: "global" },
      target: { scope: "session", session_id: "ses-1" },
      entry_ids: undefined,
      conflict_policy: "skip",
    });

    fireEvent.click(screen.getByRole("button", { name: "別スコープから取り込む" }));
    const panel2 = await screen.findByRole("region", { name: "別スコープから取り込む" });
    await within(panel2).findByText("KPI");
    fireEvent.change(within(panel2).getByLabelText("競合時の扱い"), { target: { value: "overwrite" } });
    fireEvent.click(within(panel2).getByRole("button", { name: "取り込みを実行" }));
    expect(await screen.findByText("0 件追加・1 件上書き・0 件スキップしました。")).toBeTruthy();
    expect(calls.filter((c) => c.method === "glossary.import_scope")[1]?.params).toEqual({
      source: { scope: "global" },
      target: { scope: "session", session_id: "ses-1" },
      entry_ids: undefined,
      conflict_policy: "overwrite",
    });
  });

  it("ScopeImportPanel は読込中の送信を抑止し、宛先切替で選択とエラーをリセットし、listScope 失敗をエラー表示する", async () => {
    const calls: { method: string; params: unknown }[] = [];
    let resolveProjectList!: (value: { entries: GlossaryEntryRecord[] }) => void;
    let importFailOnce = true;
    const projEntry = entry({
      entry_id: "p1",
      scope: "project",
      project_id: "prj-1",
      workspace_id: undefined,
      term: "ECS",
      term_key: "ECS",
      summary: "Amazon ECS。",
      category: "cloud_infra",
    });
    const handlers: Record<string, (params: never) => unknown> = {
      "workspace.list": () => ({
        workspaces: [{ workspace_id: "w1", name: "Alpha", root_path: "/w", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 }],
      }),
      "project.list": () => ({
        projects: [{ project_id: "prj-1", name: "CoreProj", sort_order: 0, is_collapsed: false, created_at_ms: 1, updated_at_ms: 1 }],
      }),
      "driver.list": () => ({ drivers: [] }),
      "session.list": () => ({
        sessions: [
          {
            session_id: "ses-1",
            workspace_id: "w1",
            driver_id: "mock",
            title: "Session One",
            status: "idle",
            target: { kind: "local", working_dir: "/w" },
            created_at_ms: 1,
            updated_at_ms: 1,
          },
        ],
      }),
      "attention.list": () => ({ items: [] }),
      "pty.list": () => ({ ptys: [] }),
      "glossary.settings.get": () => SETTINGS,
      "glossary.list": (params: { scope?: string }) => {
        if (params?.scope === "global") return { entries: [ENTRIES[2]] };
        if (params?.scope === "project") {
          return new Promise((resolve) => {
            resolveProjectList = resolve;
          });
        }
        if (params?.scope === "session") {
          return Promise.reject(new Error("session scope read failed"));
        }
        return { entries: ENTRIES };
      },
      "glossary.import_scope": () => {
        if (importFailOnce) {
          importFailOnce = false;
          throw new Error("import failed");
        }
        return { imported_count: 1, overwritten_count: 0, skipped_count: 0 };
      },
    };
    const rpc = (async (method: string, params?: never) => {
      calls.push({ method, params });
      return handlers[method]?.(params as never);
    }) as RpcCaller;
    const store = new CoreStore(rpc);
    store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "1.5", current_seq_id: 1 } });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const connection = { callRpc: rpc } as unknown as DaemonConnection;
    const view = render(
      <CoreProvider value={{ store, connection }}>
        <GlossaryModal request={{ tab: "custom" }} onClose={() => {}} />
      </CoreProvider>,
    );
    await screen.findByText("DRP");

    fireEvent.click(screen.getByRole("button", { name: "別スコープから取り込む" }));
    const panel = await screen.findByRole("region", { name: "別スコープから取り込む" });
    await within(panel).findByText("KPI");

    // 1. まずインポート失敗でエラー表示させた上で、宛先切替でエラー解除 & 選択リセットを確認
    const kpiCheckbox = within(panel).getByRole("checkbox", { name: /KPI/ }) as HTMLInputElement;
    fireEvent.click(within(panel).getByRole("button", { name: "取り込みを実行" }));
    expect(await within(panel).findByText("import failed")).toBeTruthy();
    fireEvent.click(kpiCheckbox);
    expect(kpiCheckbox.checked).toBe(false);
    fireEvent.change(within(panel).getByLabelText("取り込み先"), { target: { value: "project" } });
    expect(within(panel).queryByText("import failed")).toBeNull();
    expect(kpiCheckbox.checked).toBe(true);

    // 2. 取り込み元を project へ切り替え、読込中は実行ボタンが disabled で stale 送信不可
    fireEvent.change(within(panel).getByLabelText("取り込み元"), { target: { value: "project" } });
    const runBtn = within(panel).getByRole("button", { name: "取り込みを実行" }) as HTMLButtonElement;
    expect(runBtn.disabled).toBe(true);
    fireEvent.click(runBtn);
    expect(calls.filter((c) => c.method === "glossary.import_scope")).toHaveLength(1);

    await act(async () => {
      resolveProjectList({ entries: [projEntry] });
    });
    await within(panel).findByText("ECS");

    // 3. 取り込み元を session へ切り替えると listScope 失敗をエラー表示し、空状態にしない
    fireEvent.change(within(panel).getByLabelText("取り込み元"), { target: { value: "session" } });
    expect(await within(panel).findByText("session scope read failed")).toBeTruthy();
    expect(within(panel).queryByText("該当する用語はありません。")).toBeNull();
    expect(runBtn.disabled).toBe(true);

    // 4. モーダル内で閲覧用に変更した projectId がアンマウント時に元へ復元される
    fireEvent.click(screen.getByRole("button", { name: "プロジェクト" }));
    await waitFor(() => expect(glossaryStoreFor(connection).getState().projectId).toBe("prj-1"));
    view.unmount();
    expect(glossaryStoreFor(connection).getState().projectId).toBeNull();
  });
});

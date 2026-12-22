import type { GlossaryEntryRecord, GlossarySettings } from "@nexum/rpc-types";
import { describe, expect, it, vi } from "vitest";
import type { SessionTimeline, TurnView } from "../core-store";
import type { RpcCaller } from "../daemon-client";
import { conversationTerms } from "./AnnotatedMessageText";
import { GlossaryStore } from "./glossaryStore";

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

function entry(overrides: Partial<GlossaryEntryRecord> = {}): GlossaryEntryRecord {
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

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function storeWith(handlers: Record<string, (params: unknown) => unknown>) {
  const rpc = vi.fn(async (method: string, params?: unknown) => {
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected ${method}`);
    return handler(params);
  });
  return { store: new GlossaryStore(rpc as unknown as RpcCaller), rpc };
}

function turn(turnId: string, text: string, running = false): TurnView {
  return { turnId, parts: [{ kind: "text", text }], toolCalls: {}, attention: [], leases: [], running };
}

function timelineOf(turns: TurnView[]): SessionTimeline {
  return {
    loaded: true,
    lastSeqId: 1,
    items: turns.map((t) => ({ type: "turn", turnId: t.turnId })),
    turns: Object.fromEntries(turns.map((t) => [t.turnId, t])),
  };
}

describe("GlossaryStore", () => {
  it("設定は 1 度だけ取得し、失敗は記録して次の呼び出しで再取得する", async () => {
    let fail = true;
    const { store, rpc } = storeWith({
      "glossary.settings.get": () => {
        if (fail) throw new Error("down");
        return SETTINGS;
      },
    });
    await store.ensureSettings();
    expect(store.getState().settings).toBeNull();
    expect(store.getState().settingsFailure).toBeInstanceOf(Error);

    fail = false;
    await Promise.all([store.ensureSettings(), store.ensureSettings()]);
    await store.ensureSettings();
    expect(store.getState().settings).toEqual(SETTINGS);
    expect(store.getState().settingsFailure).toBeNull();
    expect(rpc).toHaveBeenCalledTimes(2);
  });

  it("ワークスペース切替で古い要求の応答を破棄し、グローバル辞書も併せて取得する", async () => {
    const slow = deferred<{ entries: GlossaryEntryRecord[] }>();
    const { store, rpc } = storeWith({
      "glossary.list": (params) =>
        (params as { workspace_id?: string }).workspace_id === "w1"
          ? slow.promise
          : { entries: [entry({ entry_id: "e2", workspace_id: "w2" })] },
    });
    const first = store.setWorkspace("w1");
    await store.setWorkspace("w2");
    slow.resolve({ entries: [entry()] });
    await first;
    expect(store.getState().workspaceId).toBe("w2");
    expect(store.getState().entries.map((e) => e.entry_id)).toEqual(["e2"]);
    expect(rpc).toHaveBeenCalledWith("glossary.list", { workspace_id: "w2", include_global: true });

    await store.setWorkspace("w2");
    expect(rpc).toHaveBeenCalledTimes(2);
  });

  it("保存・削除・調査結果の自動キャッシュを現在のワークスペースの辞書へ反映する", async () => {
    const saved = entry({ entry_id: "cache", source: "agent_cache" });
    const { store } = storeWith({
      "glossary.list": () => ({ entries: [entry()] }),
      "glossary.upsert": (params) => {
        const { workspace_id: workspaceId } = params as { workspace_id?: string };
        return { entry: entry({ entry_id: workspaceId === "w1" ? "e1" : "other", workspace_id: workspaceId, summary: "更新" }) };
      },
      "glossary.delete": () => ({ deleted: true }),
      "glossary.explain": () => ({
        term: "DRP",
        term_key: "DRP",
        summary: "調査",
        category: "architecture",
        driver_id: "mock",
        cached: false,
        saved_entry: saved,
        duration_ms: 1,
      }),
    });
    await store.setWorkspace("w1");
    await store.upsert({ scope: "workspace", workspace_id: "w1", term: "DRP", aliases: [], summary: "更新", category: "custom", extra_senses: [] });
    expect(store.getState().entries).toHaveLength(1);
    expect(store.getState().entries[0].summary).toBe("更新");

    await store.upsert({ scope: "workspace", workspace_id: "w9", term: "X", aliases: [], summary: "x", category: "custom", extra_senses: [] });
    expect(store.getState().entries.map((e) => e.entry_id)).toEqual(["e1"]);

    await store.explain({ workspace_id: "w1", term: "DRP", context_excerpt: "DRP", language: "ja", force_refresh: false });
    expect(store.getState().entries.map((e) => e.entry_id)).toEqual(["e1", "cache"]);

    await store.remove("e1");
    expect(store.getState().entries.map((e) => e.entry_id)).toEqual(["cache"]);
  });

  it("4 スコープ（project / session 含む）のコンテキスト同期とスコープ間インポートを処理する", async () => {
    const projectEntry = entry({ entry_id: "p1", scope: "project", project_id: "prj-1", workspace_id: undefined, term: "RFC" });
    const sessionEntry = entry({ entry_id: "s1", scope: "session", session_id: "ses-1", workspace_id: undefined, term: "DRP" });
    const { store, rpc } = storeWith({
      "glossary.list": (params) => {
        const p = params as { scope?: string };
        if (p.scope === "project") return { entries: [projectEntry] };
        return { entries: [projectEntry, sessionEntry] };
      },
      "glossary.import_scope": () => ({ imported_count: 1, overwritten_count: 0, skipped_count: 0 }),
    });

    await store.setContext({ workspaceId: "w1", projectId: "prj-1", sessionId: "ses-1" });
    expect(rpc).toHaveBeenCalledWith("glossary.list", {
      include_global: true,
      workspace_id: "w1",
      project_id: "prj-1",
      session_id: "ses-1",
    });
    expect(store.getState().projectId).toBe("prj-1");
    expect(store.getState().sessionId).toBe("ses-1");
    expect(store.getState().entries).toHaveLength(2);

    const preview = await store.listScope({ scope: "project", project_id: "prj-1" });
    expect(preview.map((e) => e.entry_id)).toEqual(["p1"]);

    const imported = await store.importScope({
      source: { scope: "project", project_id: "prj-1" },
      target: { scope: "workspace", workspace_id: "w1" },
      conflict_policy: "skip",
    });
    expect(imported).toEqual({ imported_count: 1, overwritten_count: 0, skipped_count: 0 });
    expect(rpc).toHaveBeenCalledWith("glossary.import_scope", {
      source: { scope: "project", project_id: "prj-1" },
      target: { scope: "workspace", workspace_id: "w1" },
      conflict_policy: "skip",
    });
  });

  it("内蔵辞書は動的 import で 1 度だけ読み込み、署名付きの収録語と索引を保持する", async () => {
    const { store } = storeWith({});
    expect(store.getState().builtin).toBeNull();
    await Promise.all([store.ensureBuiltin(), store.ensureBuiltin()]);
    const builtin = store.getState().builtin!;
    expect(builtin.entries.length).toBeGreaterThan(100);
    expect((builtin.entries as unknown as { __signature: string }).__signature).toBe("__NEXUM_BUILTIN_GLOSSARY_V1__");
    expect(builtin.index.get("CI")?.term).toBe("CI");
  });

  it("辞書管理モーダルの表示要求を開閉する", () => {
    const { store } = storeWith({});
    const listener = vi.fn();
    store.subscribe(listener);
    store.openModal("custom", "DRP");
    expect(store.getState().modal).toEqual({ tab: "custom", term: "DRP" });
    store.closeModal();
    store.closeModal();
    expect(store.getState().modal).toBeNull();
    expect(listener).toHaveBeenCalledTimes(2);
  });

  it("同一コンテキストへの並列 setContext は進行中リクエストを共有し glossary.list を二重送信しない", async () => {
    let resolveList!: (value: { entries: GlossaryEntryRecord[] }) => void;
    const listMock = vi.fn(
      () =>
        new Promise<{ entries: GlossaryEntryRecord[] }>((resolve) => {
          resolveList = resolve;
        }),
    );
    const { store } = storeWith({ "glossary.list": listMock });

    const p1 = store.setContext({ workspaceId: "w1", projectId: "p1", sessionId: "s1" });
    const p2 = store.setContext({ workspaceId: "w1", projectId: "p1", sessionId: "s1" });
    expect(p2).toBe(p1);
    expect(listMock).toHaveBeenCalledTimes(1);

    resolveList({ entries: [] });
    await Promise.all([p1, p2]);
    expect(store.getState().entriesLoaded).toBe(true);

    // 完了後の同一コンテキスト呼び出しも RPC を発行しない
    await store.setContext({ workspaceId: "w1", projectId: "p1", sessionId: "s1" });
    expect(listMock).toHaveBeenCalledTimes(1);
  });

  it("0 件同士のコンテキスト切替では entries の空配列参照を変化させない", async () => {
    const second = deferred<{ entries: GlossaryEntryRecord[] }>();
    let callCount = 0;
    const { store } = storeWith({
      "glossary.list": () => {
        callCount += 1;
        return callCount === 1 ? { entries: [] } : second.promise;
      },
    });
    const initialEntries = store.getState().entries;

    await store.setContext({ workspaceId: "w1", projectId: null, sessionId: "s1" });
    expect(store.getState().entries).toBe(initialEntries);

    const pending = store.setContext({ workspaceId: "w1", projectId: null, sessionId: "s2" });
    // 読込中のリセットでも空配列参照が変わらない
    expect(store.getState().entries).toBe(initialEntries);

    second.resolve({ entries: [] });
    await pending;
    expect(store.getState().entries).toBe(initialEntries);
  });
});

describe("conversationTerms", () => {
  it("完了済みターンだけから会話内定義を抽出し、ターン単位でキャッシュする", () => {
    const done = turn("t1", "Disaster Recovery Plan (DRP) を整備する。");
    const running = turn("t2", "Service Level Objective (SLO) を定義中", true);
    const terms = conversationTerms(timelineOf([done, running]));
    expect(terms.map((t) => [t.term, t.definition])).toEqual([["DRP", "Disaster Recovery Plan"]]);

    done.parts = [{ kind: "text", text: "書き換えても再抽出しない" }];
    expect(conversationTerms(timelineOf([done])).map((t) => t.term)).toEqual(["DRP"]);
    expect(conversationTerms(undefined)).toEqual([]);

    const steered = turn("t3", "確認して");
    steered.parts = [{ kind: "user", text: "Service Level Objective (SLO) も確認して" }];
    expect(conversationTerms(timelineOf([steered])).map((t) => t.term)).toEqual(["SLO"]);
  });
});

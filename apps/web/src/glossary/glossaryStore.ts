import type {
  GlossaryEntryRecord,
  GlossaryExplainParams,
  GlossaryExplainResult,
  GlossaryImportScopeParams,
  GlossaryImportScopeResult,
  GlossaryLanguage,
  GlossaryListParams,
  GlossaryScopeTarget,
  GlossarySettings,
  GlossarySettingsUpdateParams,
  GlossaryUpsertParams,
} from "@nexum/rpc-types";
import { useSyncExternalStore } from "react";
import { useCore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import type { BuiltinGlossaryEntry } from "./types";

export type GlossaryModalTab = "settings" | "custom" | "builtin";

/** 辞書管理モーダルの表示要求。`term` は辞書タブの追加フォームへ事前入力する用語。 */
export interface GlossaryModalRequest {
  tab: GlossaryModalTab;
  term?: string;
  /** 追加フォームの文脈メモへ事前入力する、選択語の周辺文脈。 */
  contextExcerpt?: string;
}

export interface BuiltinGlossary {
  entries: readonly BuiltinGlossaryEntry[];
  index: ReadonlyMap<string, BuiltinGlossaryEntry>;
}

export interface GlossaryContext {
  workspaceId?: string | null;
  projectId?: string | null;
  sessionId?: string | null;
}

export interface GlossaryState {
  settings: GlossarySettings | null;
  /** 直近の設定取得の失敗。取得に成功すると `null` に戻る。 */
  settingsFailure: unknown;
  /** `entries` が属するワークスペース。`null` はワークスペース未選択。 */
  workspaceId: string | null;
  /** `entries` が属するプロジェクト。`null` はプロジェクト未割当。 */
  projectId: string | null;
  /** `entries` が属するセッション。`null` はセッション未指定。 */
  sessionId: string | null;
  /** 現在のコンテキスト（4 スコープ）の辞書エントリ。 */
  entries: readonly GlossaryEntryRecord[];
  entriesLoaded: boolean;
  entriesFailure: unknown;
  /** 内蔵辞書。遅延チャンクの読み込み完了までは `null`。 */
  builtin: BuiltinGlossary | null;
  modal: GlossaryModalRequest | null;
}

const EMPTY_ENTRIES: readonly GlossaryEntryRecord[] = [];

const initialState: GlossaryState = {
  settings: null,
  settingsFailure: null,
  workspaceId: null,
  projectId: null,
  sessionId: null,
  entries: EMPTY_ENTRIES,
  entriesLoaded: false,
  entriesFailure: null,
  builtin: null,
  modal: null,
};

/**
 * 略語アシストの設定・カスタム辞書・内蔵辞書を保持するストア。`CoreStore` とは独立に `glossary.*` RPC を呼ぶ。
 *
 * ワークスペース切替時は要求ごとに世代番号を進め、古いワークスペースの応答を破棄する。
 * 内蔵辞書は初期バンドルへ含めないよう動的 `import()` でだけ読み込む。トップバーから参照するため、
 * 会話内定義の抽出・解決器の生成（`AnnotatedMessageText`）は持たず、初期バンドルへの影響を状態管理だけに抑える。
 */
function contextKey(workspaceId: string | null, projectId: string | null, sessionId: string | null): string {
  return JSON.stringify([workspaceId, projectId, sessionId]);
}

export class GlossaryStore {
  private state = initialState;
  private readonly listeners = new Set<() => void>();
  private entriesGeneration = 0;
  private entriesRequest: { key: string; promise: Promise<void> } | null = null;
  private settingsRequest: Promise<void> | null = null;
  private builtinRequest: Promise<void> | null = null;

  constructor(private readonly rpc: RpcCaller) {}

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  getState = (): GlossaryState => this.state;

  private update(patch: Partial<GlossaryState>): void {
    this.state = { ...this.state, ...patch };
    for (const listener of this.listeners) listener();
  }

  /** 設定を 1 度だけ取得する。失敗時は `settingsFailure` に記録し、次の呼び出しで再取得する。 */
  ensureSettings(): Promise<void> {
    if (this.state.settings) return Promise.resolve();
    this.settingsRequest ??= (async () => {
      try {
        const settings = await this.rpc("glossary.settings.get");
        this.update({ settings, settingsFailure: null });
      } catch (err) {
        this.update({ settingsFailure: err });
      } finally {
        this.settingsRequest = null;
      }
    })();
    return this.settingsRequest;
  }

  async updateSettings(params: GlossarySettingsUpdateParams): Promise<GlossarySettings> {
    const settings = await this.rpc("glossary.settings.update", params);
    this.update({ settings, settingsFailure: null });
    return settings;
  }

  /** 対象コンテキスト（ワークスペース・プロジェクト・セッション）を切り替えて辞書を読み込む。 */
  setContext(context: GlossaryContext): Promise<void> {
    const workspaceId = context.workspaceId ?? null;
    const projectId = context.projectId ?? null;
    const sessionId = context.sessionId ?? null;
    const key = contextKey(workspaceId, projectId, sessionId);
    if (
      workspaceId === this.state.workspaceId &&
      projectId === this.state.projectId &&
      sessionId === this.state.sessionId
    ) {
      if (this.state.entriesLoaded) return Promise.resolve();
      if (this.entriesRequest?.key === key) return this.entriesRequest.promise;
    }
    return this.loadEntries(workspaceId, projectId, sessionId);
  }

  /** 対象ワークスペースを切り替えて辞書を読み込む。同じワークスペースを読み込み済みなら何もしない。 */
  setWorkspace(workspaceId: string | null): Promise<void> {
    return this.setContext({
      workspaceId,
      projectId: this.state.projectId,
      sessionId: this.state.sessionId,
    });
  }

  refreshEntries(): Promise<void> {
    return this.loadEntries(this.state.workspaceId, this.state.projectId, this.state.sessionId);
  }

  private loadEntries(
    workspaceId: string | null,
    projectId: string | null,
    sessionId: string | null,
  ): Promise<void> {
    const key = contextKey(workspaceId, projectId, sessionId);
    const generation = ++this.entriesGeneration;
    if (
      workspaceId !== this.state.workspaceId ||
      projectId !== this.state.projectId ||
      sessionId !== this.state.sessionId
    ) {
      this.update({ workspaceId, projectId, sessionId, entries: EMPTY_ENTRIES, entriesLoaded: false, entriesFailure: null });
    }
    let settled = false;
    const promise = (async () => {
      try {
        const params: GlossaryListParams = { include_global: true };
        if (workspaceId) params.workspace_id = workspaceId;
        if (projectId) params.project_id = projectId;
        if (sessionId) params.session_id = sessionId;
        const result = await this.rpc("glossary.list", params);
        if (generation === this.entriesGeneration) {
          this.update({
            entries: result.entries.length === 0 ? EMPTY_ENTRIES : result.entries,
            entriesLoaded: true,
            entriesFailure: null,
          });
        }
      } catch (err) {
        if (generation === this.entriesGeneration) this.update({ entriesFailure: err });
      } finally {
        settled = true;
        if (generation === this.entriesGeneration) {
          this.entriesRequest = null;
        }
      }
    })();
    if (!settled) this.entriesRequest = { key, promise };
    return promise;
  }

  /** 指定した単一スコープのエントリ一覧を取得する（スコープ間インポートのプレビュー用）。 */
  async listScope(target: GlossaryScopeTarget): Promise<GlossaryEntryRecord[]> {
    const params: GlossaryListParams = {
      scope: target.scope,
      include_global: target.scope === "global",
    };
    if (target.project_id) params.project_id = target.project_id;
    if (target.workspace_id) params.workspace_id = target.workspace_id;
    if (target.session_id) params.session_id = target.session_id;
    const result = await this.rpc("glossary.list", params);
    return result.entries;
  }

  /** 別スコープから現在のまたは指定したスコープへ用語を取り込み、一覧を再読込する。 */
  async importScope(params: GlossaryImportScopeParams): Promise<GlossaryImportScopeResult> {
    const result = await this.rpc("glossary.import_scope", params);
    await this.refreshEntries();
    return result;
  }

  /** 内蔵辞書の遅延チャンクを読み込む。 */
  ensureBuiltin(): Promise<void> {
    if (this.state.builtin) return Promise.resolve();
    this.builtinRequest ??= import("./builtin-dictionary").then(
      ({ BUILTIN_GLOSSARY_ENTRIES, buildBuiltinGlossaryIndex }) => {
        this.update({ builtin: { entries: BUILTIN_GLOSSARY_ENTRIES, index: buildBuiltinGlossaryIndex() } });
      },
      (err: unknown) => {
        this.builtinRequest = null;
        throw err;
      },
    );
    return this.builtinRequest;
  }

  private belongsToCurrent(entry: GlossaryEntryRecord): boolean {
    switch (entry.scope) {
      case "global":
        return true;
      case "project":
        return this.state.projectId !== null && entry.project_id === this.state.projectId;
      case "workspace":
        return this.state.workspaceId !== null && entry.workspace_id === this.state.workspaceId;
      case "session":
        return this.state.sessionId !== null && entry.session_id === this.state.sessionId;
    }
  }

  private mergeEntry(entry: GlossaryEntryRecord): void {
    const rest = this.state.entries.filter((e) => e.entry_id !== entry.entry_id);
    this.update({ entries: this.belongsToCurrent(entry) ? [...rest, entry] : rest.length === 0 ? EMPTY_ENTRIES : rest });
  }

  async upsert(params: GlossaryUpsertParams): Promise<GlossaryEntryRecord> {
    const { entry } = await this.rpc("glossary.upsert", params);
    this.mergeEntry(entry);
    return entry;
  }

  async remove(entryId: string): Promise<void> {
    await this.rpc("glossary.delete", { entry_id: entryId });
    const next = this.state.entries.filter((e) => e.entry_id !== entryId);
    this.update({ entries: next.length === 0 ? EMPTY_ENTRIES : next });
  }

  /** 専用エージェントで調査する。トークンを消費するため、利用者の明示操作からだけ呼ぶこと。 */
  async explain(params: GlossaryExplainParams): Promise<GlossaryExplainResult> {
    const result = await this.rpc("glossary.explain", params);
    if (result.saved_entry) this.mergeEntry(result.saved_entry);
    return result;
  }

  openModal(tab: GlossaryModalTab, term?: string): void {
    this.update({ modal: term ? { tab, term } : { tab } });
  }

  closeModal(): void {
    if (this.state.modal) this.update({ modal: null });
  }
}

const stores = new WeakMap<DaemonConnection, GlossaryStore>();

/** 接続ごとに 1 つの略語ストアを返す。 */
export function glossaryStoreFor(connection: DaemonConnection): GlossaryStore {
  let store = stores.get(connection);
  if (!store) {
    store = new GlossaryStore(connection.callRpc);
    stores.set(connection, store);
  }
  return store;
}

export function useGlossaryStore(): GlossaryStore {
  return glossaryStoreFor(useCore().connection);
}

/** 略語ストアの一部を購読する。`selector` は同じ状態に対して同一参照を返すこと。 */
export function useGlossaryState<T>(selector: (state: GlossaryState) => T): T {
  const store = useGlossaryStore();
  return useSyncExternalStore(store.subscribe, () => selector(store.getState()));
}

/** UI 言語を辞書の言語へ変換する。 */
export function glossaryLanguage(language: string | undefined): GlossaryLanguage {
  return language === "en" ? "en" : "ja";
}

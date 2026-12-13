import type {
  GlossaryEntryRecord,
  GlossaryExplainParams,
  GlossaryExplainResult,
  GlossaryLanguage,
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
}

export interface BuiltinGlossary {
  entries: readonly BuiltinGlossaryEntry[];
  index: ReadonlyMap<string, BuiltinGlossaryEntry>;
}

export interface GlossaryState {
  settings: GlossarySettings | null;
  /** 直近の設定取得の失敗。取得に成功すると `null` に戻る。 */
  settingsFailure: unknown;
  /** `entries` が属するワークスペース。`null` はグローバル辞書だけを読み込んだ状態。 */
  workspaceId: string | null;
  /** 現在のワークスペース辞書とグローバル辞書のエントリ。 */
  entries: readonly GlossaryEntryRecord[];
  entriesLoaded: boolean;
  entriesFailure: unknown;
  /** 内蔵辞書。遅延チャンクの読み込み完了までは `null`。 */
  builtin: BuiltinGlossary | null;
  modal: GlossaryModalRequest | null;
}

const initialState: GlossaryState = {
  settings: null,
  settingsFailure: null,
  workspaceId: null,
  entries: [],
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
export class GlossaryStore {
  private state = initialState;
  private readonly listeners = new Set<() => void>();
  private entriesGeneration = 0;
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

  /** 対象ワークスペースを切り替えて辞書を読み込む。同じワークスペースを読み込み済みなら何もしない。 */
  setWorkspace(workspaceId: string | null): Promise<void> {
    if (workspaceId === this.state.workspaceId && this.state.entriesLoaded) return Promise.resolve();
    return this.loadEntries(workspaceId);
  }

  refreshEntries(): Promise<void> {
    return this.loadEntries(this.state.workspaceId);
  }

  private async loadEntries(workspaceId: string | null): Promise<void> {
    const generation = ++this.entriesGeneration;
    if (workspaceId !== this.state.workspaceId) {
      this.update({ workspaceId, entries: [], entriesLoaded: false, entriesFailure: null });
    }
    try {
      const result = await this.rpc(
        "glossary.list",
        workspaceId ? { workspace_id: workspaceId, include_global: true } : { include_global: true },
      );
      if (generation === this.entriesGeneration) {
        this.update({ entries: result.entries, entriesLoaded: true, entriesFailure: null });
      }
    } catch (err) {
      if (generation === this.entriesGeneration) this.update({ entriesFailure: err });
    }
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
    return entry.scope === "global" || entry.workspace_id === this.state.workspaceId;
  }

  private mergeEntry(entry: GlossaryEntryRecord): void {
    const rest = this.state.entries.filter((e) => e.entry_id !== entry.entry_id);
    this.update({ entries: this.belongsToCurrent(entry) ? [...rest, entry] : rest });
  }

  async upsert(params: GlossaryUpsertParams): Promise<GlossaryEntryRecord> {
    const { entry } = await this.rpc("glossary.upsert", params);
    this.mergeEntry(entry);
    return entry;
  }

  async remove(entryId: string): Promise<void> {
    await this.rpc("glossary.delete", { entry_id: entryId });
    this.update({ entries: this.state.entries.filter((e) => e.entry_id !== entryId) });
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

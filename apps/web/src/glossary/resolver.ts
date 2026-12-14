import type { GlossaryEntryRecord, GlossaryLanguage } from "@nexum/rpc-types";
import {
  GLOSSARY_RESOLUTION_ORDER,
  normalizeTermKey,
  type BuiltinGlossaryEntry,
  type BuiltinGlossarySense,
  type ExtractedConversationTerm,
  type GlossaryCategory,
  type GlossaryResolutionSource,
  type ResolvedGlossaryEntry,
  type ResolvedGlossarySense,
} from "./types";

export interface GlossaryResolverSources {
  /** daemon から取得したワークスペース・グローバル両方の辞書エントリ。 */
  entries: readonly GlossaryEntryRecord[];
  conversationTerms: readonly ExtractedConversationTerm[];
  /** 遅延ロード前は `null`。 */
  builtinIndex: ReadonlyMap<string, BuiltinGlossaryEntry> | null;
  language: GlossaryLanguage;
}

export interface GlossaryResolver {
  resolve(term: string): ResolvedGlossaryEntry;
  /** 注釈の一致判定に渡す、全層の用語・別名の表記。 */
  surfaces(): string[];
}

interface LayerCandidate {
  term: string;
  senses: ResolvedGlossarySense[];
}

/** 内蔵辞書の意味を UI 言語で展開形・要約に変換する。該当言語の展開形が無ければ他方の言語を使う。 */
export function localizeBuiltinSense(sense: BuiltinGlossarySense, language: GlossaryLanguage): ResolvedGlossarySense {
  return {
    source: "builtin",
    expansion: language === "ja" ? (sense.expansionJa ?? sense.expansionEn) : (sense.expansionEn ?? sense.expansionJa),
    summary: language === "ja" ? sense.summaryJa : sense.summaryEn,
    category: sense.category,
  };
}

function recordSource(record: GlossaryEntryRecord): GlossaryResolutionSource {
  const isCache = record.source === "agent_cache";
  switch (record.scope) {
    case "session":
      return isCache ? "session_agent_cache" : "session_custom";
    case "workspace":
      return isCache ? "workspace_agent_cache" : "workspace_custom";
    case "project":
      return isCache ? "project_agent_cache" : "project_custom";
    case "global":
      return "global_custom";
  }
}

function recordSenses(record: GlossaryEntryRecord, source: GlossaryResolutionSource): ResolvedGlossarySense[] {
  return [
    {
      source,
      expansion: record.expansion,
      summary: record.summary,
      contextNote: record.context_note,
      category: record.category,
      entryId: record.entry_id,
    },
    ...record.extra_senses.map((sense) => ({
      source,
      expansion: sense.expansion,
      summary: sense.summary,
      category: sense.category,
      entryId: record.entry_id,
    })),
  ];
}

const sameText = (a: string | undefined, b: string | undefined): boolean =>
  (a ?? "").trim().toLowerCase() === (b ?? "").trim().toLowerCase();

/** 展開形が同じで、要約も同じか候補側の要約が空なら重複とみなす。 */
const isDuplicateSense = (kept: ResolvedGlossarySense, candidate: ResolvedGlossarySense): boolean =>
  sameText(kept.expansion, candidate.expansion) && (sameText(kept.summary, candidate.summary) || !candidate.summary?.trim());

const addCandidate = (layer: Map<string, LayerCandidate[]>, key: string, candidate: LayerCandidate) => {
  const list = layer.get(key);
  if (!list) layer.set(key, [candidate]);
  else if (!list.includes(candidate)) list.push(candidate);
};

/**
 * 4 スコープ（session > workspace > project > global）と会話内定義・内蔵辞書の 10 層で用語を解決する。
 * 最上位層の先頭意味を主意味とし、下位層を含む残りの意味を重複排除して別候補に並べる。
 * 同じ層に複数エントリがあるときは更新が新しい辞書エントリ・後から現れた会話内定義を優先する。
 */
export function createGlossaryResolver({ entries, conversationTerms, builtinIndex, language }: GlossaryResolverSources): GlossaryResolver {
  // 内蔵辞書と未登録候補を除く 8 層を優先順位順に保持する。内蔵辞書は索引を直接引く。
  const layers = new Map<GlossaryResolutionSource, Map<string, LayerCandidate[]>>(
    GLOSSARY_RESOLUTION_ORDER.slice(0, -2).map((source) => [source, new Map()]),
  );
  const surfaceSet = new Set<string>();

  for (const record of [...entries].sort((a, b) => b.updated_at_ms - a.updated_at_ms)) {
    const source = recordSource(record);
    const candidate = { term: record.term, senses: recordSenses(record, source) };
    const layer = layers.get(source)!;
    addCandidate(layer, record.term_key, candidate);
    surfaceSet.add(record.term);
    for (const alias of record.aliases) {
      const aliasKey = normalizeTermKey(alias);
      if (!aliasKey) continue;
      addCandidate(layer, aliasKey, candidate);
      surfaceSet.add(alias);
    }
  }

  const conversation = layers.get("conversation_extracted")!;
  for (let i = conversationTerms.length - 1; i >= 0; i -= 1) {
    const extracted = conversationTerms[i];
    addCandidate(conversation, extracted.termKey, {
      term: extracted.term,
      senses: [{ source: "conversation_extracted", expansion: extracted.definition, category: "custom" }],
    });
    surfaceSet.add(extracted.term);
  }

  if (builtinIndex) {
    for (const entry of new Set(builtinIndex.values())) {
      surfaceSet.add(entry.term);
      for (const alias of entry.aliases ?? []) surfaceSet.add(alias);
    }
  }

  const resolve = (term: string): ResolvedGlossaryEntry => {
    const termKey = normalizeTermKey(term);
    let resolvedTerm: string | null = null;
    let primarySource: GlossaryResolutionSource = "unregistered_candidate";
    const senses: ResolvedGlossarySense[] = [];
    const take = (candidateTerm: string, source: GlossaryResolutionSource, candidateSenses: ResolvedGlossarySense[]) => {
      if (resolvedTerm === null) {
        resolvedTerm = candidateTerm;
        primarySource = source;
      }
      for (const sense of candidateSenses) {
        if (!senses.some((kept) => isDuplicateSense(kept, sense))) senses.push(sense);
      }
    };
    for (const [source, layer] of layers) {
      for (const candidate of layer.get(termKey) ?? []) take(candidate.term, source, candidate.senses);
    }
    const builtin = builtinIndex?.get(termKey);
    if (builtin) take(builtin.term, "builtin", builtin.senses.map((sense) => localizeBuiltinSense(sense, language)));
    return {
      term: resolvedTerm ?? term,
      termKey,
      source: primarySource,
      primary: senses[0] ?? null,
      alternativeSenses: senses.slice(1),
    };
  };

  return { resolve, surfaces: () => [...surfaceSet] };
}

export interface BuiltinGlossarySearchOptions {
  category?: GlossaryCategory;
}

/**
 * 内蔵辞書を検索する。空の検索語はカテゴリ絞り込みだけを行って収録順で返す。検索語があれば
 * 用語・別名の前方一致 → 部分一致 → 日英の展開形・要約の部分一致の順に並べる（大文字小文字は区別しない）。
 */
export function searchBuiltinGlossary(
  entries: readonly BuiltinGlossaryEntry[],
  query: string,
  { category }: BuiltinGlossarySearchOptions = {},
): BuiltinGlossaryEntry[] {
  const filtered = category ? entries.filter((entry) => entry.senses.some((sense) => sense.category === category)) : [...entries];
  const needle = normalizeTermKey(query);
  if (!needle) return filtered;
  const lowerNeedle = needle.toLowerCase();
  const scored: Array<[number, BuiltinGlossaryEntry]> = [];
  for (const entry of filtered) {
    const keys = [entry.term, ...(entry.aliases ?? [])].map(normalizeTermKey);
    let score = -1;
    if (keys.some((key) => key.startsWith(needle))) score = 0;
    else if (keys.some((key) => key.includes(needle))) score = 1;
    else if (
      entry.senses.some((sense) =>
        [sense.expansionEn, sense.expansionJa, sense.summaryJa, sense.summaryEn].some((text) =>
          text?.toLowerCase().includes(lowerNeedle),
        ),
      )
    ) {
      score = 2;
    }
    if (score >= 0) scored.push([score, entry]);
  }
  return scored.sort((a, b) => a[0] - b[0]).map(([, entry]) => entry);
}

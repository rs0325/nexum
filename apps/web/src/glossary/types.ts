import type { GlossaryCategoryKind } from "@nexum/rpc-types";

/** 内蔵辞書・カスタム辞書で共通の用語カテゴリ（`GlossaryEntryRecord.category` と同一）。 */
export type GlossaryCategory = GlossaryCategoryKind;

/** 解決された意味の出所。配列順がそのまま解決優先順位になる（session > workspace > project > global > builtin）。 */
export const GLOSSARY_RESOLUTION_ORDER = [
  "session_custom",
  "session_agent_cache",
  "workspace_custom",
  "conversation_extracted",
  "workspace_agent_cache",
  "project_custom",
  "project_agent_cache",
  "global_custom",
  "builtin",
  "unregistered_candidate",
] as const;

export type GlossaryResolutionSource = (typeof GLOSSARY_RESOLUTION_ORDER)[number];

export interface BuiltinGlossarySense {
  expansionEn?: string;
  expansionJa?: string;
  summaryJa: string;
  summaryEn: string;
  category: GlossaryCategory;
}

export interface BuiltinGlossaryEntry {
  term: string;
  aliases?: string[];
  senses: readonly [BuiltinGlossarySense, ...BuiltinGlossarySense[]];
}

/** 会話内定義の抽出パターン（A: 英語展開形 + 括弧略語、B: 日本語名詞句 + 括弧略語、C: 略語 + 括弧定義、D: 行頭定義）。 */
export type ConversationExtractionPattern = "A" | "B" | "C" | "D";

export interface ExtractedConversationTerm {
  term: string;
  termKey: string;
  definition: string;
  pattern: ConversationExtractionPattern;
}

export interface ResolvedGlossarySense {
  source: GlossaryResolutionSource;
  expansion?: string;
  summary?: string;
  contextNote?: string;
  category: GlossaryCategory;
  /** カスタム辞書・調査キャッシュ由来のときだけ持つ `GlossaryEntryRecord.entry_id`。 */
  entryId?: string;
}

/**
 * 1 用語の解決結果。`primary` は最上位層の主意味で、どの層にも無ければ `null`（`source` は `unregistered_candidate`）。
 * `alternativeSenses` は主意味と重複しない残りの候補を優先順位順に並べたもの。
 */
export interface ResolvedGlossaryEntry {
  term: string;
  termKey: string;
  source: GlossaryResolutionSource;
  primary: ResolvedGlossarySense | null;
  alternativeSenses: ResolvedGlossarySense[];
}

/** Stage A の出力。`start` は元テキスト中の UTF-16 オフセット。 */
export interface ProtectedSpan {
  kind: "protected" | "prose";
  text: string;
  start: number;
}

/** Stage B の出力。`term` は辞書登録語（`registered`）または未登録略語候補。 */
export type GlossarySegment =
  | { kind: "text"; text: string }
  | { kind: "term"; text: string; termKey: string; start: number; end: number; registered: boolean };

const isUnicodeWhiteSpace = (c: number): boolean =>
  (c >= 0x09 && c <= 0x0d) ||
  c === 0x20 ||
  c === 0x85 ||
  c === 0xa0 ||
  c === 0x1680 ||
  (c >= 0x2000 && c <= 0x200a) ||
  c === 0x2028 ||
  c === 0x2029 ||
  c === 0x202f ||
  c === 0x205f ||
  c === 0x3000;

/**
 * 用語の索引キーを返す。前後の空白を除き、連続空白を半角スペース 1 個にまとめ、ASCII 英字だけを大文字化する。
 * 空白判定は Unicode の White_Space 属性に従い、daemon 側 `normalize_term_key` と同じ結果になる。
 */
export function normalizeTermKey(term: string): string {
  let out = "";
  let pendingSpace = false;
  for (let i = 0; i < term.length; i += 1) {
    const c = term.charCodeAt(i);
    if (isUnicodeWhiteSpace(c)) {
      pendingSpace = out.length > 0;
      continue;
    }
    if (pendingSpace) {
      out += " ";
      pendingSpace = false;
    }
    out += c >= 0x61 && c <= 0x7a ? String.fromCharCode(c - 0x20) : term[i];
  }
  return out;
}

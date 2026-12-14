// @vitest-environment node
import type { GlossaryEntryRecord } from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import { BUILTIN_GLOSSARY_ENTRIES, buildBuiltinGlossaryIndex } from "./builtin-dictionary";
import { createGlossaryResolver, searchBuiltinGlossary } from "./resolver";
import { normalizeTermKey, type ExtractedConversationTerm } from "./types";

const record = (overrides: Partial<GlossaryEntryRecord> & Pick<GlossaryEntryRecord, "entry_id" | "term">): GlossaryEntryRecord => ({
  scope: "workspace",
  workspace_id: "ws-1",
  term_key: normalizeTermKey(overrides.term),
  aliases: [],
  summary: "",
  category: "custom",
  extra_senses: [],
  source: "manual",
  created_at_ms: 1,
  updated_at_ms: 1,
  ...overrides,
});

const conversation = (term: string, definition: string): ExtractedConversationTerm => ({
  term,
  termKey: normalizeTermKey(term),
  definition,
  pattern: "C",
});

const builtinIndex = buildBuiltinGlossaryIndex();

describe("normalizeTermKey", () => {
  it("前後空白を除き、連続空白を 1 個にまとめ、ASCII 英字だけ大文字化する", () => {
    expect(normalizeTermKey("c1")).toBe("C1");
    expect(normalizeTermKey("IPv6")).toBe("IPV6");
    expect(normalizeTermKey("mc/dc")).toBe("MC/DC");
    expect(normalizeTermKey("  disaster \t\n recovery　plan  ")).toBe("DISASTER RECOVERY PLAN");
    expect(normalizeTermKey("ｃ１ 分岐")).toBe("ｃ１ 分岐");
    expect(normalizeTermKey("\u00a0ab\u0085cd\u2028")).toBe("AB CD");
    expect(normalizeTermKey("\ufeffab")).toBe("\ufeffAB");
  });
});

describe("createGlossaryResolver", () => {
  it("ワークスペース辞書 > 会話内定義 > 調査キャッシュ > グローバル辞書 > 内蔵辞書の順で主意味を決める", () => {
    const entries = [
      record({ entry_id: "g", term: "C1", scope: "global", workspace_id: undefined, expansion: "Global C1", summary: "global" }),
      record({ entry_id: "cache", term: "C1", source: "agent_cache", expansion: "Cached C1", summary: "cache" }),
      record({ entry_id: "ws", term: "C1", source: "imported", expansion: "Workspace C1", summary: "workspace" }),
    ];
    const sources = { entries, conversationTerms: [conversation("C1", "Tier-1 Cache")], builtinIndex, language: "ja" as const };
    const resolved = createGlossaryResolver(sources).resolve("c1");
    expect(resolved.source).toBe("workspace_custom");
    expect(resolved.termKey).toBe("C1");
    expect(resolved.primary).toMatchObject({ source: "workspace_custom", expansion: "Workspace C1", entryId: "ws" });
    expect(resolved.alternativeSenses.map((sense) => [sense.source, sense.expansion])).toEqual([
      ["conversation_extracted", "Tier-1 Cache"],
      ["workspace_agent_cache", "Cached C1"],
      ["global_custom", "Global C1"],
      ["builtin", "分岐網羅"],
      ["builtin", "第 1 階層・第 1 クラスタ"],
    ]);

    const withoutWorkspace = createGlossaryResolver({ ...sources, entries: entries.slice(0, 2) }).resolve("C1");
    expect(withoutWorkspace.source).toBe("conversation_extracted");
    expect(createGlossaryResolver({ ...sources, entries: entries.slice(0, 2), conversationTerms: [] }).resolve("C1").source).toBe(
      "workspace_agent_cache",
    );
    expect(createGlossaryResolver({ ...sources, entries: entries.slice(0, 1), conversationTerms: [] }).resolve("C1").source).toBe(
      "global_custom",
    );
  });

  it("4 スコープ優先順位（session > workspace > project > global > builtin）を厳密に解決する", () => {
    const entries = [
      record({ entry_id: "g", term: "SLO", scope: "global", workspace_id: undefined, expansion: "Global SLO", summary: "global" }),
      record({ entry_id: "p_cache", term: "SLO", scope: "project", project_id: "p1", workspace_id: undefined, source: "agent_cache", expansion: "Project Cache SLO", summary: "pc" }),
      record({ entry_id: "p", term: "SLO", scope: "project", project_id: "p1", workspace_id: undefined, expansion: "Project SLO", summary: "proj" }),
      record({ entry_id: "w", term: "SLO", scope: "workspace", workspace_id: "ws-1", expansion: "Workspace SLO", summary: "ws" }),
      record({ entry_id: "s_cache", term: "SLO", scope: "session", session_id: "s1", workspace_id: undefined, source: "agent_cache", expansion: "Session Cache SLO", summary: "sc" }),
      record({ entry_id: "s", term: "SLO", scope: "session", session_id: "s1", workspace_id: undefined, expansion: "Session SLO", summary: "sess" }),
    ];
    const resolved = createGlossaryResolver({
      entries,
      conversationTerms: [],
      builtinIndex,
      language: "ja",
    }).resolve("SLO");
    expect(resolved.source).toBe("session_custom");
    expect(resolved.primary?.entryId).toBe("s");
    expect(resolved.alternativeSenses.map((sense) => sense.source)).toEqual([
      "session_agent_cache",
      "workspace_custom",
      "project_custom",
      "project_agent_cache",
      "global_custom",
      "builtin",
    ]);

    const projOnly = createGlossaryResolver({
      entries: entries.slice(0, 3),
      conversationTerms: [],
      builtinIndex,
      language: "ja",
    }).resolve("SLO");
    expect(projOnly.source).toBe("project_custom");
  });

  it("下位層の同じ展開形は重複排除し、要約が異なれば別候補として残す", () => {
    const entries = [
      record({ entry_id: "ws", term: "CI", expansion: "Continuous Integration", summary: "このリポジトリの GitHub Actions" }),
    ];
    const resolved = createGlossaryResolver({
      entries,
      conversationTerms: [conversation("CI", "continuous integration")],
      builtinIndex,
      language: "en",
    }).resolve("CI");
    expect(resolved.primary?.summary).toBe("このリポジトリの GitHub Actions");
    expect(resolved.alternativeSenses.map((sense) => sense.source)).toEqual(["builtin"]);
    expect(resolved.alternativeSenses[0].summary).toContain("merging changes");
  });

  it("別意味（extra_senses）と別名でも解決する", () => {
    const entries = [
      record({
        entry_id: "ws",
        term: "F4",
        aliases: ["Fork4"],
        expansion: "Fork Boundary Layer 4",
        summary: "フォーク境界第 4 層",
        extra_senses: [{ expansion: "Function key 4", summary: "F4 キー", category: "os_runtime" }],
      }),
    ];
    const resolved = createGlossaryResolver({ entries, conversationTerms: [], builtinIndex: null, language: "ja" }).resolve("fork4");
    expect(resolved.term).toBe("F4");
    expect(resolved.alternativeSenses).toEqual([
      { source: "workspace_custom", expansion: "Function key 4", summary: "F4 キー", category: "os_runtime", entryId: "ws" },
    ]);
  });

  it("同じ層では更新が新しい辞書エントリ・後から現れた会話内定義を優先する", () => {
    const entries = [
      record({ entry_id: "old", term: "DRP", expansion: "Old", summary: "old", updated_at_ms: 1 }),
      record({ entry_id: "new", term: "DRP", expansion: "New", summary: "new", updated_at_ms: 2 }),
    ];
    const resolver = createGlossaryResolver({
      entries,
      conversationTerms: [conversation("XYZ", "first"), conversation("XYZ", "second")],
      builtinIndex: null,
      language: "ja",
    });
    expect(resolver.resolve("DRP").primary?.entryId).toBe("new");
    expect(resolver.resolve("XYZ").primary?.expansion).toBe("second");
  });

  it("UI 言語に応じて内蔵辞書の展開形・要約を切り替える", () => {
    const ja = createGlossaryResolver({ entries: [], conversationTerms: [], builtinIndex, language: "ja" }).resolve("MCDC");
    const en = createGlossaryResolver({ entries: [], conversationTerms: [], builtinIndex, language: "en" }).resolve("MCDC");
    expect(ja).toMatchObject({ term: "MC/DC", source: "builtin", primary: { expansion: "改良条件判定網羅" } });
    expect(en.primary?.expansion).toBe("Modified Condition/Decision Coverage");
    expect(en.primary?.summary).toMatch(/^Strict coverage/);
  });

  it("どの層にも無ければ未登録候補として返す", () => {
    const resolved = createGlossaryResolver({ entries: [], conversationTerms: [], builtinIndex, language: "ja" }).resolve("DRP");
    expect(resolved).toEqual({ term: "DRP", termKey: "DRP", source: "unregistered_candidate", primary: null, alternativeSenses: [] });
  });

  it("全層の用語・別名の表記を一覧できる", () => {
    const resolver = createGlossaryResolver({
      entries: [record({ entry_id: "ws", term: "F4", aliases: ["Fork4"], summary: "x" })],
      conversationTerms: [conversation("DRP", "災害復旧計画")],
      builtinIndex,
      language: "ja",
    });
    const surfaces = resolver.surfaces();
    expect(surfaces).toEqual(expect.arrayContaining(["F4", "Fork4", "DRP", "MC/DC", "MCDC", "gRPC"]));
    expect(new Set(surfaces).size).toBe(surfaces.length);
  });
});

describe("searchBuiltinGlossary", () => {
  it("前方一致 → 部分一致 → 説明文一致の順に並べる", () => {
    const result = searchBuiltinGlossary(BUILTIN_GLOSSARY_ENTRIES, "ss").map((entry) => entry.term);
    expect(result.slice(0, 5)).toEqual(expect.arrayContaining(["SSR", "SSG", "SSE", "SSRF", "SSO"]));
    expect(result.indexOf("SSE")).toBeLessThan(result.indexOf("XSS"));
  });

  it("別名・日英の展開形でも検索できる", () => {
    expect(searchBuiltinGlossary(BUILTIN_GLOSSARY_ENTRIES, "mcdc").map((entry) => entry.term)).toEqual(["MC/DC"]);
    expect(searchBuiltinGlossary(BUILTIN_GLOSSARY_ENTRIES, "分岐網羅").map((entry) => entry.term)).toContain("C1");
    expect(searchBuiltinGlossary(BUILTIN_GLOSSARY_ENTRIES, "write-ahead").map((entry) => entry.term)).toEqual(["WAL"]);
  });

  it("カテゴリで絞り込み、空の検索語は収録順で返す", () => {
    const security = searchBuiltinGlossary(BUILTIN_GLOSSARY_ENTRIES, "", { category: "security" });
    expect(security[0].term).toBe("C2");
    expect(security.every((entry) => entry.senses.some((sense) => sense.category === "security"))).toBe(true);
    expect(searchBuiltinGlossary(BUILTIN_GLOSSARY_ENTRIES, "cd", { category: "testing" }).map((entry) => entry.term)).toEqual(["MC/DC"]);
  });
});

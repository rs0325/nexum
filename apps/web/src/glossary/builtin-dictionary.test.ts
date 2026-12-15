// @vitest-environment node
import { describe, expect, it } from "vitest";
import { BUILTIN_GLOSSARY_ENTRIES, BUILTIN_GLOSSARY_SIGNATURE, buildBuiltinGlossaryIndex } from "./builtin-dictionary";
import { normalizeTermKey } from "./types";

const CATEGORIES = [
  "testing",
  "cicd_git",
  "web_network",
  "security",
  "db_storage",
  "os_runtime",
  "architecture",
  "ai_agent",
  "cloud_infra",
] as const;

describe("builtin-dictionary", () => {
  it("遅延チャンク検出用の署名を公開する", () => {
    expect(BUILTIN_GLOSSARY_SIGNATURE).toBe("__NEXUM_BUILTIN_GLOSSARY_V1__");
  });

  it("640 語以上を収録し、9 カテゴリすべてに十分な語がある", () => {
    expect(BUILTIN_GLOSSARY_ENTRIES.length).toBeGreaterThanOrEqual(640);
    const counts = new Map<string, number>();
    for (const entry of BUILTIN_GLOSSARY_ENTRIES) {
      for (const sense of entry.senses) {
        counts.set(sense.category, (counts.get(sense.category) ?? 0) + 1);
      }
    }
    for (const category of CATEGORIES) {
      expect(counts.get(category) ?? 0, category).toBeGreaterThanOrEqual(65);
    }
  });

  it("全意味が日英の展開形・要約を持つ", () => {
    for (const entry of BUILTIN_GLOSSARY_ENTRIES) {
      for (const sense of entry.senses) {
        expect(sense.expansionEn?.trim(), entry.term).toBeTruthy();
        expect(sense.expansionJa?.trim(), entry.term).toBeTruthy();
        expect(sense.summaryJa.trim(), entry.term).toBeTruthy();
        expect(sense.summaryEn.trim(), entry.term).toBeTruthy();
      }
    }
  });

  it("用語・別名の索引キーが重複しない", () => {
    const keys = BUILTIN_GLOSSARY_ENTRIES.flatMap((entry) => [entry.term, ...(entry.aliases ?? [])].map(normalizeTermKey));
    expect(new Set(keys).size).toBe(keys.length);
  });

  it("索引は用語と別名の両方を正規化キーで引ける", () => {
    const index = buildBuiltinGlossaryIndex();
    expect(index.get("MC/DC")?.term).toBe("MC/DC");
    expect(index.get("MCDC")?.term).toBe("MC/DC");
    expect(index.get(normalizeTermKey("grpc"))?.term).toBe("gRPC");
    expect(index.get("FTS5")?.term).toBe("FTS");
  });

  it("多義語は複数の意味候補を持つ", () => {
    const index = buildBuiltinGlossaryIndex();
    for (const term of ["C1", "C2", "CD", "SSE", "CAS", "RSS", "MVP"]) {
      expect(index.get(term)?.senses.length, term).toBeGreaterThanOrEqual(2);
    }
    expect(index.get("SSE")?.senses.map((sense) => sense.expansionEn)).toEqual(["Server-Sent Events", "Streaming SIMD Extensions"]);
  });

  it("特定のアプリ名・デーモン名を含まない", () => {
    const serialized = JSON.stringify(BUILTIN_GLOSSARY_ENTRIES).toLowerCase();
    expect(serialized).not.toContain("nexum");
  });

  it("Markdown・Mermaid 等の文書記法と主要プロトコル・設定形式を漏れなく収録する", () => {
    const index = buildBuiltinGlossaryIndex();
    for (const [query, expectedTerm] of [
      ["Markdown", "Markdown"],
      ["markdown", "Markdown"],
      ["MD", "Markdown"],
      ["GFM", "GFM"],
      ["GitHub Flavored Markdown", "GFM"],
      ["CommonMark", "CommonMark"],
      ["Mermaid", "Mermaid"],
      ["mermaid", "Mermaid"],
      ["MDX", "MDX"],
      ["Frontmatter", "Frontmatter"],
      ["LaTeX", "LaTeX"],
      ["KaTeX", "KaTeX"],
      ["AsciiDoc", "AsciiDoc"],
      ["JSONC", "JSONC"],
      ["JSON5", "JSON5"],
      ["RegExp", "RegExp"],
      ["Regex", "RegExp"],
      ["ACP", "ACP"],
      ["MCP", "MCP"],
      ["LSP", "LSP"],
      ["YAML", "YAML"],
      ["TOML", "TOML"],
      ["HTML", "HTML"],
      ["CSS", "CSS"],
    ] as const) {
      expect(index.get(normalizeTermKey(query))?.term, query).toBe(expectedTerm);
    }
  });
});

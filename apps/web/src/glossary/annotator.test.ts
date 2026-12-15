// @vitest-environment node
import { describe, expect, it } from "vitest";
import { MAX_ANNOTATIONS_PER_PART, annotateMessageText, createGlossaryTermMatcher, splitProtectedSpans } from "./annotator";

const matcher = createGlossaryTermMatcher(["C0", "C1", "CI", "CD", "CI/CD", "PR", "MCP", "RPC", "ACP", "AST", "F4", "gRPC", "MC/DC", "MCDC"]);

const terms = (text: string, highlightUnknownAcronyms = false) =>
  annotateMessageText(text, { matcher, highlightUnknownAcronyms }).flatMap((segment) =>
    segment.kind === "term" ? [segment.text] : [],
  );

const protectedTexts = (text: string) =>
  splitProtectedSpans(text)
    .filter((span) => span.kind === "protected")
    .map((span) => span.text);

describe("splitProtectedSpans", () => {
  it("フェンスドコードブロックを閉じフェンス行まで保護する", () => {
    const text = "前文\n```ts\nconst CI = 1;\n```\n後文 CI";
    expect(protectedTexts(text)).toEqual(["```ts\nconst CI = 1;\n```"]);
  });

  it("ストリーミング中の未閉じフェンスは末尾まで保護する", () => {
    expect(protectedTexts("説明\n~~~\nlet C1 = 0;\nMCP")).toEqual(["~~~\nlet C1 = 0;\nMCP"]);
  });

  it("インラインコード・Markdown リンク・生 URL・HTML タグを保護する", () => {
    const text = "`let C1 = 0;` と [MCP 仕様](https://example.com/mcp) と https://example.com/api/C1/RPC?x=1 と <div id=\"C1\">";
    expect(protectedTexts(text)).toEqual([
      "`let C1 = 0;`",
      "[MCP 仕様](https://example.com/mcp)",
      "https://example.com/api/C1/RPC?x=1",
      "<div id=\"C1\">",
    ]);
  });

  it("URL は全角の閉じ記号・句読点の直前で終わる", () => {
    expect(protectedTexts("参照（https://example.com/a）。")).toEqual(["https://example.com/a"]);
  });

  it("URL は対応しない半角閉じ括弧の直前で終わり、URL 内で対応する括弧は含める", () => {
    expect(protectedTexts("参照(https://example.com/C1)とCI")).toEqual(["https://example.com/C1"]);
    expect(protectedTexts("https://example.com/Branch-(C1) と")).toEqual(["https://example.com/Branch-(C1)"]);
  });

  it("info string に `` ` `` を含むバッククォート行はフェンスとみなさない", () => {
    expect(protectedTexts("```foo``` inline code\nNext line CI and MCP")).toEqual(["```foo```"]);
  });

  it("空白区切りのバッククォート列を閉じフェンスとみなさない", () => {
    const text = "```\nlet CI = 1;\n``` ```\nMCP\n```\n後文";
    expect(protectedTexts(text)).toEqual(["```\nlet CI = 1;\n``` ```\nMCP\n```"]);
  });

  it("長さの異なる未閉じバッククォートが大量にあっても線形時間で分割する", () => {
    const text = Array.from({ length: 300 }, (_, k) => `${"`".repeat(k + 1)} x`).join(" ");
    expect(text.length).toBeGreaterThan(45_000);
    splitProtectedSpans(text);
    let best = Infinity;
    for (let run = 0; run < 3; run += 1) {
      const started = performance.now();
      const spans = splitProtectedSpans(text);
      best = Math.min(best, performance.now() - started);
      expect(spans.map((span) => span.text).join("")).toBe(text);
    }
    expect(best).toBeLessThan(100);
  });

  it("対応する閉じバッククォートが無ければ通常文として扱い、全文を欠落なく分割する", () => {
    const text = "a ` b `` c `` d";
    const spans = splitProtectedSpans(text);
    expect(spans.map((span) => span.text).join("")).toBe(text);
    expect(protectedTexts(text)).toEqual(["`` c ``"]);
  });
});

describe("annotateMessageText", () => {
  it("日本語に直結した略語を検出する", () => {
    expect(terms("C1カバレッジを計測しCIが通ることを確認")).toEqual(["C1", "CI"]);
    expect(terms("このPRでMCPを実装")).toEqual(["PR", "MCP"]);
    expect(terms("AST変換")).toEqual(["AST"]);
  });

  it("スラッシュ区切りの大文字略語と登録済み複合語を最長一致で検出する", () => {
    expect(terms("（C0/C1）およびCI/CDパイプライン")).toEqual(["C0", "C1", "CI/CD"]);
    expect(terms("MC/DC と MCDC")).toEqual(["MC/DC", "MCDC"]);
  });

  it("表記どおりか大文字化した索引キー表記に一致し、小文字の一般語には一致しない", () => {
    expect(terms("gRPC と GRPC と grpc")).toEqual(["gRPC", "GRPC"]);
  });

  it("5 文字以上の大小混在語は小文字表記にも単語境界で一致する", () => {
    const mixedMatcher = createGlossaryTermMatcher(["Markdown", "Mermaid", "TypeScript", "GraphQL", "CI/CD", "I/O", "TCP/IP"]);
    const matchTerms = (text: string, highlightUnknownAcronyms = false) =>
      annotateMessageText(text, { matcher: mixedMatcher, highlightUnknownAcronyms }).flatMap((segment) =>
        segment.kind === "term" ? [segment.text] : [],
      );
    expect(matchTerms("Markdown と markdown と MARKDOWN を変換する")).toEqual(["Markdown", "markdown", "MARKDOWN"]);
    expect(matchTerms("Mermaid と mermaid と MERMAID 図")).toEqual(["Mermaid", "mermaid", "MERMAID"]);
    expect(matchTerms("typescript と graphql の型定義")).toEqual(["typescript", "graphql"]);
    // 識別子やファイル名の一部には誤爆しない。
    expect(matchTerms("use_markdown_parser と README.markdown と markdown-it")).toEqual([]);
  });

  it("ON/OFF 等のトグル対や一般大文字語を未登録候補として誤抽出せず、技術略語スラッシュ表記は維持する", () => {
    const techMatcher = createGlossaryTermMatcher(["C0", "C1", "CI/CD", "I/O", "TCP/IP", "MC/DC"]);
    const matchAll = (text: string) =>
      annotateMessageText(text, { matcher: techMatcher, highlightUnknownAcronyms: true }).flatMap((segment) =>
        segment.kind === "term" ? [{ text: segment.text, registered: segment.registered }] : [],
      );
    expect(matchAll("通知の ON/OFF と IN/OUT と YES/NO と TRUE/FALSE を切り替える")).toEqual([]);
    expect(matchAll("ADD や SET や RUN や TOP や END や OPEN や CLOSE や OFF")).toEqual([]);
    // トグル対の片側がストップワードなら、もう片側も未登録候補として誤抽出しない。
    expect(matchAll("ON/FOO の切替")).toEqual([]);
    // 技術用語のスラッシュ連結は引き続き正常ヒットする。
    expect(matchAll("CI/CD と C0/C1 と I/O と TCP/IP と MC/DC")).toEqual([
      { text: "CI/CD", registered: true },
      { text: "C0", registered: true },
      { text: "C1", registered: true },
      { text: "I/O", registered: true },
      { text: "TCP/IP", registered: true },
      { text: "MC/DC", registered: true },
    ]);
    // 双方ともストップワードでない未登録略語ペアは引き続き検出する。
    expect(matchAll("DRP/BCP の訓練")).toEqual([
      { text: "DRP", registered: false },
      { text: "BCP", registered: false },
    ]);
  });

  it("英単語・識別子・数値・パスの一部は検出しない", () => {
    for (const text of [
      "SC1ENCE and SPECIFY and RPCMethods",
      "0xF4",
      "v1.2.0",
      "128MB",
      "crates/nexum-drivers/src/acp.rs",
      "--acp と --ACP",
      "src/ACP と ACP/src と api/v1/RPC",
      "ACP.rs と RPC.json",
      "C1-based と FOO_C1 と $CI と #PR と @MCP",
      "crates/nexum-drivers/src/CI/CD",
      "api/C0/C1",
      "crates/MCP/ACP",
      "MCP/ACP/index.ts",
    ]) {
      expect(terms(text, true), text).toEqual([]);
    }
  });

  it("大文字略語だけから成るスラッシュ連結は文末記号があっても検出する", () => {
    expect(terms("C0/C1 と CI/CD.", true)).toEqual(["C0", "C1", "CI/CD"]);
  });

  it("info string に `` ` `` を含む行の後続行と、空白区切りのバッククォート列の内側を正しく扱う", () => {
    expect(terms("```foo``` inline code\nNext line CI and MCP")).toEqual(["CI", "MCP"]);
    expect(terms("```\nlet CI = 1;\n``` ```\nMCP\n```\n後文 PR")).toEqual(["PR"]);
  });

  it("URL を囲む半角括弧の後ろの略語を検出する", () => {
    expect(terms("参照(https://example.com/C1)とCI")).toEqual(["CI"]);
  });

  it("文末ピリオドやコロン定義の直前は検出する", () => {
    expect(terms("Check C1. Then C1: 分岐網羅")).toEqual(["C1", "C1"]);
  });

  it("コード・URL・HTML タグ内は変換しない", () => {
    for (const text of [
      "`let C1 = 0;`",
      "```ts\nconst CI = 1;\n```",
      "```\nMCP 実装中",
      "参照: https://example.com/api/C1/RPC?jwt=eyJ",
      "<div data-term=\"MCP\">",
      "[CI](https://example.com/ci)",
    ]) {
      expect(terms(text, true), text).toEqual([]);
    }
  });

  it("未登録略語候補は有効時のみ、ストップワードと英文見出しを除いて検出する", () => {
    expect(terms("F4 と DRP の対応")).toEqual(["F4"]);
    expect(terms("F4 と DRP の対応", true)).toEqual(["F4", "DRP"]);
    expect(terms("OK と ID と UI と TODO と 16GB", true)).toEqual([]);
    expect(terms("BREAKING CHANGES IN THIS RELEASE", true)).toEqual([]);
    expect(terms("BREAKING CHANGES IN THIS RELEASE と DRP", true)).toEqual(["DRP"]);
  });

  it("登録語と未登録候補を区別し、元テキストのオフセットを返す", () => {
    const segments = annotateMessageText("`x` DRPとCI", { matcher, highlightUnknownAcronyms: true });
    expect(segments).toEqual([
      { kind: "text", text: "`x` " },
      { kind: "term", text: "DRP", termKey: "DRP", start: 4, end: 7, registered: false },
      { kind: "text", text: "と" },
      { kind: "term", text: "CI", termKey: "CI", start: 8, end: 10, registered: true },
    ]);
  });

  it("1 パートの注釈数を上限で打ち切り、残りは通常テキストとして連結する", () => {
    const text = Array.from({ length: MAX_ANNOTATIONS_PER_PART + 40 }, () => "CI").join(" ");
    const segments = annotateMessageText(text, { matcher, highlightUnknownAcronyms: false });
    expect(segments.filter((segment) => segment.kind === "term")).toHaveLength(MAX_ANNOTATIONS_PER_PART);
    expect(segments.map((segment) => segment.text).join("")).toBe(text);
  });

  it("大量の記号を含む長大入力でも短時間で終わる", () => {
    const text = "`[<(".repeat(12_500) + "A ".repeat(25_000);
    let best = Infinity;
    for (let run = 0; run < 3; run += 1) {
      const started = performance.now();
      annotateMessageText(text, { matcher, highlightUnknownAcronyms: true });
      best = Math.min(best, performance.now() - started);
    }
    expect(best).toBeLessThan(100);
  });
});

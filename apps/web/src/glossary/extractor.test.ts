// @vitest-environment node
import { describe, expect, it } from "vitest";
import { MAX_EXTRACTION_CHARS, extractConversationTerms } from "./extractor";

const pairs = (text: string) => extractConversationTerms(text).map(({ term, definition, pattern }) => [term, definition, pattern]);

describe("extractConversationTerms", () => {
  it("パターン A: 英語展開形と括弧内の略語を頭文字照合して抽出する", () => {
    expect(pairs("We wrote a Disaster Recovery Plan (DRP) today.")).toEqual([["DRP", "Disaster Recovery Plan", "A"]]);
    expect(pairs("Measure Branch Coverage（C1）first")).toEqual([["C1", "Branch Coverage", "A"]]);
    expect(pairs("Use Write-Ahead Logging (WAL) and Time To Live (TTL).")).toEqual([
      ["WAL", "Write-Ahead Logging", "A"],
      ["TTL", "Time To Live", "A"],
    ]);
    expect(pairs("via Model Context Protocol (MCP)")).toEqual([["MCP", "Model Context Protocol", "A"]]);
  });

  it("パターン A: 頭文字が一致しない括弧は採用しない", () => {
    expect(pairs("see step (A1)")).toEqual([]);
    expect(pairs("call the function test (C1)")).toEqual([]);
  });

  it("パターン B: 日本語名詞句と括弧内の略語を助詞の位置で区切って抽出する", () => {
    expect(pairs("テストの分岐網羅（C1）を計測")).toEqual([["C1", "分岐網羅", "B"]]);
    expect(pairs("災害復旧計画 (DRP) を整備")).toEqual([["DRP", "災害復旧計画", "B"]]);
  });

  it("パターン B: 括弧の直前がひらがなの場合は棄却する", () => {
    expect(pairs("この場合は（C1）")).toEqual([]);
    expect(pairs("レビューについて（PR）")).toEqual([]);
  });

  it("パターン C: 略語と括弧内の定義を抽出し、メタ注記は棄却する", () => {
    expect(pairs("C1（分岐網羅）を満たす")).toEqual([["C1", "分岐網羅", "C"]]);
    expect(pairs("F4 (Fork Boundary Layer 4) を参照")).toEqual([["F4", "Fork Boundary Layer 4", "C"]]);
    for (const text of ["C1（必須）", "API (v1)", "CI (100%)", "PR (optional)", "MCP（例: 設定）", "CI（※後述）", "C1（これは長文です。続きます）"]) {
      expect(pairs(text), text).toEqual([]);
    }
  });

  it("パターン D: 行頭・箇条書きの定義を抽出し、ログ・URL 予約語は除外する", () => {
    const text = ["- C1: 分岐網羅（すべての分岐を通る基準）", "* F4 = フォーク境界第4層", "1. DRP：災害復旧計画", "ERROR: 接続に失敗", "NOTE: 補足", "HTTP: 通信"].join("\n");
    expect(pairs(text)).toEqual([
      ["C1", "分岐網羅（すべての分岐を通る基準）", "D"],
      ["F4", "フォーク境界第4層", "D"],
      ["DRP", "災害復旧計画", "D"],
    ]);
  });

  it("コード・URL 内の定義らしき記述は抽出しない", () => {
    expect(pairs("```\nDisaster Recovery Plan (DRP)\nC1: 分岐網羅\n```")).toEqual([]);
    expect(pairs("`C1（分岐網羅）` と https://example.com/Branch-Coverage-(C1)")).toEqual([]);
  });

  it("同じ用語・定義の組は 1 件にまとめる", () => {
    expect(pairs("Continuous Integration (CI) と Continuous Integration (CI)")).toEqual([["CI", "Continuous Integration", "A"]]);
  });

  it("走査上限を超えた部分は対象外にする", () => {
    const text = `${"x".repeat(MAX_EXTRACTION_CHARS)} Disaster Recovery Plan (DRP)`;
    expect(pairs(text)).toEqual([]);
  });

  it("パターン A: 文頭の動詞を展開形へ取り込まない", () => {
    expect(pairs("Use Modified Condition/Decision Coverage (MC/DC)")).toEqual([["MC/DC", "Modified Condition/Decision Coverage", "A"]]);
    expect(pairs("Use JSON Remote Procedure Call (JSON-RPC)")).toEqual([["JSON-RPC", "JSON Remote Procedure Call", "A"]]);
    expect(pairs("Check Coverage (C1)")).toEqual([["C1", "Coverage", "A"]]);
    expect(pairs("See Step (S1)")).toEqual([["S1", "Step", "A"]]);
    expect(pairs("Read File (F4)")).toEqual([["F4", "File", "A"]]);
  });

  it("パターン B: 複数空白や英字混じりの日本語名詞句も抽出する", () => {
    expect(pairs("分岐網羅  (C1)")).toEqual([["C1", "分岐網羅", "B"]]);
    expect(pairs("非同期RPC (ARPC)")).toEqual([["ARPC", "非同期RPC", "B"]]);
  });

  it("パターン C: 括弧直前の予約語・機能語は略語とみなさない", () => {
    for (const text of ["NOTE (see section 2)", "TODO (refactor later)", "IF (condition holds)", "FIXME (later)", "AND (both)"]) {
      expect(pairs(text), text).toEqual([]);
    }
  });

  it("info string に `` ` `` を含む行はフェンスとみなさず後続行の定義を抽出する", () => {
    expect(pairs("```foo``` inline code\nDisaster Recovery Plan (DRP)")).toEqual([["DRP", "Disaster Recovery Plan", "A"]]);
  });

  it("50,000 文字の悪意ある連続括弧・空白英字入力を 100 ms 未満で処理する", () => {
    const inputs = [
      "(".repeat(50_000),
      "（".repeat(50_000),
      "a ".repeat(25_000),
      "A (".repeat(16_666),
      "Aa Bb (AB".repeat(5_555),
      "分岐（".repeat(16_666),
      "- AB:".repeat(10_000),
    ];
    // JIT のウォームアップ後、並列実行中の GC・スケジューリングの揺らぎを除くため各入力で 5 回計測した最短時間を判定する。
    for (const input of inputs) {
      extractConversationTerms(input);
      let best = Infinity;
      for (let run = 0; run < 5; run += 1) {
        const started = performance.now();
        extractConversationTerms(input);
        best = Math.min(best, performance.now() - started);
      }
      expect(best, input.slice(0, 8)).toBeLessThan(100);
    }
  });
});

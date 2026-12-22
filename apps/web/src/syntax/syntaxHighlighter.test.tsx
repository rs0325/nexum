import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { normalizeSyntaxLanguage, type SyntaxLineTokens } from "./highlightBridge";
import { MAX_HIGHLIGHT_CHARS, MAX_HIGHLIGHT_LINES, tokenizeCodeLines } from "./prismEngine";
import { HighlightedCodeBlock } from "./syntaxHighlighter";

const lineText = (line: SyntaxLineTokens) => line.map((token) => token.text).join("");
const typesOf = (line: SyntaxLineTokens, text: string) =>
  line.filter((token) => token.text === text).map((token) => token.tokenType);

it("同一行の隣接する記号をまとめ、改行をまたいで結合しない", () => {
  expect(tokenizeCodeLines("(){}\n[]", "javascript")).toEqual([
    [{ text: "(){}", tokenType: "punctuation" }],
    [{ text: "[]", tokenType: "punctuation" }],
  ]);
});

it("画面外とストリーミング中はプレーン表示し、可視化と確定後に解析する", async () => {
  let enter!: () => void;
  vi.stubGlobal("IntersectionObserver", class {
    constructor(callback: (entries: { isIntersecting: boolean }[]) => void) {
      enter = () => callback([{ isIntersecting: true }]);
    }
    observe() {}
    disconnect() {}
  });
  try {
    const props = { code: "const x = 1;", language: "js" };
    const view = render(<HighlightedCodeBlock {...props} />);
    await act(async () => {});
    expect(view.container.querySelector("span")).toBeNull();
    view.rerender(<HighlightedCodeBlock {...props} running />);
    await act(async () => enter());
    expect(view.container.querySelector("span")).toBeNull();
    view.rerender(<HighlightedCodeBlock {...props} />);
    await waitFor(() => expect(view.container.querySelector(".nx-tok-keyword")).toBeTruthy());
  } finally {
    vi.unstubAllGlobals();
  }
});

const SAMPLES: Record<string, string> = {
  ts: "interface A { b: number }\nconst x: A = { b: 1 };",
  tsx: "const el = <div className=\"a\">{x}</div>;",
  js: "function f() {\n  return `t${1}`;\n}",
  jsx: "const el = <App prop={1} />;",
  rs: "fn main() {\n    let s: &'static str = \"x\";\n}",
  json: "{\n  \"a\": [1, true, null]\n}",
  toml: "[package]\nname = \"nexum\"",
  yaml: "key: value\nlist:\n  - 1",
  sh: "echo \"$HOME\" | grep x",
  ps1: "Get-ChildItem -Path $env:TEMP",
  sql: "SELECT * FROM t WHERE id = 1;",
  py: "def f(x):\n    return x  # c",
  go: "package main\nfunc main() {}",
  css: ".a { color: red; }",
  html: "<div class=\"a\">x</div>",
  md: "# Title\n\n- **bold**",
  diff: "-a\n+b",
  Dockerfile: "FROM node:22\nRUN echo 1",
  c: "#include <stdio.h>\nint main(void) { return 0; }",
  cpp: "template <typename T> class A {};",
  clike: "if (a) { b(); }",
};

afterEach(cleanup);

describe("tokenizeCodeLines", () => {
  it("対応する全言語の文法が登録済みで、行テキストを欠落なく保持する", () => {
    for (const [lang, code] of Object.entries(SAMPLES)) {
      const normalized = normalizeSyntaxLanguage(lang);
      expect(normalized, lang).not.toBeNull();
      const lines = tokenizeCodeLines(code, normalized);
      expect(lines.map(lineText), lang).toEqual(code.split("\n"));
      expect(lines.flat().some((token) => token.tokenType !== null), lang).toBe(true);
    }
  });

  it("Prism の種別を配色カテゴリへ集約する", () => {
    const [line] = tokenizeCodeLines('const greet = (n: number) => "hi" + 1;', "typescript");
    expect(typesOf(line, "const")).toEqual(["keyword"]);
    expect(typesOf(line, '"hi"')).toEqual(["string"]);
    expect(typesOf(line, "number")).toEqual(["type"]);
    expect(typesOf(line, "1")).toEqual(["number"]);
    expect(typesOf(line, "=>")).toEqual(["operator"]);
    expect(typesOf(line, ";")).toEqual(["punctuation"]);
  });

  it("複数行トークンを改行で分割し、各行へ同じ種別を付与する", () => {
    const lines = tokenizeCodeLines("/* a\n\nb */\nlet x;", "javascript");
    expect(lines.map(lineText)).toEqual(["/* a", "", "b */", "let x;"]);
    expect(lines[0]).toEqual([{ text: "/* a", tokenType: "comment" }]);
    expect(lines[1]).toEqual([]);
    expect(lines[2]).toEqual([{ text: "b */", tokenType: "comment" }]);
  });

  it("未知言語と上限超過の入力はプレーン行を返す", () => {
    expect(tokenizeCodeLines("let x;\n", null)).toEqual([[{ text: "let x;", tokenType: null }], []]);
    const long = "a".repeat(MAX_HIGHLIGHT_CHARS + 1);
    expect(tokenizeCodeLines(long, "javascript")).toEqual([[{ text: long, tokenType: null }]]);
    const many = Array.from({ length: MAX_HIGHLIGHT_LINES + 1 }, () => "x").join("\n");
    expect(tokenizeCodeLines(many, "javascript").every((line) => line[0].tokenType === null)).toBe(true);
  });
});

describe("HighlightedCodeBlock", () => {
  it("初回はプレーンテキストを描画し、遅延エンジン読込後に同一テキストのトークン span へ置き換える", async () => {
    const code = "const a = 1;\nlet b;";
    const { container } = render(<HighlightedCodeBlock code={code} language="ts" />);
    const el = container.querySelector("code")!;
    expect(el.textContent).toBe(code);
    expect(el.querySelector("span")).toBeNull();

    await waitFor(() => expect(el.dataset.highlighted).toBe("true"));
    expect(el.textContent).toBe(code);
    expect(el.querySelector(".nx-tok-keyword")?.textContent).toBe("const");
  });

  it("未知言語ではエンジンを使わずプレーン描画のままにする", async () => {
    const { container } = render(<HighlightedCodeBlock code="plain text" language="unknown-lang" />);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(container.querySelector("code")!.dataset.highlighted).toBeUndefined();
    expect(container.querySelector("code")!.textContent).toBe("plain text");
  });

  it("props 切替後に古い解析結果を表示しない", async () => {
    const { container, rerender } = render(<HighlightedCodeBlock code="const old = 1;" language="ts" />);
    rerender(<HighlightedCodeBlock code="let next = 2;" language="ts" />);
    const el = container.querySelector("code")!;
    expect(el.textContent).toBe("let next = 2;");
    await waitFor(() => expect(el.dataset.highlighted).toBe("true"));
    expect(el.textContent).toBe("let next = 2;");
    expect(el.querySelector(".nx-tok-keyword")?.textContent).toBe("let");
  });
});

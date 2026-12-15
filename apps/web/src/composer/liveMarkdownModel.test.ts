import { describe, expect, it } from "vitest";
import {
  applyInputRule,
  codeFenceFromParagraph,
  continuationBlock,
  globalOffsetToLocal,
  localOffsetToGlobal,
  parseLiveBlocks,
  reconcileLiveBlockIds,
  renumberOrderedFrom,
  serializeLiveBlocks,
  setTaskChecked,
  withContent,
  type LiveBlock,
} from "./liveMarkdownModel";

const kinds = (blocks: LiveBlock[]) => blocks.map((b) => b.kind);

describe("parseLiveBlocks / serializeLiveBlocks", () => {
  it("各行を種別判定し、構文記号を隠した本文とメタデータを持つ", () => {
    const blocks = parseLiveBlocks("# 見出し\n## 二\n### 三\n> 引用\n- a\n* b\n  3) c\n- [x] 済\n- [ ] 未\n本文");
    expect(kinds(blocks)).toEqual([
      "heading",
      "heading",
      "heading",
      "blockquote",
      "bullet_item",
      "bullet_item",
      "ordered_item",
      "task_item",
      "task_item",
      "paragraph",
    ]);
    expect(blocks.map((b) => b.content)).toEqual(["見出し", "二", "三", "引用", "a", "b", "c", "済", "未", "本文"]);
    expect(blocks.map((b) => b.level).slice(0, 3)).toEqual([1, 2, 3]);
    expect(blocks[5].marker).toBe("*");
    expect(blocks[6]).toMatchObject({ indent: "  ", ordinal: 3, marker: ")" });
    expect([blocks[7].checked, blocks[8].checked]).toEqual([true, false]);
  });

  it("構文記号の後に空白がない行・4 段以上の見出しは段落として扱う", () => {
    expect(kinds(parseLiveBlocks("#見出し\n#### 四\n>引用\n-a\n1.a"))).toEqual(Array(5).fill("paragraph"));
  });

  it("フェンスは閉じフェンスまでを 1 ブロックにし、言語名を保持する", () => {
    const blocks = parseLiveBlocks("前\n```ts\nconst a = 1;\n\n# 見出しではない\n```\n後");
    expect(kinds(blocks)).toEqual(["paragraph", "code_fence", "paragraph"]);
    expect(blocks[1]).toMatchObject({ lang: "ts", content: "const a = 1;\n\n# 見出しではない", marker: "```" });
    expect(kinds(parseLiveBlocks("~~~~\n~~~\nx"))).toEqual(["code_fence"]);
  });

  it("どのような入力でもラウンドトリップが 1 文字も欠けずに一致する", () => {
    const samples = [
      "",
      "\n",
      "\n\n\n",
      "   ",
      "# ",
      "#",
      "a\r\n\r\nb\r\n",
      "```",
      "```\n",
      "```\n```",
      "```\n\n```",
      "```js\nx\n```\n\n",
      "~~~\nunclosed\n\n",
      "  - [X] 大文字\n\t* タブ\n10. 十\n> \n>\n- \n",
      "末尾空白  \n\n\n",
      "混在 **太字** `code` [link](https://example.com)\n## 見出し #",
    ];
    for (const raw of samples) {
      expect(serializeLiveBlocks(parseLiveBlocks(raw))).toBe(raw);
    }
  });
});

describe("位置変換", () => {
  it("ローカル位置と全文位置を相互変換し、構文記号内は本文端へ丸める", () => {
    const raw = "# Title\n- item\n```js\ncode\n```";
    const blocks = parseLiveBlocks(raw);
    expect(localOffsetToGlobal(blocks, blocks[1].id, 2)).toBe(raw.indexOf("item") + 2);
    expect(localOffsetToGlobal(blocks, blocks[2].id, 0)).toBe(raw.indexOf("code"));
    expect(localOffsetToGlobal(blocks, "missing", 3)).toBe(0);
    expect(globalOffsetToLocal(blocks, raw.indexOf("item") + 3)).toEqual({ index: 1, id: blocks[1].id, offset: 3 });
    expect(globalOffsetToLocal(blocks, 0)).toMatchObject({ index: 0, offset: 0 });
    expect(globalOffsetToLocal(blocks, raw.indexOf("- item"))).toMatchObject({ index: 1, offset: 0 });
    expect(globalOffsetToLocal(blocks, raw.length)).toMatchObject({ index: 2, offset: 4 });
    expect(globalOffsetToLocal(blocks, 999)).toMatchObject({ index: 2, offset: 4 });
  });
});

describe("reconcileLiveBlockIds", () => {
  it("前後の一致行と書き換えた行の ID を引き継ぎ、挿入行だけ新しい ID にする", () => {
    const prev = parseLiveBlocks("a\nb\nc");
    const next = reconcileLiveBlockIds(prev, parseLiveBlocks("a\nB\nnew\nc"));
    expect(next.map((b) => b.id)).toEqual([prev[0].id, prev[1].id, next[2].id, prev[2].id]);
    expect(new Set(next.map((b) => b.id)).size).toBe(4);
    expect(prev.map((b) => b.id)).not.toContain(next[2].id);
    const shrunk = reconcileLiveBlockIds(prev, parseLiveBlocks("a\nc"));
    expect(shrunk.map((b) => b.id)).toEqual([prev[0].id, prev[2].id]);
  });
});

describe("入力ルール", () => {
  const typed = (prefixLine: string, content: string) => withContent(parseLiveBlocks(prefixLine)[0], content);

  it("構文記号が成立した瞬間だけ変換し、Undo で戻した記号は再変換しない", () => {
    expect(applyInputRule(typed("", "# "), "#")).toMatchObject({ kind: "heading", level: 1, content: "", prefix: "# " });
    expect(applyInputRule(typed("", "## あ"), "##あ")).toMatchObject({ kind: "heading", level: 2, content: "あ" });
    expect(applyInputRule(typed("", "> "), ">")).toMatchObject({ kind: "blockquote" });
    expect(applyInputRule(typed("", "* "), "*")).toMatchObject({ kind: "bullet_item", marker: "*" });
    expect(applyInputRule(typed("", "12. "), "12.")).toMatchObject({ kind: "ordered_item", ordinal: 12 });
    expect(applyInputRule(typed("- x", "[ ] "), "[ ]")).toMatchObject({ kind: "task_item", checked: false });
    expect(applyInputRule(typed("", "# a"), "# ")).toBeNull();
    expect(applyInputRule(typed("# x", "# y"), "y")).toBeNull();
    expect(applyInputRule(typed("", "abc"), "ab")).toBeNull();
  });

  it("フェンス + Space / Enter でコードブロックへ変換し、閉じフェンスを補う", () => {
    const fence = applyInputRule(typed("", "```py "), "```py")!;
    expect(fence).toMatchObject({ kind: "code_fence", lang: "py", prefix: "```py\n", content: "", suffix: "\n```" });
    expect(codeFenceFromParagraph(typed("", "~~~"), "enter")).toMatchObject({ prefix: "~~~\n", suffix: "\n~~~" });
    expect(codeFenceFromParagraph(typed("", "```a b"), "enter")).toBeNull();
    expect(applyInputRule(fence, "")).toBeNull();
  });

  it("本文のないフェンスへ書き込むと区切りの改行を補う", () => {
    const [open] = parseLiveBlocks("```");
    expect(serializeLiveBlocks([withContent(open, "x")])).toBe("```\nx");
    const [empty] = parseLiveBlocks("```\n```");
    expect(serializeLiveBlocks([withContent(empty, "x")])).toBe("```\nx\n```");
  });
});

describe("リスト継続", () => {
  it("同じインデント・記号で次項目を作り、タスクは未完了、番号は +1 する", () => {
    const [bullet, task, ordered, quote, heading] = parseLiveBlocks("  * a\n- [x] t\n3) n\n> q\n# h");
    expect(continuationBlock(bullet, "rest")).toMatchObject({ kind: "bullet_item", prefix: "  * ", content: "rest" });
    expect(continuationBlock(task, "")).toMatchObject({ kind: "task_item", prefix: "- [ ] ", checked: false });
    expect(continuationBlock(ordered, "")).toMatchObject({ kind: "ordered_item", prefix: "4) ", ordinal: 4 });
    expect(continuationBlock(quote, "")).toMatchObject({ kind: "blockquote", prefix: "> " });
    expect(continuationBlock(heading, "")).toBeNull();
  });

  it("後続の連番を詰めて振り直し、インデントの異なる項目で止める", () => {
    const blocks = parseLiveBlocks("1. a\n2. new\n2. b\n3. c\n  1. sub\n4. d");
    expect(serializeLiveBlocks(renumberOrderedFrom(blocks, 2))).toBe("1. a\n2. new\n3. b\n4. c\n  1. sub\n4. d");
  });

  it("タスクのチェック状態を切り替える", () => {
    const [task] = parseLiveBlocks("  + [X] done");
    expect(serializeLiveBlocks([setTaskChecked(task, false)])).toBe("  + [ ] done");
  });
});

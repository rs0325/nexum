import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import FileViewerModal from "../file-viewer/FileViewerModal";
import {
  resetPromptSettingsForTests,
  setDefaultMessageViewMode,
} from "../composer/promptSettingsStore";
import {
  classifyImageSource,
  classifyLinkUrl,
  markdownToPlainText,
  parseDelimitedText,
  tableToCsv,
  tableToMarkdown,
} from "./clipboardFormatters";
import { buildSandboxedSrcDoc, SANDBOX_CSP_CONTENT } from "./HtmlSandboxBlock";
import { LocalImagePreview } from "./LocalImagePreview";
import { sanitizeMermaidSvg } from "./MermaidBlock";
import { marked } from "marked";
import { clearMarkdownLexCache, LinkActionContext, RichMessageView, type LinkActionContextValue } from "./RichMessageView";
import type { RpcCaller } from "../daemon-client";

const mermaidInitializeMock = vi.fn();
const mermaidRenderMock = vi.fn();

vi.mock("mermaid", () => ({
  default: {
    initialize: (...args: unknown[]) => mermaidInitializeMock(...args),
    render: (...args: unknown[]) => mermaidRenderMock(...args),
  },
}));

const writeTextMock = vi.fn<(text: string) => Promise<void>>();

describe("長大本文の表示範囲", () => {
  it("段階展開でも全文を解析せず、コピーと分割表示は末尾まで保持する", async () => {
    const text = "# 見出し\n" + "0123456789abcde\n".repeat(31_500) + "終端";
    const lexer = vi.spyOn(marked, "lexer");
    try {
      const { container } = render(<RichMessageView text={text} />);
      expect(lexer.mock.calls[0][0].split("\n")).toHaveLength(201);
      expect(container.textContent).not.toContain("終端");
      fireEvent.click(screen.getByText("Markdown コピー"));
      expect(writeTextMock).toHaveBeenCalledWith(text);
      fireEvent.click(screen.getByText("テキストコピー"));
      expect(writeTextMock).toHaveBeenCalledWith(text.slice(2));
      fireEvent.click(screen.getByText("続きを表示"));
      expect(lexer.mock.calls.at(-1)![0].split("\n")).toHaveLength(601);
      fireEvent.click(screen.getByText("全文を表示"));
      const chunks = () => Array.from(container.querySelectorAll(".rm-chunk"), (el) => el.textContent!);
      expect(chunks().join("")).toBe(text);
      expect(chunks().every((chunk) => chunk.length <= 16_000 && chunk.split("\n").length <= 201)).toBe(true);
      fireEvent.click(screen.getByText("生テキスト"));
      expect(chunks().join("")).toBe(text);
      expect(lexer.mock.calls.every(([source]) => source.length <= 36_000)).toBe(true);
      await act(async () => {});
    } finally {
      lexer.mockRestore();
    }
  });

  it.each(["mermaid", "html", "css", "csv", "tsv"])("%s の切断部分を通常コードで表示する", (lang) => {
    const text = "  ~~~~" + lang + "\n" + "データ\n".repeat(300) + "最新\n~~~~";
    const { container, rerender } = render(<RichMessageView text={text} />);
    expect(container.querySelector(".rm-code-block")).toBeTruthy();
    expect(container.querySelector("iframe")).toBeNull();
    expect(container.textContent).not.toContain("最新");
    rerender(<RichMessageView text={text} running />);
    expect(container.querySelector(".rm-code-block")?.textContent).toContain("最新");
  });

  it("長い単一行のサロゲートペアを分断しない", () => {
    const text = "あ".repeat(11_999) + "🌸" + "い".repeat(11_999);
    const { container, rerender } = render(<RichMessageView text={text} />);
    expect(container.querySelector(".rm-body")?.textContent).toBe("あ".repeat(11_999));
    rerender(<RichMessageView text={text} running />);
    expect(container.querySelector(".rm-body")?.textContent).toBe("い".repeat(11_999));
  });
});

it("段落内の単一改行を表示する", () => {
  const { container } = render(<RichMessageView text={"前半\n後半"} defaultMode="preview" />);
  const p = container.querySelector("p");
  expect(p?.querySelectorAll("br")).toHaveLength(1);
  expect(
    Array.from(p?.childNodes ?? [])
      .map((node) => (node.nodeName === "BR" ? "\n" : node.textContent))
      .join(""),
  ).toBe("前半\n後半");
});

beforeEach(() => {
  localStorage.clear();
  resetPromptSettingsForTests();
  writeTextMock.mockReset();
  writeTextMock.mockResolvedValue(undefined);
  Object.defineProperty(navigator, "clipboard", {
    value: { writeText: writeTextMock },
    configurable: true,
  });
  mermaidInitializeMock.mockReset();
  mermaidRenderMock.mockReset();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

it("ツールバーを省略しても Markdown 本文を整形する", () => {
  const { container } = render(<RichMessageView text="**補足**" defaultMode="preview" showToolbar={false} />);
  expect(container.querySelector(".rm-toolbar")).toBeNull();
  expect(container.querySelector("strong")?.textContent).toBe("補足");
});

describe("clipboardFormatters", () => {
  it("RFC 4180 CSV / TSV パースと変換を正確に行う", () => {
    const csv = 'Name,Note,Value\n"Alice, Jr.","He said ""hi""\nLine2",42\nBob,Plain,7\n';
    const rows = parseDelimitedText(csv, ",");
    expect(rows).toEqual([
      ["Name", "Note", "Value"],
      ["Alice, Jr.", 'He said "hi"\nLine2', "42"],
      ["Bob", "Plain", "7"],
    ]);

    const tsv = "ColA\tColB\n1\t2\n";
    expect(parseDelimitedText(tsv, "\t")).toEqual([
      ["ColA", "ColB"],
      ["1", "2"],
    ]);

    expect(tableToCsv(["A", "B"], [["x,y", 'a"b']])).toBe('A,B\n"x,y","a""b"');
    expect(tableToMarkdown(["A", "B"], [["1|2", "ok"]])).toBe(
      "| A | B |\n| --- | --- |\n| 1\\|2 | ok |",
    );
  });

  it("Markdown をプレーンテキストへ整形変換する", () => {
    const md = "# タイトル\n\n**重要** な `code` と [リンク](https://example.com)\n\n- [x] 完了\n- [ ] 未完了";
    const plain = markdownToPlainText(md);
    expect(plain).toContain("タイトル");
    expect(plain).toContain("重要 な code と リンク");
    expect(plain).toContain("[x] 完了");
    expect(plain).toContain("[ ] 未完了");
  });
});

describe("RichMessageView", () => {
  it("data-rich-message-root を持ち、GFM 要素とプレビュー/生テキスト切替・全体コピーが動作する", async () => {
    const md = [
      "# 見出し1",
      "",
      "**太字** と *斜体* と ~~取消線~~",
      "",
      "- [x] 完了タスク",
      "- [ ] 未完了タスク",
      "",
      "> 引用テキスト",
      "",
      "---",
    ].join("\n");

    const { container } = render(<RichMessageView text={md} />);
    const root = container.querySelector("[data-rich-message-root='true']");
    expect(root).toBeTruthy();
    expect(root?.getAttribute("data-view-mode")).toBe("preview");

    expect(container.querySelector("h1")?.textContent).toBe("見出し1");
    expect(container.querySelector("strong")?.textContent).toBe("太字");
    expect(container.querySelector("em")?.textContent).toBe("斜体");
    expect(container.querySelector("del")?.textContent).toBe("取消線");
    expect(container.querySelector("blockquote")?.textContent).toContain("引用テキスト");
    expect(container.querySelector("hr")).toBeTruthy();

    const checkboxes = container.querySelectorAll<HTMLInputElement>("input[type='checkbox']");
    expect(checkboxes.length).toBe(2);
    expect(checkboxes[0].checked).toBe(true);
    expect(checkboxes[1].checked).toBe(false);

    // Markdown コピー
    fireEvent.click(screen.getByRole("button", { name: "Markdown コピー" }));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith(md));

    // プレーンテキストコピー
    fireEvent.click(screen.getByRole("button", { name: "テキストコピー" }));
    await waitFor(() => {
      const lastArg = writeTextMock.mock.calls.at(-1)?.[0] ?? "";
      expect(lastArg).toContain("見出し1");
      expect(lastArg).not.toContain("**太字**");
    });

    // 生テキストへ切替
    fireEvent.click(screen.getByRole("button", { name: "生テキスト" }));
    expect(root?.getAttribute("data-view-mode")).toBe("raw");
    expect(container.querySelector(".rm-raw-pre")?.textContent).toBe(md);
  });

  it("promptSettingsStore の既定表示モードに連動する", () => {
    setDefaultMessageViewMode("raw");
    const { container } = render(<RichMessageView text="**raw default**" />);
    expect(container.querySelector("[data-rich-message-root='true']")?.getAttribute("data-view-mode")).toBe(
      "raw",
    );
  });

  it("GFM テーブルを描画し Markdown / CSV 形式でコピーできる", async () => {
    const md = "| Name | Score |\n| --- | --- |\n| Alice | 100 |\n| Bob, Jr. | 85 |";
    const { container } = render(<RichMessageView text={md} />);

    const tableBlock = container.querySelector("[data-rich-block='table']");
    expect(tableBlock).toBeTruthy();
    expect(tableBlock?.querySelectorAll("thead th").length).toBe(2);
    expect(tableBlock?.querySelectorAll("tbody tr").length).toBe(2);

    const buttons = tableBlock!.querySelectorAll("button");
    fireEvent.click(buttons[0]); // Markdown コピー
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith(
        "| Name | Score |\n| --- | --- |\n| Alice | 100 |\n| Bob, Jr. | 85 |",
      ),
    );

    fireEvent.click(buttons[1]); // CSV コピー
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith('Name,Score\nAlice,100\n"Bob, Jr.",85'),
    );
  });

  it("CSV / TSV コードブロックを整形テーブル描画し CSV / Markdown コピーできる", async () => {
    const md = "```csv\nItem,Price\nApple,120\nOrange,150\n```";
    const { container } = render(<RichMessageView text={md} />);

    const csvBlock = container.querySelector("[data-rich-block='csv']");
    expect(csvBlock).toBeTruthy();
    expect(csvBlock?.querySelectorAll("tbody tr").length).toBe(2);

    const copyCsvBtn = Array.from(csvBlock!.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("CSV"),
    );
    expect(copyCsvBtn).toBeTruthy();
    fireEvent.click(copyCsvBtn!);
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith("Item,Price\nApple,120\nOrange,150"));

    const copyMdBtn = Array.from(csvBlock!.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Markdown"),
    );
    fireEvent.click(copyMdBtn!);
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith("| Item | Price |\n| --- | --- |\n| Apple | 120 |\n| Orange | 150 |"),
    );
  });

  it("Mermaid ブロックを遅延描画し XSS ベクタを厳格サニタイズする", async () => {
    mermaidRenderMock.mockResolvedValue({
      svg: [
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 40" onload="alert(1)">',
        "<script>alert('xss')</script>",
        "<foreignObject><div>evil</div></foreignObject>",
        '<a href="javascript:alert(2)"><rect width="10" height="10" onclick="alert(3)" /></a>',
        "<text x=\"10\" y=\"20\">SafeNode</text>",
        "</svg>",
      ].join(""),
    });

    const sanitized = sanitizeMermaidSvg(
      '<svg onload="x()"><script>bad()</script><foreignObject><p>no</p></foreignObject><a href="javascript:void(0)"><text>OK</text></a></svg>',
    );
    expect(sanitized).not.toContain("<script");
    expect(sanitized).not.toContain("foreignObject");
    expect(sanitized).not.toContain("onload");
    expect(sanitized).not.toContain("javascript:");

    const md = "```mermaid\nflowchart LR\n  A --> B\n```";
    const { container } = render(<RichMessageView text={md} />);

    await waitFor(() => {
      expect(container.querySelector(".rm-mermaid-canvas svg")).toBeTruthy();
    });

    const svg = container.querySelector(".rm-mermaid-canvas svg")!;
    expect(svg.querySelector("script")).toBeNull();
    expect(svg.querySelector("foreignObject")).toBeNull();
    expect(svg.getAttribute("onload")).toBeNull();
    expect(svg.querySelector("a")?.getAttribute("href")).toBeNull();
    expect(svg.textContent).toContain("SafeNode");
  });

  it("Mermaid 構文エラー時にエラー案内と生ソースを安全表示する", async () => {
    mermaidRenderMock.mockRejectedValue(new Error("Syntax error in text"));
    const md = "```mermaid\ninvalid >>> diagram\n```";
    const { container } = render(<RichMessageView text={md} />);

    await waitFor(() => {
      expect(container.querySelector(".rm-mermaid-error")).toBeTruthy();
    });
    expect(container.querySelector(".rm-mermaid-error")?.textContent).toContain("invalid >>> diagram");
  });

  it("HTML / CSS ブロックを sandbox=\"\" + referrerPolicy=\"no-referrer\" + CSP メタ付き iframe で描画する", () => {
    const md = "```html\n<div class=\"card\">Hello</div><script>alert(1)</script>\n```";
    const { container } = render(<RichMessageView text={md} />);

    const iframe = container.querySelector("iframe.rm-sandbox-iframe");
    expect(iframe).toBeTruthy();
    expect(iframe?.getAttribute("sandbox")).toBe("");
    expect(iframe?.getAttribute("referrerpolicy")).toBe("no-referrer");

    const srcDoc = iframe?.getAttribute("srcdoc") ?? "";
    expect(srcDoc).toContain(SANDBOX_CSP_CONTENT);
    expect(srcDoc).toContain('<div class="card">Hello</div>');
    expect(srcDoc).not.toContain("<script>");
  });

  it("javascript: / data: リンクおよび生 HTML を遮断し、file:/// は安全チップ化する", () => {
    const md = [
      "[危険](javascript:alert(1))",
      "[データ](data:text/html,<script>alert(1)</script>)",
      "[安全](https://example.com/docs)",
      "[ローカル](file:///C:/repo/README.md)",
      "",
      '<img src=x onerror="alert(1)">',
    ].join("\n\n");

    const { container } = render(<RichMessageView text={md} />);

    const anchors = Array.from(container.querySelectorAll("a"));
    expect(anchors.length).toBe(1);
    expect(anchors[0].getAttribute("href")).toBe("https://example.com/docs");
    expect(anchors[0].getAttribute("rel")).toContain("noopener");

    const blocked = container.querySelectorAll("[data-blocked-link='true']");
    expect(blocked.length).toBe(2);

    const fileChip = container.querySelector("[data-local-file-path='C:/repo/README.md']");
    expect(fileChip).toBeTruthy();

    // 生 HTML の img タグは DOM 要素として評価されずエスケープ文字列になっていること。
    expect(container.querySelector("img")).toBeNull();
  });

  it("ローカル動画だけを再生し、破棄時に URL を解放する", async () => {
    const revoke = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => {});
    const previewImage = vi.fn().mockResolvedValue({ mime_type: "video/mp4", data_base64: "AQ==" });
    const { container, unmount } = render(
      <RichMessageView text={"![動画](./a.mp4)\n\n[録画](./b.mp4)\n\n![外部](https://example.org/movie.mp4)"} previewImage={previewImage} />,
    );
    const pause = vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
    await waitFor(() => expect(container.querySelectorAll("video:not([controls])")).toHaveLength(2));
    expect(container.querySelectorAll(".rm-media-play-overlay")).toHaveLength(2);
    const thumb = container.querySelector("video")!;
    fireEvent.loadedMetadata(thumb);
    expect(thumb.currentTime).toBe(0.001);
    fireEvent.click(thumb);
    const player = screen.getByRole("dialog").querySelector("video[controls]");
    expect(player?.getAttribute("src")).toBe(thumb.src);
    fireEvent.click(player!);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.querySelector("video[controls]")).toBeNull();
    expect(pause).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(thumb.parentElement);
    fireEvent.click(thumb);
    expect(container.querySelector("a[href='https://example.org/movie.mp4']")).toBeTruthy();
    expect(container.querySelector("img")).toBeNull();
    expect(previewImage).toHaveBeenCalledTimes(2);
    const urls = Array.from(container.querySelectorAll("video"), (v) => v.src);
    unmount();
    expect(pause).toHaveBeenCalledTimes(2);
    expect(document.querySelector("[data-media-lightbox-root]")).toBeNull();
    for (const url of urls) expect(revoke).toHaveBeenCalledWith(url);
    revoke.mockRestore();
  });

  it.each(["image/png", "video/mp4"])("画面外の %s は可視化まで取得せず、破棄時にURLを解放する", async (mime) => {
    let notify!: (visible: boolean) => void;
    vi.stubGlobal("IntersectionObserver", class {
      constructor(callback: (entries: { isIntersecting: boolean }[]) => void) {
        notify = (isIntersecting) => callback([{ isIntersecting }]);
      }
      observe() {}
      disconnect() {}
    });
    const create = vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:visible");
    const revoke = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => {});
    try {
      const previewImage = vi.fn().mockResolvedValue({ mime_type: mime, data_base64: "AQ==" });
      const src = mime === "image/png" ? "./a.png" : "./a.mp4";
      const view = render(<LocalImagePreview src={src} previewImage={previewImage} />);
      act(() => notify(false));
      expect(previewImage).not.toHaveBeenCalled();
      expect(create).not.toHaveBeenCalled();
      await act(async () => notify(true));
      expect(previewImage).toHaveBeenCalledWith(src);
      expect(view.container.querySelector("video,img")?.getAttribute("src")).toBe("blob:visible");
      view.unmount();
      expect(revoke).toHaveBeenCalledWith("blob:visible");
    } finally {
      create.mockRestore();
      revoke.mockRestore();
      vi.unstubAllGlobals();
    }
  });

  it("ローカル画像は previewImage で ObjectURL 描画しアンマウント時に revokeObjectURL を必ず呼ぶ", async () => {
    const createObjectUrlSpy = vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:nexum-test-1");
    const revokeObjectUrlSpy = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => {});
    const previewImage = vi.fn().mockResolvedValue({
      mime_type: "image/png",
      byte_length: 4,
      data_base64: "iVBORw==",
    });

    const md = [
      "![ローカル図](./docs/diagram.png)",
      "![外部図](https://example.com/logo.png)",
    ].join("\n\n");

    const { container, unmount } = render(
      <RichMessageView text={md} previewImage={previewImage} />,
    );

    await waitFor(() => {
      const localImg = container.querySelector("img[src='blob:nexum-test-1']");
      expect(localImg).toBeTruthy();
    });

    expect(previewImage).toHaveBeenCalledWith("./docs/diagram.png");
    expect(createObjectUrlSpy).toHaveBeenCalledTimes(1);

    const extImg = container.querySelector("img[src='https://example.com/logo.png']");
    expect(extImg).toBeTruthy();
    expect(extImg?.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(extImg?.getAttribute("loading")).toBe("lazy");
    expect(container.querySelectorAll(".is-image .rm-media-thumb-img")).toHaveLength(2);
    const trigger = container.querySelector(".rm-media-thumb")!;
    const overflow = document.body.style.overflow;
    fireEvent.keyDown(trigger, { key: "Enter" });
    const dialog = screen.getByRole("dialog", { name: "ローカル図" });
    expect(dialog.querySelector("img")?.getAttribute("src")).toBe("blob:nexum-test-1");
    expect(document.body.style.overflow).toBe("hidden");
    const [copy, close] = within(dialog).getAllByRole("button");
    expect(document.activeElement).toBe(close);
    fireEvent.keyDown(close, { key: "Tab" });
    expect(document.activeElement).toBe(copy);
    fireEvent.keyDown(copy, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(close);
    fireEvent.keyDown(window, { key: "Escape", isComposing: true });
    fireEvent.keyDown(window, { key: "Escape", keyCode: 229 });
    expect(dialog.isConnected).toBe(true);
    fireEvent.click(close);
    expect(dialog.isConnected).toBe(false);
    expect(document.activeElement).toBe(trigger);
    expect(document.body.style.overflow).toBe(overflow);
    fireEvent.keyDown(extImg!.parentElement!, { key: " " });
    const image = screen.getByRole("dialog").querySelector("img")!;
    expect(image.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(image.getAttribute("loading")).toBe("lazy");
    fireEvent.click(image);
    fireEvent.click(document.querySelector(".rm-lightbox-stage")!);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(previewImage).toHaveBeenCalledTimes(1);
    expect(createObjectUrlSpy).toHaveBeenCalledTimes(1);

    unmount();
    expect(revokeObjectUrlSpy).toHaveBeenCalledWith("blob:nexum-test-1");
  });

  it("空白と改行を挟む画像だけをまとめ、本文混在段落で区切る", () => {
    const { container } = render(<RichMessageView text={"![](a.png)  \n![](b.png) <br> ![](c.png)\n\n本文 ![](d.png)\n\n![](e.png)"} />);
    expect(Array.from(container.querySelectorAll(".rm-media-grid"), (grid) => grid.children.length)).toEqual([3, 1]);
    expect(container.querySelector("p.rm-paragraph [data-local-image]")).toBeTruthy();
  });

  it.each([
    ["windows", "フォトで開く"], ["macos", "プレビューで開く"], ["linux", "画像ビューアで開く"],
    [null, "フォトで開く"],
  ] as const)("画像メニューのラベルと利用可否を切り替える（%s）", (platform, label) => {
    const openImageInViewer = vi.fn().mockResolvedValue(undefined);
    if (platform) vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", { platform, openImageInViewer });
    const view = (remoteSession: boolean, workspaceId = "ws") => (
      <LinkActionContext.Provider value={{ workspaceId, remoteSession, onOpenFile: vi.fn() }}>
        <RichMessageView text="[画像](a.PNG)" />
      </LinkActionContext.Provider>
    );
    const { rerender } = render(view(false));
    fireEvent.contextMenu(screen.getByRole("button", { name: "画像" }));
    const item = screen.getByRole("menuitem", { name: label });
    expect(screen.getAllByRole("menuitem")[0]).toBe(item);
    fireEvent.click(item);
    expect(openImageInViewer).toHaveBeenCalledTimes(platform ? 1 : 0);
    fireEvent.keyDown(window, { key: "Escape" });
    for (const disabledView of [view(true), view(false, "")]) {
      rerender(disabledView);
      fireEvent.contextMenu(screen.getByRole("button", { name: "画像" }));
      fireEvent.click(screen.getByRole("menuitem", { name: label }));
      expect(openImageInViewer).toHaveBeenCalledTimes(platform ? 1 : 0);
      fireEvent.keyDown(window, { key: "Escape" });
    }
    vi.unstubAllGlobals();
  });

  it("画像と動画の各記法でローカルパスのコピー、ビューア起動、右クリックを提供する", async () => {
    const onOpenFile = vi.fn();
    const previewImage = vi.fn(async (path: string) => ({
      mime_type: path.endsWith(".png") ? "image/png" : "video/mp4", data_base64: "AQ==", byte_length: 1,
    }));
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
    const { container } = render(
      <LinkActionContext.Provider value={{ onOpenFile }}>
        <RichMessageView text={"![](./a.png)\n\n[動画](./b.mp4)\n\n./c.mp4"} previewImage={previewImage} />
      </LinkActionContext.Provider>,
    );
    await waitFor(() => expect(container.querySelectorAll(".rm-media-thumb")).toHaveLength(3));
    expect(container.querySelector(".rm-local-image-caption")).toBeNull();
    expect(container.querySelector(".rm-media-grid")?.children).toHaveLength(3);
    expect(container.querySelector(".rm-media-thumb")?.getAttribute("title")).toBe("./a.png");
    const thumbs = container.querySelectorAll(".rm-media-thumb");
    for (const [i, path] of ["./a.png", "./b.mp4", "./c.mp4"].entries()) {
      fireEvent.click(thumbs[i]);
      const dialog = within(screen.getByRole("dialog"));
      await act(async () => fireEvent.click(dialog.getByRole("button", { name: "フルパスをコピー" })));
      expect(writeTextMock).toHaveBeenLastCalledWith(path);
      fireEvent.click(dialog.getByRole("button", { name: "ファイルビューア" }));
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(onOpenFile).toHaveBeenLastCalledWith({ path });
    }
    fireEvent.contextMenu(thumbs[0]);
    expect(screen.getByRole("menu")).toBeTruthy();
  });

  it("Markdown の画像を開いたときは最初の Escape でファイルビューアを閉じない", async () => {
    const onClose = vi.fn();
    const rpc = (async (method: string) => method === "fs.list_dir"
      ? { entries: [], root_path: "/repo", relative_path: "", current_path: "/repo" }
      : {
          resolved_path: "/repo/doc.md", relative_path: "doc.md", root_path: "/repo", file_name: "doc.md",
          byte_length: 32, is_binary: false, truncated: false, content_kind: "utf8_text",
          content: "![図](https://example.org/a.png)",
        }) as RpcCaller;
    render(<FileViewerModal rpc={rpc} workspaceId="w" sessionId="s" workspaceRoot="/repo"
      initialTarget={{ path: "/repo/doc.md" }} onClose={onClose} />);
    fireEvent.click(await screen.findByRole("button", { name: "プレビュー" }));
    fireEvent.click(await screen.findByAltText("図"));
    expect(document.querySelector("[data-media-lightbox-root]")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.querySelector("[data-media-lightbox-root]")).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("辞書 renderText を本文のみに適用し、インラインコード・コードブロック・CSV・HTML 内には一切適用しない", () => {
    const renderText = vi.fn((text: string) =>
      text.includes("API") ? <mark data-glossary-hit="true">{text}</mark> : text,
    );

    const md = [
      "本文の API を確認します。インライン `API` は対象外。",
      "",
      "```ts",
      "const API = 'secret';",
      "```",
      "",
      "```csv",
      "Key,Val",
      "API,1",
      "```",
    ].join("\n");

    const { container } = render(<RichMessageView text={md} renderText={renderText} />);

    // 本文には適用される
    const marks = container.querySelectorAll("mark[data-glossary-hit='true']");
    expect(marks.length).toBeGreaterThan(0);

    // インラインコード・コードブロック・CSV 内には mark が入らない
    expect(container.querySelector(".rm-inline-code mark")).toBeNull();
    expect(container.querySelector(".rm-code-block mark")).toBeNull();
    expect(container.querySelector(".rm-csv-block mark")).toBeNull();
  });

  it("コードブロックを言語指定でシンタックスハイライトし、コピーは元のコード文字列を使う", async () => {
    const code = "fn main() {\n    let s = \"x\"; // c\n}";
    const { container } = render(<RichMessageView text={["```rust", code, "```"].join("\n")} />);
    const el = container.querySelector<HTMLElement>(".rm-code-block code")!;
    expect(el.textContent).toBe(code);

    await waitFor(() => expect(el.dataset.highlighted).toBe("true"));
    expect(el.textContent).toBe(code);
    expect([...el.querySelectorAll(".nx-tok-keyword")].map((node) => node.textContent)).toEqual(["fn", "let"]);
    expect(el.querySelector(".nx-tok-string")?.textContent).toBe('"x"');
    expect(el.querySelector(".nx-tok-comment")?.textContent).toBe("// c");

    fireEvent.click(within(container.querySelector<HTMLElement>(".rm-code-block")!).getByRole("button", { name: /コピー/ }));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith(code));
  });

  it("Mermaid SVG ホワイトリスト: SMIL・x:href・外部 use・@import/CSS エスケープを遮断し camelCase タグと連番 renderId を保持する", async () => {
    const rawSvg = [
      '<svg xmlns="http://www.w3.org/2000/svg" xmlns:x="http://www.w3.org/1999/xlink" viewBox="0 0 120 60">',
      "<defs>",
      '<clipPath id="clip-1"><rect width="10" height="10" /></clipPath>',
      '<linearGradient id="grad-1"><stop offset="0%" stop-color="#000" /></linearGradient>',
      "</defs>",
      "<style>@import url(https://evil.example/a.css); body { color: red; background: \\75\\72\\6c(https://evil.example/b.png); } .node { fill: url(#grad-1); }</style>",
      '<a href="https://example.com/safe"><set attributeName="href" to="javascript:alert(1)" /><text>Link</text></a>',
      '<a x:href="javascript:alert(2)"><text>BadPrefix</text></a>',
      '<use href="https://evil.example/icon.svg#x" />',
      '<use href="#clip-1" />',
      '<image href="https://evil.example/leak.png" />',
      "</svg>",
    ].join("");

    const sanitized = sanitizeMermaidSvg(rawSvg, "nx-mermaid-scope");
    expect(sanitized).not.toContain("<set");
    expect(sanitized).not.toContain("<image");
    expect(sanitized).not.toContain("javascript:");
    expect(sanitized).not.toContain("evil.example");
    expect(sanitized).not.toContain("@import");
    expect(sanitized).toContain("<clipPath");
    expect(sanitized).toContain("<linearGradient");
    expect(sanitized).toContain("#nx-mermaid-scope .node");
    expect(sanitized).toContain('href="#clip-1"');
    expect(sanitized).toContain('target="_blank"');
    expect(sanitized).toContain('rel="noopener noreferrer"');

    // 高速更新時に単調増加連番の異なる renderId が採番されること
    mermaidRenderMock.mockResolvedValue({
      svg: '<svg xmlns="http://www.w3.org/2000/svg"><defs><clipPath id="c1"><rect width="4" height="4" /></clipPath></defs><text>V1</text></svg>',
    });
    const { container, rerender } = render(
      <RichMessageView text={"```mermaid\ngraph LR\nA-->B\n```"} />,
    );
    await waitFor(() => expect(mermaidRenderMock).toHaveBeenCalledTimes(1));

    rerender(<RichMessageView text={"```mermaid\ngraph LR\nA-->C\n```"} />);
    await waitFor(() => expect(mermaidRenderMock).toHaveBeenCalledTimes(2));

    const firstId = mermaidRenderMock.mock.calls[0][0] as string;
    const secondId = mermaidRenderMock.mock.calls[1][0] as string;
    expect(firstId).not.toBe(secondId);
    expect(container.querySelector("clipPath")).toBeTruthy();
  });

  it("HtmlSandboxBlock はコメント内 <head>・既存 CSP・base・meta refresh・script を除去し head 先頭へ厳格 CSP を注入する", () => {
    const hostileHtml = [
      "<!-- <head> -->",
      '<html><head><meta http-equiv="Content-Security-Policy" content="default-src *">',
      '<meta http-equiv="refresh" content="0;url=https://evil.example">',
      '<base href="https://evil.example/">',
      "</head><body><script>alert(1)</script><p>Safe</p></body></html>",
    ].join("");

    const srcDoc = buildSandboxedSrcDoc(hostileHtml, "html");
    const parsed = new DOMParser().parseFromString(srcDoc, "text/html");

    expect(parsed.querySelectorAll("script").length).toBe(0);
    expect(parsed.querySelectorAll("base").length).toBe(0);
    const metas = Array.from(parsed.querySelectorAll("meta[http-equiv]"));
    expect(metas.length).toBe(1);
    expect(metas[0].getAttribute("http-equiv")).toBe("Content-Security-Policy");
    expect(metas[0].getAttribute("content")).toBe(SANDBOX_CSP_CONTENT);
    expect(parsed.head.firstElementChild).toBe(metas[0]);
    expect(parsed.body.textContent).toContain("Safe");
  });

  it("LocalImagePreview は src 変更時に旧 objectUrl を即時クリアし、image/svg+xml を拒否する", async () => {
    const createObjectUrlSpy = vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:nexum-first");
    const revokeObjectUrlSpy = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => {});

    const deferred: {
      resolve?: (v: { mime_type: string; byte_length: number; data_base64: string }) => void;
    } = {};
    const previewImage = vi
      .fn()
      .mockResolvedValueOnce({
        mime_type: "image/png",
        byte_length: 4,
        data_base64: "iVBORw==",
      })
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            deferred.resolve = resolve;
          }),
      );

    const { container, rerender } = render(
      <LocalImagePreview src="./a.png" alt="A" previewImage={previewImage} />,
    );
    await waitFor(() => {
      expect(container.querySelector("img[src='blob:nexum-first']")).toBeTruthy();
    });

    // src 変更直後は旧 blob URL が残留せず loading フォールバックへ戻る
    rerender(<LocalImagePreview src="./b.svg" alt="B" previewImage={previewImage} />);
    expect(container.querySelector("img[src='blob:nexum-first']")).toBeNull();
    expect(revokeObjectUrlSpy).toHaveBeenCalledWith("blob:nexum-first");
    expect(container.querySelector("[data-local-image='loading']")).toBeTruthy();

    // image/svg+xml が返っても ObjectURL を作らずエラーフォールバックにする
    deferred.resolve?.({
      mime_type: "image/svg+xml",
      byte_length: 12,
      data_base64: btoa("<svg></svg>"),
    });
    await waitFor(() => {
      expect(container.querySelector("[data-local-image='error']")).toBeTruthy();
    });
    expect(createObjectUrlSpy).toHaveBeenCalledTimes(1);
    expect(container.querySelector("img")).toBeNull();
  });

  it("UNC パスリンク遮断・巨大テーブルの非再帰/非スプレッド Markdown 変換・CSV 最大列数補完が動作する", () => {
    expect(classifyLinkUrl("\\\\fileserver\\share\\secret.txt")).toEqual({ kind: "blocked" });
    expect(tableToMarkdown(["A", "B"], [["x\ry", "z"]])).toBe("| A | B |\n| --- | --- |\n| x<br>y | z |");

    // 巨大行数でもスタックオーバーフローを起こさないこと
    const largeRows = Array.from({ length: 120_000 }, () => ["1", "2"]);
    const largeMd = tableToMarkdown(["C1", "C2"], largeRows);
    expect(largeMd.startsWith("| C1 | C2 |")).toBe(true);

    // ヘッダより列数が多い行がある CSV でも全列描画されること
    const md = "```csv\nA,B\n1,2,3\n```";
    const { container } = render(<RichMessageView text={md} />);
    expect(container.querySelectorAll(".rm-csv-block thead th").length).toBe(3);
    expect(container.querySelectorAll(".rm-csv-block tbody td").length).toBe(3);
  });

  it("Mermaid SVG サニタイザ: CRLF CSS エスケープ・プレゼンテーション属性外部 url()・image-set()・不正 scopeId を遮断し #fragment を保持する", () => {
    const hostileSvg = [
      '<svg xmlns="http://www.w3.org/2000/svg" id="bad id {}">',
      '<style>.a { background-image: image-set("https://evil.example/a.png" 1x); } .b { background-image: -webkit-image-set("https://evil.example/b.png" 1x); }</style>',
      '<rect style="background: \\75&#13;&#10;rl(https://evil.example/crlf.png)" width="10" height="10" />',
      '<rect filter="url(https://evil.example/x.svg#f)" fill="url(https://evil.example/g.svg#g)" marker-end="url(#arrow-1)" width="10" height="10" />',
      "</svg>",
    ].join("");

    const sanitized = sanitizeMermaidSvg(hostileSvg);
    expect(sanitized).not.toContain("evil.example");
    expect(sanitized).not.toContain("image-set");
    expect(sanitized).not.toContain("filter=");
    expect(sanitized).toContain('id="nx-mermaid-scoped"');
    expect(sanitized).toContain('marker-end="url(#arrow-1)"');
  });
});

describe("RichMessageView リンク操作（LinkActionContext）", () => {
  const md = [
    "[docs](https://example.com/docs)",
    "",
    "[設定](src/app.ts:42) と [レポート](out/report.html#L3)",
    "",
    "参照: `apps/web/src/main.tsx:7` と `npm run build`",
  ].join("\n");

  function renderWithContext(overrides: Partial<LinkActionContextValue> = {}) {
    const ctx: LinkActionContextValue = {
      workspaceId: "ws-1",
      workspaceRoot: "/repo",
      sessionId: "s-1",
      onOpenFile: vi.fn(),
      onOpenUrl: vi.fn(),
      onOpenHtmlInBrowser: vi.fn(),
      ...overrides,
    };
    const utils = render(
      <LinkActionContext.Provider value={ctx}>
        <RichMessageView text={md} />
      </LinkActionContext.Provider>,
    );
    return { ...utils, ctx };
  }

  function menuLabels(): string[] {
    const menu = screen.getByRole("menu");
    return within(menu)
      .getAllByRole("menuitem")
      .map((item) => item.textContent ?? "");
  }

  afterEach(() => {
    delete window.__NEXUM_DESKTOP_SHELL__;
  });

  it("Context 未提供時は従来どおり新規タブリンクとコピー専用チップで、行番号付きパスもチップ化する", () => {
    const { container } = render(<RichMessageView text={md} />);
    const anchor = container.querySelector("a.rm-link") as HTMLAnchorElement;
    expect(anchor.getAttribute("target")).toBe("_blank");
    expect(fireEvent.click(anchor)).toBe(true);
    expect(container.querySelector("[data-local-file-path='src/app.ts']")).toBeTruthy();
    expect(container.querySelector(".rm-file-chip-open")).toBeNull();
    expect(container.querySelector(".rm-inline-file-link")).toBeNull();
    fireEvent.contextMenu(anchor);
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("左クリックで URL は統合ブラウザー、ファイルは行番号付きでビューアへ振り分ける", () => {
    const { container, ctx } = renderWithContext();
    const anchor = container.querySelector("a.rm-link") as HTMLAnchorElement;
    expect(fireEvent.click(anchor)).toBe(false);
    expect(ctx.onOpenUrl).toHaveBeenCalledWith("https://example.com/docs");

    fireEvent.click(screen.getByRole("button", { name: "設定" }));
    expect(ctx.onOpenFile).toHaveBeenCalledWith({ path: "src/app.ts", startLine: 42 });

    const inline = container.querySelector(".rm-inline-file-link") as HTMLElement;
    expect(inline.textContent).toBe("apps/web/src/main.tsx:7");
    fireEvent.click(inline);
    expect(ctx.onOpenFile).toHaveBeenLastCalledWith({ path: "apps/web/src/main.tsx", startLine: 7 });
    fireEvent.keyDown(inline, { key: "Enter" });
    expect(ctx.onOpenFile).toHaveBeenCalledTimes(3);
    expect(container.querySelectorAll(".rm-inline-file-link")).toHaveLength(1);
  });

  it("ファイルチップとインラインパスに種別を付け、未知の拡張子と通常のコードには付けない", () => {
    const { container } = render(
      <LinkActionContext.Provider value={{ onOpenFile: vi.fn() }}>
        <RichMessageView
          text={"[実装](src/main.rs#L12-L20) [書庫](out/a.zip) `file:///C:/repo/App.tsx#L3` `npm run build`"}
        />
      </LinkActionContext.Provider>,
    );
    const chips = [...container.querySelectorAll(".rm-file-chip")];
    expect(chips.map((chip) => chip.getAttribute("data-file-kind"))).toEqual(["code-rust", null]);
    const codes = [...container.querySelectorAll("code")];
    expect(codes.map((code) => code.getAttribute("data-file-kind"))).toEqual(["code-ts", null]);
  });

  it("URL の右クリックで 3 項目メニューを出し、リンクコピー・デフォルトブラウザー起動を実行する", async () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const { container, ctx } = renderWithContext();
    const anchor = container.querySelector("a.rm-link") as HTMLAnchorElement;

    fireEvent.contextMenu(anchor);
    expect(menuLabels()).toEqual(["統合ブラウザーで開く", "デフォルトブラウザーで開く", "リンクをコピー"]);
    fireEvent.click(screen.getByRole("menuitem", { name: "リンクをコピー" }));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith("https://example.com/docs"));

    fireEvent.contextMenu(anchor);
    fireEvent.click(screen.getByRole("menuitem", { name: "デフォルトブラウザーで開く" }));
    await waitFor(() => expect(open).toHaveBeenCalledWith("https://example.com/docs", "_blank", "noopener,noreferrer"));

    fireEvent.contextMenu(anchor);
    fireEvent.click(screen.getByRole("menuitem", { name: "統合ブラウザーで開く" }));
    expect(ctx.onOpenUrl).toHaveBeenCalledWith("https://example.com/docs");
  });

  it("Web ではファイル名だけをコピーでき、実体のコピーと外部アプリ操作は無効になる", async () => {
    const { ctx } = renderWithContext();
    fireEvent.contextMenu(screen.getByRole("button", { name: "設定" }));
    expect((screen.getByRole("menuitem", { name: "ファイルのコピー" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("menuitem", { name: "ファイル名コピー" }));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith("app.ts"));
    fireEvent.contextMenu(screen.getByRole("button", { name: "設定" }));
    expect(menuLabels()).toEqual([
      "VS Code で開く",
      "エクスプローラーで表示",
      "ダウンロード",
      "ファイルのコピー",
      "ファイル名コピー",
      "相対パスをコピー",
      "フルパスをコピー",
    ]);
    expect((screen.getByRole("menuitem", { name: "VS Code で開く" }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole("menuitem", { name: "ダウンロード" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("menuitem", { name: "フルパスをコピー" }));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith("/repo/src/app.ts"));

    fireEvent.contextMenu(screen.getByRole("button", { name: "レポート" }));
    expect(menuLabels()).toEqual([
      "VS Code で開く",
      "エクスプローラーで表示",
      "ダウンロード",
      "ファイルのコピー",
      "ファイル名コピー",
      "相対パスをコピー",
      "フルパスをコピー",
      "統合ブラウザーで開く",
      "デフォルトブラウザーで開く",
    ]);
    expect(screen.getAllByRole("separator")).toHaveLength(1);
    expect((screen.getByRole("menuitem", { name: "デフォルトブラウザーで開く" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("menuitem", { name: "統合ブラウザーで開く" }));
    expect(ctx.onOpenHtmlInBrowser).toHaveBeenCalledWith({ path: "/repo/out/report.html", startLine: 3 });

    fireEvent.contextMenu(screen.getByRole("button", { name: "レポート" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "相対パスをコピー" }));
    await waitFor(() => expect(writeTextMock).toHaveBeenCalledWith("out/report.html"));
  });

  it("デスクトップでは VS Code・Finder 表示・ダウンロードを境界解決済みパスで実行し、失敗を表示する", async () => {
    const openFileWith = vi.fn(async () => undefined);
    const revealInExplorer = vi.fn(async () => {
      throw new Error("permission denied");
    });
    window.__NEXUM_DESKTOP_SHELL__ = {
      platform: "macos",
      openFileWith,
      revealInExplorer,
    } as unknown as NexumDesktopShellBridge;
    const rpc = vi.fn(async () => ({ file_name: "app.ts", content: "x", truncated: false }));
    Object.defineProperty(URL, "createObjectURL", { value: vi.fn(() => "blob:x"), configurable: true });
    Object.defineProperty(URL, "revokeObjectURL", { value: vi.fn(), configurable: true });
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => undefined);
    renderWithContext({ rpc: rpc as unknown as RpcCaller });

    fireEvent.contextMenu(screen.getByRole("button", { name: "設定" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "VS Code で開く" }));
    expect(openFileWith).toHaveBeenCalledWith({
      workspaceId: "ws-1",
      sessionId: "s-1",
      path: "/repo/src/app.ts",
      editor: "vscode",
      line: 42,
    });

    fireEvent.contextMenu(screen.getByRole("button", { name: "設定" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "ダウンロード" }));
    await waitFor(() => expect(click).toHaveBeenCalledTimes(1));
    expect(rpc).toHaveBeenCalledWith("fs.read_file", expect.objectContaining({ workspace_id: "ws-1", session_id: "s-1", path: "/repo/src/app.ts" }));

    fireEvent.contextMenu(screen.getByRole("button", { name: "設定" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Finder で表示" }));
    expect((await screen.findByRole("alert")).textContent).toBe("permission denied");
  });

  it("ピアのファイルはデスクトップでも外部エディタ・Finder・既定ブラウザーを無効にし、ダウンロード・統合ブラウザーは使える", () => {
    window.__NEXUM_DESKTOP_SHELL__ = {
      platform: "macos",
      openFileWith: vi.fn(),
      revealInExplorer: vi.fn(),
      openLocalHtmlInBrowser: vi.fn(),
    } as unknown as NexumDesktopShellBridge;
    renderWithContext({ workspaceId: "peer::pc_b::w9", sessionId: "peer::pc_b::s9", rpc: vi.fn() as unknown as RpcCaller });
    fireEvent.contextMenu(screen.getByRole("button", { name: "レポート" }));
    const disabled = (name: string) => (screen.getByRole("menuitem", { name }) as HTMLButtonElement).disabled;
    expect(disabled("VS Code で開く")).toBe(true);
    expect(disabled("Finder で表示")).toBe(true);
    expect(disabled("デフォルトブラウザーで開く")).toBe(true);
    expect(disabled("ファイルのコピー")).toBe(true);
    expect(disabled("ファイル名コピー")).toBe(false);
    expect(disabled("ダウンロード")).toBe(false);
    expect(disabled("統合ブラウザーで開く")).toBe(false);
  });

  it("確定済み Markdown の marked.lexer 結果を LRU キャッシュで再利用し、running 中はキャッシュしない", () => {
    clearMarkdownLexCache();
    const lexSpy = vi.spyOn(marked, "lexer");

    // ストリーミング中（running=true）はキャッシュせず毎回 lex する
    const streaming = render(<RichMessageView text="ストリーミング中の **本文**" running />);
    expect(lexSpy).toHaveBeenCalledTimes(1);
    streaming.unmount();

    const completedFirst = render(<RichMessageView text="ストリーミング中の **本文**" running={false} />);
    expect(lexSpy).toHaveBeenCalledTimes(2);
    completedFirst.unmount();

    // 同じ確定済み本文を再マウントするとキャッシュヒットし marked.lexer を再実行しない
    const completedSecond = render(<RichMessageView text="ストリーミング中の **本文**" running={false} />);
    expect(lexSpy).toHaveBeenCalledTimes(2);
    expect(completedSecond.container.querySelector("strong")?.textContent).toBe("本文");
    completedSecond.unmount();
  });

  it("右クリック外部起動の失敗バナーに翻訳済みエラーを表示して閉じられ、resolveFileScope が適用される", async () => {
    const openFileWith = vi.fn().mockRejectedValue(new Error("path_denied: outside registered workspace boundary"));
    window.__NEXUM_DESKTOP_SHELL__ = {
      platform: "windows",
      openFileWith,
      revealInExplorer: vi.fn(),
      openLocalHtmlInBrowser: vi.fn(),
    } as unknown as NexumDesktopShellBridge;

    const resolveFileScope = vi.fn(() => ({
      workspaceId: "ws-other",
      workspaceRoot: "D:/repos/other",
    }));

    renderWithContext({
      workspaceId: "ws-1",
      sessionId: "s-1",
      workspaceRoot: "D:/repos/main",
      resolveFileScope,
    });

    fireEvent.contextMenu(screen.getByRole("button", { name: "設定" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "VS Code で開く" }));

    await waitFor(() =>
      expect(openFileWith).toHaveBeenCalledWith(
        expect.objectContaining({ workspaceId: "ws-other", editor: "vscode" }),
      ),
    );
    expect(openFileWith.mock.calls[0][0]).not.toHaveProperty("sessionId");

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("パスへのアクセスが拒否されました");
    expect(alert.closest(".rm-link-action-error")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("Windows 拡張長パスプレフィックス付きの / 区切りドライブパス（\\\\?\\C:/...）もローカルパスとして正規化する", () => {
    expect(classifyLinkUrl("\\\\?\\C:/repos/app/src/main.ts")).toEqual({
      kind: "local_file",
      path: "C:/repos/app/src/main.ts",
    });
    expect(classifyImageSource("\\\\?\\D:/images/shot.png")).toEqual({
      kind: "local",
      path: "D:/images/shot.png",
    });
    // UNC パスは引き続き遮断する
    expect(classifyLinkUrl("\\\\?\\UNC\\server\\share\\secret.txt")).toEqual({ kind: "blocked" });
    expect(classifyImageSource("\\\\?\\UNC\\server\\share\\shot.png")).toEqual({ kind: "blocked" });
  });

  it("相対 Scratch パス（scratch/<session_id>/...）の右クリック外部起動・ダウンロードで workspaceRoot を前置しない", async () => {
    const openFileWith = vi.fn().mockResolvedValue(undefined);
    const revealInExplorer = vi.fn().mockResolvedValue(undefined);
    const rpc = vi.fn().mockResolvedValue({
      file_name: "tool_out.txt",
      mime_type: "text/plain",
      content: "hello",
      truncated: false,
    }) as unknown as RpcCaller;
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    window.__NEXUM_DESKTOP_SHELL__ = {
      platform: "windows",
      openFileWith,
      revealInExplorer,
      openLocalHtmlInBrowser: vi.fn(),
    } as unknown as NexumDesktopShellBridge;

    render(
      <LinkActionContext.Provider
        value={{
          rpc,
          workspaceId: "ws-1",
          sessionId: "s-1",
          workspaceRoot: "D:/repos/main",
          onOpenFile: vi.fn(),
        }}
      >
        <RichMessageView text="[出力](scratch/s-1/tool_out.txt)" showToolbar={false} />
      </LinkActionContext.Provider>,
    );

    fireEvent.contextMenu(screen.getByRole("button", { name: "出力" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "VS Code で開く" }));
    await waitFor(() =>
      expect(openFileWith).toHaveBeenCalledWith({
        workspaceId: "ws-1",
        sessionId: "s-1",
        path: "scratch/s-1/tool_out.txt",
        editor: "vscode",
      }),
    );

    fireEvent.contextMenu(screen.getByRole("button", { name: "出力" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "エクスプローラーで表示" }));
    await waitFor(() =>
      expect(revealInExplorer).toHaveBeenCalledWith({
        workspaceId: "ws-1",
        sessionId: "s-1",
        path: "scratch/s-1/tool_out.txt",
      }),
    );

    fireEvent.contextMenu(screen.getByRole("button", { name: "出力" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "ダウンロード" }));
    await waitFor(() => expect(click).toHaveBeenCalledTimes(1));
    expect(rpc).toHaveBeenCalledWith(
      "fs.read_file",
      expect.objectContaining({
        workspace_id: "ws-1",
        session_id: "s-1",
        path: "scratch/s-1/tool_out.txt",
      }),
    );
  });
});

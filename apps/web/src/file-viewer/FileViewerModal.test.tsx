import type { FsListDirEntry, FsReadFileResult } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import IntegratedBrowserModal from "../browser/IntegratedBrowserModal";
import "../i18n";
import type { RpcCaller } from "../daemon-client";
import {
  ancestorDirs,
  detectFilePathText,
  parseLinkTarget,
  resolveWorkspacePath,
  samePath,
  toRelativePath,
} from "./fileLinkParser";
import FileViewerModal from "./FileViewerModal";

const tokenize = vi.hoisted(() =>
  vi.fn(async (code: string, _lang?: string | null) =>
    code.split("\n").map((line) => (line ? [{ text: line, tokenType: null as string | null }] : [])),
  ),
);
vi.mock("../syntax/highlightBridge", () => ({ tokenizeCodeLinesAsync: tokenize }));

const ROOT = "/repo";

function file(path: string, overrides: Partial<FsReadFileResult> = {}): FsReadFileResult {
  const relative = path.slice(ROOT.length + 1);
  return {
    resolved_path: path,
    relative_path: relative,
    root_path: ROOT,
    file_name: relative.split("/").pop() ?? relative,
    byte_length: 64,
    is_binary: false,
    truncated: false,
    content_kind: "utf8_text",
    content: "line1\nline2\nline3\nline4",
    ...overrides,
  };
}

function entry(path: string, kind: "file" | "directory"): FsListDirEntry {
  const relative = path.slice(ROOT.length + 1);
  return { name: relative.split("/").pop() ?? relative, path, relative_path: relative, kind, byte_length: 0, is_hidden: false };
}

const FILES: Record<string, FsReadFileResult> = {
  "/repo/docs/review/answers.txt": file("/repo/docs/review/answers.txt"),
  "/repo/docs/review/keys.json": file("/repo/docs/review/keys.json", { content: '{"a":1}' }),
  "/repo/docs/review/readme.md": file("/repo/docs/review/readme.md", { content: "# Title\n\n[鍵](./keys.json#L1)" }),
  "/repo/docs/review/page.html": file("/repo/docs/review/page.html", { content: "<h1>Hi</h1><script>alert(1)</script>" }),
};

const DIRS: Record<string, FsListDirEntry[]> = {
  "/repo": [entry("/repo/src", "directory"), entry("/repo/docs", "directory"), entry("/repo/package.json", "file")],
  "/repo/docs": [entry("/repo/docs/review", "directory")],
  "/repo/docs/review": Object.keys(FILES).map((path) => entry(path, "file")),
  "/repo/src": [entry("/repo/src/main.ts", "file")],
};

function makeRpc(overrides: Record<string, FsReadFileResult> = {}, dirOverrides: Record<string, FsListDirEntry[]> = {}) {
  const files = { ...FILES, ...overrides };
  const dirs = { ...DIRS, ...dirOverrides };
  const rpc = vi.fn(async (method: string, params: { path: string }) => {
    if (method === "fs.read_file") {
      const result = files[params.path];
      if (!result) throw new Error(`not found: ${params.path}`);
      return result;
    }
    if (method === "fs.list_dir") {
      return { root_path: ROOT, current_path: params.path, relative_path: "", entries: dirs[params.path] ?? [], truncated: false };
    }
    throw new Error(`unexpected ${method}`);
  });
  return rpc;
}

function renderViewer(path: string, extra: Partial<Parameters<typeof FileViewerModal>[0]> = {}, rpc = makeRpc()) {
  const onClose = vi.fn();
  const utils = render(
    <FileViewerModal
      rpc={rpc as unknown as RpcCaller}
      workspaceId="ws-1"
      sessionId="sess-1"
      workspaceRoot={ROOT}
      initialTarget={{ path }}
      onClose={onClose}
      {...extra}
    />,
  );
  return { ...utils, rpc, onClose };
}

function installDesktop(platform: NexumDesktopShellBridge["platform"] = "windows") {
  const bridge = {
    platform,
    detectEditors: vi.fn(async () => [
      { kind: "vscode" as const, displayName: "VS Code", available: true },
      { kind: "intellij" as const, displayName: "IntelliJ IDEA", available: true },
      { kind: "zed" as const, displayName: "Zed", available: false },
    ]),
    openFileWith: vi.fn(async () => undefined),
    openImageInViewer: vi.fn(),
    executeFile: vi.fn(async () => undefined),
    copyFileToClipboard: vi.fn(async () => undefined),
    revealInExplorer: vi.fn(async () => undefined),
    openExternalUrl: vi.fn(async () => undefined),
    openLocalHtmlInBrowser: vi.fn(async () => undefined),
    readDroppedFile: vi.fn(),
  };
  window.__NEXUM_DESKTOP_SHELL__ = bridge as unknown as NexumDesktopShellBridge;
  return bridge;
}

async function findTree(): Promise<HTMLElement> {
  await waitFor(() => expect(document.querySelector("[data-file-tree-pane='true']")).toBeTruthy());
  return document.querySelector("[data-file-tree-pane='true']") as HTMLElement;
}

beforeEach(() => {
  localStorage.clear();
});

afterEach(() => {
  cleanup();
  delete window.__NEXUM_DESKTOP_SHELL__;
  vi.restoreAllMocks();
});

describe("fileLinkParser", () => {
  it("URL・file://・行番号付きパスを判別し、危険スキームを遮断する", () => {
    expect(parseLinkTarget("https://example.com/a")).toEqual({ kind: "url", href: "https://example.com/a" });
    expect(parseLinkTarget("src/app.ts:42:7")).toEqual({ kind: "file", target: { path: "src/app.ts", startLine: 42, column: 7 } });
    expect(parseLinkTarget("src/app.ts#L10-L20")).toEqual({
      kind: "file",
      target: { path: "src/app.ts", startLine: 10, endLine: 20 },
    });
    expect(parseLinkTarget("file:///C:/repo/a.rs#L3")).toEqual({ kind: "file", target: { path: "C:/repo/a.rs", startLine: 3 } });
    expect(parseLinkTarget("C:\\repo\\a.ts:5")).toEqual({ kind: "file", target: { path: "C:\\repo\\a.ts", startLine: 5 } });
    expect(parseLinkTarget("javascript:1")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget("vscode://file/a.ts:1")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget("file://server/share/a.txt")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget("//evil.example/a")).toEqual({ kind: "blocked" });
  });

  it("インラインテキストはパス形状のものだけファイル参照とみなす", () => {
    expect(detectFilePathText("apps/web/src/App.tsx:12")).toEqual({ path: "apps/web/src/App.tsx", startLine: 12 });
    expect(detectFilePathText("./README.md")).toEqual({ path: "./README.md" });
    expect(detectFilePathText("npm run build")).toBeNull();
    expect(detectFilePathText("foo.bar")).toBeNull();
    expect(detectFilePathText("a/b")).toBeNull();
  });

  it("ルート基準の相対・フルパス変換と祖先ディレクトリを求める", () => {
    expect(resolveWorkspacePath("./src/../docs/a.md", "/repo")).toBe("/repo/docs/a.md");
    expect(resolveWorkspacePath("src\\a.ts", "C:\\repo")).toBe("C:\\repo\\src\\a.ts");
    expect(toRelativePath("C:\\Repo\\src\\a.ts", "c:\\repo")).toBe("src/a.ts");
    expect(toRelativePath("./src/a.ts", "/repo")).toBe("src/a.ts");
    expect(toRelativePath("/other/a.ts", "/repo")).toBe("/other/a.ts");
    expect(ancestorDirs("/repo/docs/review/a.txt", "/repo")).toEqual(["/repo", "/repo/docs", "/repo/docs/review"]);
    expect(samePath("C:\\Repo\\a", "c:/repo/a/")).toBe(true);
  });

  it("ページ内見出しアンカーはファイル扱いせず、外部 URL は validateExternalUrl と同じ基準で判定する", () => {
    expect(parseLinkTarget("#details")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget(" #L10 ")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget("http:example.com")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget("https://user:pass@example.com/")).toEqual({ kind: "blocked" });
    expect(parseLinkTarget("HTTPS://Example.com")).toEqual({ kind: "url", href: "https://example.com/" });
    expect(parseLinkTarget("mailto:a@example.com")).toEqual({ kind: "mailto", href: "mailto:a@example.com" });
  });

  it("ドライブ直下まで遡ってもドライブ単独にならず、#L10C5-L20C8 形式と ~/... パスを解釈する", () => {
    expect(resolveWorkspacePath("..", "C:\\repo")).toBe("C:\\");
    expect(resolveWorkspacePath("../..", "C:/repo")).toBe("C:/");
    expect(resolveWorkspacePath("..", "/repo")).toBe("/");
    expect(resolveWorkspacePath("~/artifacts/out.md", "/repo")).toBe("~/artifacts/out.md");
    expect(resolveWorkspacePath("~\\artifacts\\out.md", "C:\\repo")).toBe("~\\artifacts\\out.md");
    expect(resolveWorkspacePath("~", "/repo")).toBe("~");
    expect(toRelativePath("~/artifacts/out.md", "/repo")).toBe("~/artifacts/out.md");
    expect(toRelativePath("~\\artifacts\\out.md", "C:\\repo")).toBe("~/artifacts/out.md");
    expect(detectFilePathText("~/artifacts/out.md:12")).toEqual({ path: "~/artifacts/out.md", startLine: 12 });
    expect(parseLinkTarget("src/app.ts#L10C5-L20C8")).toEqual({
      kind: "file",
      target: { path: "src/app.ts", startLine: 10, column: 5, endLine: 20 },
    });
  });
});

describe("FileViewerModal", () => {
  it("ルート属性付きで行番号付きコードを表示し、指定行をハイライトする", async () => {
    const { rpc } = renderViewer("docs/review/answers.txt", { initialTarget: { path: "docs/review/answers.txt", startLine: 2, endLine: 3 } });
    const root = document.querySelector("[data-file-viewer-modal-root='true']");
    expect(root).toBeTruthy();
    await screen.findByText("line4");
    expect(rpc).toHaveBeenCalledWith("fs.read_file", {
      workspace_id: "ws-1",
      session_id: "sess-1",
      path: "/repo/docs/review/answers.txt",
      include_binary_base64: false,
    });
    const highlighted = Array.from(document.querySelectorAll(".fv-line[data-highlighted='true']")).map(
      (line) => line.getAttribute("data-line"),
    );
    expect(highlighted).toEqual(["2", "3"]);
    expect(document.querySelector(".fv-gutter")?.textContent).toBe("1");
    const crumbs = document.querySelector(".fv-breadcrumbs");
    expect(crumbs?.textContent).toContain("review");
    expect(crumbs?.textContent).toContain("answers.txt");
  });

  it("右ツリーで祖先を自動展開して表示中ファイルを強調し、別ファイルをタブで開く", async () => {
    const { rpc } = renderViewer("/repo/docs/review/answers.txt");
    const tree = await findTree();
    await waitFor(() =>
      expect(tree.querySelector("[data-tree-path='/repo/docs/review/answers.txt']")?.getAttribute("data-active")).toBe("true"),
    );
    expect(rpc).toHaveBeenCalledWith("fs.list_dir", expect.objectContaining({ path: "/repo/docs/review", include_hidden: false }));
    // ディレクトリが先、名前順に並ぶ。
    const top = Array.from(tree.querySelectorAll(".fv-tree-list > div > .fv-tree-row .fv-tree-name")).map((row) => row.textContent);
    expect(top).toEqual(["docs", "src", "package.json"]);

    fireEvent.click(within(tree).getByText("keys.json"));
    await screen.findByText('{"a":1}');
    expect(screen.getAllByRole("tab")).toHaveLength(2);
    expect(screen.getAllByRole("tab")[1].getAttribute("aria-selected")).toBe("true");

    fireEvent.click(screen.getAllByRole("button", { name: "タブを閉じる" })[1]);
    await screen.findByText("line4");
    expect(screen.getAllByRole("tab")).toHaveLength(1);
  });

  it("タブ・パンくず末尾・ツリーの名前に種別を付け、アイコン svg の既存種別は変えない", async () => {
    renderViewer("/repo/docs/review/answers.txt");
    const tree = await findTree();
    const kindOf = (element: Element | null) => element?.getAttribute("data-file-kind");
    expect(kindOf(await within(tree).findByText("keys.json"))).toBe("config");
    expect(kindOf(within(tree).getByText("docs"))).toBe("directory");
    expect(kindOf(document.querySelector(".fv-tab-title"))).toBe("doc");
    expect(kindOf(document.querySelector(".fv-crumb-current"))).toBe("doc");
    expect(kindOf(document.querySelector(".fv-tab-label svg.fv-file-icon"))).toBe("file");
  });

  it("ファイル検索でツリーを名前フィルタし、パンくずのフォルダをツリーで強調する", async () => {
    renderViewer("/repo/docs/review/answers.txt");
    const tree = await findTree();
    await within(tree).findByText("keys.json");
    fireEvent.change(within(tree).getByRole("searchbox"), { target: { value: "KEYS" } });
    expect(within(tree).queryByText("answers.txt")).toBeNull();
    expect(within(tree).getByText("keys.json")).toBeTruthy();
    expect(within(tree).queryByText("package.json")).toBeNull();
    fireEvent.change(within(tree).getByRole("searchbox"), { target: { value: "" } });

    fireEvent.click(within(document.querySelector(".fv-breadcrumbs") as HTMLElement).getByRole("button", { name: "docs" }));
    await waitFor(() =>
      expect(tree.querySelector("[data-tree-path='/repo/docs']")?.getAttribute("data-revealed")).toBe("true"),
    );
  });

  it("ブラウザでは外部エディタを無効表示し、デスクトップ専用の理由を示す", async () => {
    renderViewer("/repo/docs/review/answers.txt");
    await screen.findByText("line4");
    const main = document.querySelector(".fv-split-main") as HTMLButtonElement;
    expect(main.disabled).toBe(true);
    expect(main.title).toBe("デスクトップアプリでのみ利用できます");
    fireEvent.click(screen.getByRole("button", { name: "外部アプリで開く" }));
    const menu = screen.getByRole("menu", { name: "外部アプリで開く" });
    const items = within(menu).getAllByRole("menuitem") as HTMLButtonElement[];
    expect(items.map((item) => item.textContent)).toEqual(["VS CodeCtrl+O", "IntelliJ IDEA", "エクスプローラー"]);
    expect(items.every((item) => item.disabled)).toBe(true);
  });

  it("デスクトップでは検出エディタで行番号付き起動し、Ctrl+O・選択保存・エクスプローラー表示に対応する", async () => {
    const bridge = installDesktop();
    renderViewer("/repo/docs/review/answers.txt", { initialTarget: { path: "/repo/docs/review/answers.txt", startLine: 3, column: 2 } });
    await screen.findByText("line4");
    await waitFor(() => expect((document.querySelector(".fv-split-main") as HTMLButtonElement).disabled).toBe(false));

    fireEvent.click(document.querySelector(".fv-split-main") as HTMLButtonElement);
    expect(bridge.openFileWith).toHaveBeenLastCalledWith({
      workspaceId: "ws-1",
      sessionId: "sess-1",
      path: "/repo/docs/review/answers.txt",
      editor: "vscode",
      line: 3,
      column: 2,
    });

    fireEvent.click(screen.getByRole("button", { name: "外部アプリで開く" }));
    const menu = screen.getByRole("menu", { name: "外部アプリで開く" });
    expect(within(menu).queryByText("Zed")).toBeNull();
    fireEvent.click(within(menu).getByText("IntelliJ IDEA"));
    expect(bridge.openFileWith).toHaveBeenLastCalledWith(expect.objectContaining({ editor: "intellij" }));
    expect(localStorage.getItem("nexum.fileViewer.editor")).toBe("intellij");

    fireEvent.keyDown(window, { key: "o", code: "KeyO", ctrlKey: true });
    expect(bridge.openFileWith).toHaveBeenCalledTimes(3);
    expect(bridge.openFileWith).toHaveBeenLastCalledWith(expect.objectContaining({ editor: "intellij" }));

    fireEvent.click(screen.getByRole("button", { name: "外部アプリで開く" }));
    fireEvent.click(within(screen.getByRole("menu", { name: "外部アプリで開く" })).getByText("エクスプローラー"));
    expect(bridge.revealInExplorer).toHaveBeenCalledWith({
      workspaceId: "ws-1",
      sessionId: "sess-1",
      path: "/repo/docs/review/answers.txt",
    });
  });

  it("ピアのファイルはデスクトップでも自端末の外部エディタ・エクスプローラー・既定ブラウザーで開かず、閲覧・ダウンロードは続ける", async () => {
    const bridge = installDesktop();
    const onOpenHtmlInBrowser = vi.fn();
    renderViewer("/repo/docs/review/page.html", { workspaceId: "peer::pc_b::w9", sessionId: "peer::pc_b::s9", onOpenHtmlInBrowser });
    await screen.findByText("<h1>Hi</h1><script>alert(1)</script>");
    await waitFor(() => expect(bridge.detectEditors).toHaveBeenCalled());
    const main = document.querySelector(".fv-split-main") as HTMLButtonElement;
    expect(main.disabled).toBe(true);
    expect(main.title).toBe("接続先 PC のファイルは自端末のアプリで開けません");
    const defaultBrowser = screen.getByRole("button", { name: "デフォルトブラウザーで開く" }) as HTMLButtonElement;
    expect(defaultBrowser.disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "外部アプリで開く" }));
    const items = within(screen.getByRole("menu", { name: "外部アプリで開く" })).getAllByRole("menuitem") as HTMLButtonElement[];
    expect(items.every((item) => item.disabled)).toBe(true);
    fireEvent.keyDown(window, { key: "o", code: "KeyO", ctrlKey: true });
    fireEvent.click(screen.getByRole("button", { name: "統合ブラウザーで開く" }));
    expect(onOpenHtmlInBrowser).toHaveBeenCalledWith({ path: "/repo/docs/review/page.html" });

    const tree = await findTree();
    fireEvent.contextMenu(await within(tree).findByText("answers.txt"));
    const menu = screen.getByRole("menu", { name: "Context menu" });
    const disabled = (name: string) => (within(menu).getByRole("menuitem", { name }) as HTMLButtonElement).disabled;
    expect(disabled("VS Code で開く")).toBe(true);
    expect(disabled("エクスプローラーで表示")).toBe(true);
    expect(disabled("ダウンロード")).toBe(false);
    expect(bridge.openFileWith).not.toHaveBeenCalled();
    expect(bridge.revealInExplorer).not.toHaveBeenCalled();
    expect(bridge.openLocalHtmlInBrowser).not.toHaveBeenCalled();
  });

  it("動画は Blob で再生しビューを閉じると URL を解放する", async () => {
    const revoke = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => {});
    const path = "/repo/demo.mp4";
    renderViewer(path, {}, makeRpc({
      [path]: file(path, {
        is_binary: true,
        content_kind: "base64_binary",
        content: undefined,
        data_base64: "AAAAAGZ0eXBpc29t",
        mime_type: "video/mp4",
      }),
    }));
    const src = await waitFor(() => {
      const url = document.querySelector<HTMLVideoElement>("video[controls]")?.src;
      expect(url).toMatch(/^blob:/);
      return url;
    });
    cleanup();
    expect(revoke).toHaveBeenCalledWith(src);
    revoke.mockRestore();
  });

  it("切り詰め警告・バイナリ案内・画像表示を出し分ける", async () => {
    const rpc = makeRpc({
      "/repo/big.log": file("/repo/big.log", { truncated: true, byte_length: 3 * 1024 * 1024 }),
      "/repo/a.zip": file("/repo/a.zip", { is_binary: true, content_kind: "metadata_only", content: undefined, byte_length: 2048 }),
      "/repo/logo.png": file("/repo/logo.png", {
        is_binary: true,
        content_kind: "base64_binary",
        content: undefined,
        data_base64: "iVBORw0KGgo=",
        mime_type: "image/png",
      }),
    });
    renderViewer("/repo/big.log", {}, rpc);
    expect(await screen.findByText("ファイルが大きいため先頭部分のみ表示しています（全体 3.0 MB）。")).toBeTruthy();
    cleanup();

    renderViewer("/repo/a.zip", {}, rpc);
    expect(await screen.findByText("バイナリファイル（2.0 KB）のためテキスト表示できません。")).toBeTruthy();
    cleanup();

    renderViewer("/repo/logo.png", {}, rpc);
    const img = (await screen.findByAltText("logo.png")) as HTMLImageElement;
    expect(img.getAttribute("src")).toBe("data:image/png;base64,iVBORw0KGgo=");
    expect(rpc).toHaveBeenCalledWith("fs.read_file", expect.objectContaining({ path: "/repo/logo.png", include_binary_base64: true }));
  });

  it("Markdown をプレビューに切り替え、HTML はスクリプト除去済みの sandbox iframe と統合ブラウザー起動を提供する", async () => {
    renderViewer("/repo/docs/review/readme.md");
    await screen.findByText("# Title");
    fireEvent.click(screen.getByRole("button", { name: "プレビュー" }));
    expect(await screen.findByRole("heading", { name: "Title" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "生テキスト" }).closest(".rm-toolbar")).toBeTruthy();
    // プレビュー内の相対リンクは Markdown ファイルのフォルダ基準で解決してタブで開く。
    fireEvent.click(screen.getByRole("button", { name: "鍵" }));
    await screen.findByText('{"a":1}');
    expect(screen.getAllByRole("tab")[1].getAttribute("title")).toBe("/repo/docs/review/keys.json");
    cleanup();

    const onOpenHtmlInBrowser = vi.fn();
    renderViewer("/repo/docs/review/page.html", { onOpenHtmlInBrowser });
    await screen.findByText("<h1>Hi</h1><script>alert(1)</script>");
    fireEvent.click(screen.getByRole("button", { name: "プレビュー" }));
    const frame = document.querySelector(".fv-html-preview") as HTMLIFrameElement;
    expect(frame.getAttribute("sandbox")).toBe("");
    expect(frame.getAttribute("srcdoc")).toContain("Content-Security-Policy");
    expect(frame.getAttribute("srcdoc")).not.toContain("<script>");
    fireEvent.click(screen.getByRole("button", { name: "統合ブラウザーで開く" }));
    expect(onOpenHtmlInBrowser).toHaveBeenCalledWith({ path: "/repo/docs/review/page.html" });
    expect((screen.getByRole("button", { name: "デフォルトブラウザーで開く" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("全文コピーとダウンロードを実行する", async () => {
    const writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    Object.defineProperty(URL, "createObjectURL", { value: vi.fn(() => "blob:x"), configurable: true });
    Object.defineProperty(URL, "revokeObjectURL", { value: vi.fn(), configurable: true });
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => undefined);
    const { rpc } = renderViewer("/repo/docs/review/answers.txt");
    await screen.findByText("line4");

    fireEvent.click(screen.getByRole("button", { name: "全文コピー" }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("line1\nline2\nline3\nline4"));

    fireEvent.click(screen.getByRole("button", { name: "ダウンロード" }));
    await waitFor(() => expect(click).toHaveBeenCalledTimes(1));
    expect(rpc).toHaveBeenCalledWith("fs.read_file", expect.objectContaining({ include_binary_base64: true }));
  });

  it("フォルダの右クリックではファイル専用の操作を隠し、実体をコピーできる", async () => {
    const bridge = installDesktop();
    renderViewer("/repo/docs/review/answers.txt");
    const tree = await findTree();
    fireEvent.contextMenu(await within(tree).findByText("src"));
    const menu = within(screen.getByRole("menu"));
    expect(menu.getAllByRole("menuitem").map((item) => item.textContent)).toEqual([
      "エクスプローラーで表示", "ファイルのコピー", "ファイル名コピー", "相対パスをコピー", "フルパスをコピー",
    ]);
    fireEvent.click(menu.getByText("ファイルのコピー"));
    expect(bridge.copyFileToClipboard).toHaveBeenCalledWith({ workspaceId: "ws-1", sessionId: "sess-1", path: "/repo/src" });
  });

  it("SSH セッションでは実行と実体コピーを無効にし、名前はコピーできる", async () => {
    installDesktop();
    const path = "/repo/remote.exe";
    renderViewer(path, { remoteSession: true }, makeRpc({ [path]: file(path) }));
    fireEvent.contextMenu(await screen.findByRole("tab", { name: /remote.exe/ }));
    const disabled = (name: string) => (screen.getByRole("menuitem", { name }) as HTMLButtonElement).disabled;
    expect(disabled("実行")).toBe(true);
    expect(disabled("ファイルのコピー")).toBe(true);
    expect(disabled("ファイル名コピー")).toBe(false);
  });

  it("タブの実行は確認と起動を一度だけホストに依頼する", async () => {
    const bridge = installDesktop();
    const path = "/repo/start.PS1";
    renderViewer(path, {}, makeRpc({ [path]: file(path) }));
    fireEvent.contextMenu(await screen.findByRole("tab", { name: /start.PS1/ }));
    fireEvent.click(screen.getByRole("menuitem", { name: "実行" }));
    expect(bridge.executeFile).toHaveBeenCalledTimes(1);
    expect(bridge.executeFile).toHaveBeenCalledWith({ workspaceId: "ws-1", sessionId: "sess-1", path });
  });

  it("macOS のツリーでは .app バンドルだけが実行できるフォルダになる", async () => {
    const bridge = installDesktop("macos");
    const path = "/repo/Example.APP";
    const dirs = { [ROOT]: [entry(path, "directory"), entry("/repo/tools.sh", "directory"), entry("/repo/file.app", "file")] };
    renderViewer("/repo/docs/review/answers.txt", {}, makeRpc({}, dirs));
    const tree = within(await findTree());
    for (const name of ["tools.sh", "file.app"]) {
      fireEvent.contextMenu(await tree.findByText(name));
      expect(screen.queryByRole("menuitem", { name: "実行" })).toBeNull();
      fireEvent.keyDown(window, { key: "Escape" });
    }
    fireEvent.contextMenu(await tree.findByText("Example.APP"));
    expect(screen.queryByRole("menuitem", { name: "ダウンロード" })).toBeNull();
    fireEvent.click(screen.getByRole("menuitem", { name: "実行" }));
    expect(bridge.executeFile).toHaveBeenCalledWith({ workspaceId: "ws-1", sessionId: "sess-1", path });
  });

  it("ツリーの右クリックでファイルメニューを開き、Escape はドロップダウン→モーダルの順に閉じる", async () => {
    const writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    const { onClose } = renderViewer("/repo/docs/review/answers.txt");
    const tree = await findTree();
    fireEvent.contextMenu(await within(tree).findByText("page.html"));
    const menu = screen.getByRole("menu", { name: "Context menu" });
    expect(within(menu).getAllByRole("menuitem").map((item) => item.textContent)).toEqual([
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
    fireEvent.click(within(menu).getByText("相対パスをコピー"));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("docs/review/page.html"));
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "外部アプリで開く" }));
    act(() => {
      fireEvent.keyDown(window, { key: "Escape" });
    });
    expect(screen.queryByRole("menu", { name: "外部アプリで開く" })).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("読み込み失敗を表示する", async () => {
    renderViewer("/repo/missing.txt");
    expect(await screen.findByRole("alert")).toHaveProperty("textContent", "ファイルを読み込めませんでした: not found: /repo/missing.txt");
  });

  it("SVG やパラメータ付き MIME を data: URL へそのまま埋め込まない", async () => {
    const rpc = makeRpc({
      "/repo/icon.svg": file("/repo/icon.svg", {
        is_binary: true,
        content_kind: "base64_binary",
        content: undefined,
        data_base64: "PHN2Zz48L3N2Zz4=",
        mime_type: "image/svg+xml",
      }),
      "/repo/logo.png": file("/repo/logo.png", {
        is_binary: true,
        content_kind: "base64_binary",
        content: undefined,
        data_base64: "iVBORw0KGgo=",
        mime_type: "IMAGE/PNG;evil=1",
      }),
    });
    renderViewer("/repo/icon.svg", {}, rpc);
    await screen.findByText(/バイナリファイル/);
    expect(document.querySelector("img")).toBeNull();
    cleanup();

    renderViewer("/repo/logo.png", {}, rpc);
    const img = (await screen.findByAltText("logo.png")) as HTMLImageElement;
    expect(img.getAttribute("src")).toBe("data:image/png;base64,iVBORw0KGgo=");
  });

  it("入力欄フォーカス中の Ctrl+O は横取りせず、IME 変換中の Escape では閉じない", async () => {
    const bridge = installDesktop();
    const { onClose } = renderViewer("/repo/docs/review/answers.txt");
    await waitFor(() => expect((document.querySelector(".fv-split-main") as HTMLButtonElement).disabled).toBe(false));
    const search = within(await findTree()).getByRole("searchbox");
    search.focus();
    expect(fireEvent.keyDown(search, { key: "o", code: "KeyO", ctrlKey: true })).toBe(true);
    expect(bridge.openFileWith).not.toHaveBeenCalled();

    fireEvent.keyDown(search, { key: "Escape", isComposing: true });
    fireEvent.keyDown(window, { key: "Escape", keyCode: 229 });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("重ねて開いた統合ブラウザー上の Escape は統合ブラウザーだけを閉じる", async () => {
    const { onClose } = renderViewer("/repo/docs/review/answers.txt");
    await screen.findByText("line4");
    const browserClose = vi.fn();
    const browser = render(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={browserClose} />);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(browserClose).toHaveBeenCalledTimes(1);
    expect(onClose).not.toHaveBeenCalled();

    browser.unmount();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("エディタ未検出時の Ctrl+O はブラウザ既定動作を妨げない", async () => {
    renderViewer("/repo/docs/review/answers.txt");
    await screen.findByText("line4");
    expect(fireEvent.keyDown(window, { key: "o", code: "KeyO", ctrlKey: true })).toBe(true);
  });

  it("循環するディレクトリ（自己・親参照）でも無限再帰せず描画・フィルタできる", async () => {
    const rpc = makeRpc(
      {},
      {
        "/repo": [entry("/repo/loop", "directory"), entry("/repo/package.json", "file")],
        "/repo/loop": [
          { ...entry("/repo/loop", "directory"), name: "self" },
          { name: "up", path: "/repo", relative_path: "..", kind: "directory", byte_length: 0, is_hidden: false },
          { ...entry("/repo/LOOP", "directory"), name: "self-upper" },
        ],
      },
    );
    renderViewer("/repo/docs/review/answers.txt", {}, rpc);
    const tree = await findTree();
    fireEvent.click(await within(tree).findByText("loop"));
    expect(await within(tree).findByText("self")).toBeTruthy();
    expect(within(tree).getByText("up").closest("button")?.getAttribute("aria-expanded")).toBe("true");
    fireEvent.change(within(tree).getByRole("searchbox"), { target: { value: "zzz-no-match" } });
    expect(within(tree).queryByText("loop")).toBeNull();
    fireEvent.change(within(tree).getByRole("searchbox"), { target: { value: "" } });
    expect(rpc.mock.calls.filter(([method, params]) => method === "fs.list_dir" && params.path === "/repo/loop")).toHaveLength(1);
  });

  it("読み込み失敗したタブは再選択で再読込し、同じパンくずの再クリックでも再展開する", async () => {
    let failOnce = true;
    const base = makeRpc();
    const rpc = vi.fn(async (method: string, params: { path: string }) => {
      if (method === "fs.read_file" && params.path === "/repo/docs/review/keys.json" && failOnce) {
        failOnce = false;
        throw new Error("busy");
      }
      return base(method, params);
    });
    renderViewer("/repo/docs/review/answers.txt", {}, rpc);
    const tree = await findTree();
    fireEvent.click(await within(tree).findByText("keys.json"));
    expect((await screen.findByRole("alert")).textContent).toContain("busy");
    fireEvent.click(screen.getAllByRole("tab")[0]);
    fireEvent.click(screen.getAllByRole("tab")[1]);
    await screen.findByText('{"a":1}');

    const docs = within(document.querySelector(".fv-breadcrumbs") as HTMLElement).getByRole("button", { name: "docs" });
    fireEvent.click(docs);
    await waitFor(() => expect(tree.querySelector("[data-tree-path='/repo/docs']")?.getAttribute("aria-expanded")).toBe("true"));
    fireEvent.click(tree.querySelector("[data-tree-path='/repo/docs']") as HTMLElement);
    expect(tree.querySelector("[data-tree-path='/repo/docs']")?.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(docs);
    await waitFor(() => expect(tree.querySelector("[data-tree-path='/repo/docs']")?.getAttribute("aria-expanded")).toBe("true"));
  });

  it("StrictMode でも同じファイルを二重要求しない", async () => {
    const rpc = makeRpc();
    render(
      <StrictMode>
        <FileViewerModal
          rpc={rpc as unknown as RpcCaller}
          workspaceId="ws-1"
          workspaceRoot={ROOT}
          initialTarget={{ path: "/repo/docs/review/answers.txt" }}
          onClose={vi.fn()}
        />
      </StrictMode>,
    );
    await screen.findByText("line4");
    expect(rpc.mock.calls.filter(([method]) => method === "fs.read_file")).toHaveLength(1);
  });
});

describe("FileViewerModal（シンタックスハイライト・最小化・ビュー一覧）", () => {
  afterEach(() => {
    tokenize.mockReset();
  });

  it("行番号ガターと行範囲ハイライトを保ったまま .nx-tok-* の span でトークン着色する", async () => {
    tokenize.mockImplementation(async (code: string) =>
      code.split("\n").map((line) => [
        { text: line.slice(0, 4), tokenType: "keyword" },
        { text: line.slice(4), tokenType: null },
      ]),
    );
    renderViewer("/repo/docs/review/answers.txt", { initialTarget: { path: "/repo/docs/review/answers.txt", startLine: 2, endLine: 3 } });
    await waitFor(() => expect(document.querySelectorAll(".fv-text .nx-tok.nx-tok-keyword")).toHaveLength(4));
    expect(tokenize).toHaveBeenLastCalledWith("line1\nline2\nline3\nline4", "answers.txt");
    expect(document.querySelector(".fv-line[data-line='2'] .fv-text")?.textContent).toBe("line2");
    expect(document.querySelector(".fv-line[data-line='2'] .nx-tok-keyword")?.textContent).toBe("line");
    expect(Array.from(document.querySelectorAll(".fv-line[data-highlighted='true']")).map((el) => el.getAttribute("data-line"))).toEqual([
      "2",
      "3",
    ]);
    expect(document.querySelector(".fv-gutter")?.textContent).toBe("1");
  });

  it("別ファイルへ切り替えた後に届いた古いトークンを適用しない", async () => {
    let resolveOld!: (tokens: { text: string; tokenType: string | null }[][]) => void;
    tokenize.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveOld = resolve;
        }),
    );
    tokenize.mockImplementationOnce(async (code: string) => code.split("\n").map((line) => [{ text: line, tokenType: "string" }]));
    renderViewer("/repo/docs/review/answers.txt");
    await waitFor(() => expect(tokenize).toHaveBeenCalledTimes(1));
    const tree = await findTree();
    await waitFor(() => expect(tree.querySelector("[data-tree-path='/repo/docs/review/keys.json']")).toBeTruthy());
    fireEvent.click(tree.querySelector("[data-tree-path='/repo/docs/review/keys.json']") as HTMLElement);
    await waitFor(() => expect(document.querySelector(".fv-text .nx-tok-string")?.textContent).toBe('{"a":1}'));
    await act(async () => resolveOld([[{ text: "OLD", tokenType: "keyword" }]]));
    expect(document.querySelector(".nx-tok-keyword")).toBeNull();
  });

  it("最小化ボタンと開いているビュー一覧サイドバーは props 指定時だけ表示する", async () => {
    const onMinimize = vi.fn();
    const onActivate = vi.fn();
    const { rerender, rpc } = renderViewer("/repo/docs/review/answers.txt");
    expect(screen.queryByRole("button", { name: "最小化" })).toBeNull();
    expect(screen.queryByRole("navigation", { name: "開いているビュー" })).toBeNull();
    rerender(
      <FileViewerModal
        rpc={rpc as unknown as RpcCaller}
        workspaceId="ws-1"
        sessionId="sess-1"
        workspaceRoot={ROOT}
        initialTarget={{ path: "/repo/docs/review/answers.txt" }}
        onClose={vi.fn()}
        onMinimize={onMinimize}
        openViews={{
          views: [
            {
              id: "browser:1",
              kind: "browser",
              title: "github.com",
              subtitle: "https://github.com/a",
              source: { kind: "url", url: "https://github.com/a" },
              openedAtMs: 1,
            },
          ],
          activeViewId: null,
          onActivate,
          onClose: vi.fn(),
        }}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "最小化" }));
    expect(onMinimize).toHaveBeenCalledTimes(1);
    const sidebar = screen.getByRole("navigation", { name: "開いているビュー" });
    expect(within(sidebar).queryByRole("button", { name: "新規ブラウザー" })).toBeNull();
    fireEvent.click(within(sidebar).getByRole("button", { name: "github.com" }));
    expect(onActivate).toHaveBeenCalledWith("browser:1");
    expect(document.querySelector("[data-file-viewer-modal-root='true']")).toBeTruthy();
  });

  it("読み込み失敗の内部診断文言を露出しない", async () => {
    const rpc = vi.fn(async () => {
      throw new Error("SQLITE_BUSY: database is locked");
    });
    renderViewer("/repo/a.txt", { workspaceRoot: ROOT }, rpc as unknown as ReturnType<typeof makeRpc>);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("ファイルを読み込めませんでした: 処理に失敗しました。しばらく待ってから再度お試しください。");
    expect(document.body.textContent).not.toContain("SQLITE_BUSY");
  });

  it("key を変えずに initialTarget が別ファイル・同一ファイルの別行範囲へ変わったら該当タブ・行へ同期する", async () => {
    const { rerender, rpc, onClose } = renderViewer("/repo/docs/review/answers.txt");
    await screen.findByText("line4");
    const view = (target: { path: string; startLine?: number; endLine?: number }) => (
      <FileViewerModal
        rpc={rpc as unknown as RpcCaller}
        workspaceId="ws-1"
        sessionId="sess-1"
        workspaceRoot={ROOT}
        initialTarget={target}
        onClose={onClose}
      />
    );
    rerender(view({ path: "docs/review/keys.json" }));
    await screen.findByText('{"a":1}');
    expect(screen.getAllByRole("tab")).toHaveLength(2);
    expect(screen.getAllByRole("tab")[1].getAttribute("aria-selected")).toBe("true");

    rerender(view({ path: "/repo/docs/review/answers.txt", startLine: 2, endLine: 3 }));
    await screen.findByText("line4");
    expect(screen.getAllByRole("tab")).toHaveLength(2);
    expect(screen.getAllByRole("tab")[0].getAttribute("aria-selected")).toBe("true");
    const highlighted = Array.from(document.querySelectorAll(".fv-line[data-highlighted='true']")).map((line) =>
      line.getAttribute("data-line"),
    );
    expect(highlighted).toEqual(["2", "3"]);
  });

  it("外部フォルダの右ツリーからサブフォルダ内ファイルを開いても treeRoot とパンくずが縮小しない", async () => {
    const extRoot = "/external/project";
    const extSubFile = "/external/project/sub/detail.txt";
    const extTopFile = "/external/project/top.txt";
    const rpc = makeRpc(
      {
        [extTopFile]: {
          resolved_path: extTopFile,
          relative_path: "top.txt",
          root_path: extRoot,
          file_name: "top.txt",
          byte_length: 10,
          is_binary: false,
          truncated: false,
          content_kind: "utf8_text",
          content: "top body",
        },
        [extSubFile]: {
          resolved_path: extSubFile,
          relative_path: "detail.txt",
          root_path: "/external/project/sub",
          file_name: "detail.txt",
          byte_length: 12,
          is_binary: false,
          truncated: false,
          content_kind: "utf8_text",
          content: "detail body",
        },
      },
      {
        [extRoot]: [
          { name: "sub", path: "/external/project/sub", relative_path: "sub", kind: "directory", byte_length: 0, is_hidden: false },
          { name: "top.txt", path: extTopFile, relative_path: "top.txt", kind: "file", byte_length: 10, is_hidden: false },
        ],
        "/external/project/sub": [
          { name: "detail.txt", path: extSubFile, relative_path: "detail.txt", kind: "file", byte_length: 12, is_hidden: false },
        ],
      },
    );
    renderViewer(extTopFile, {}, rpc);
    await screen.findByText("top body");
    const tree = await findTree();
    fireEvent.click(await within(tree).findByText("sub"));
    fireEvent.click(await within(tree).findByText("detail.txt"));
    await screen.findByText("detail body");

    const crumbs = document.querySelector(".fv-breadcrumbs");
    expect(crumbs?.textContent).toContain("project");
    expect(crumbs?.textContent).toContain("sub");
    expect(crumbs?.textContent).toContain("detail.txt");
    expect(within(tree).getByText("top.txt")).toBeTruthy();
  });

  it("Markdown プレビュー内のローカル画像を fs.preview_image で読み込む（ルート直下・外部フォルダを含む）", async () => {
    const mdPath = "/repo/docs/review/with-image.md";
    const rootMdPath = "/report.md";
    const extMdPath = "/external/notes/guide.md";
    const baseRpc = makeRpc({
      [mdPath]: file(mdPath, { content: "# Img\n\n![diagram](./shot.png)" }),
      [rootMdPath]: {
        resolved_path: rootMdPath,
        relative_path: "report.md",
        root_path: "/",
        file_name: "report.md",
        byte_length: 32,
        is_binary: false,
        truncated: false,
        content_kind: "utf8_text",
        content: "# Root\n\n![root-shot](./shot.png)",
      },
      [extMdPath]: {
        resolved_path: extMdPath,
        relative_path: "guide.md",
        root_path: "/external/notes",
        file_name: "guide.md",
        byte_length: 32,
        is_binary: false,
        truncated: false,
        content_kind: "utf8_text",
        content: "# Ext\n\n![ext-shot](./shot.png)",
      },
    });
    const rpc = vi.fn(async (method: string, params: { path: string }) => {
      if (method === "fs.preview_image") {
        return { mime_type: "image/png", byte_length: 8, data_base64: "iVBORw0KGgo=" };
      }
      return baseRpc(method, params);
    });
    renderViewer(mdPath, {}, rpc as unknown as ReturnType<typeof makeRpc>);
    await screen.findByText("# Img");
    fireEvent.click(screen.getByRole("button", { name: "プレビュー" }));
    await waitFor(() =>
      expect(rpc).toHaveBeenCalledWith("fs.preview_image", {
        workspace_id: "ws-1",
        session_id: "sess-1",
        path: "/repo/docs/review/shot.png",
      }),
    );
    cleanup();

    renderViewer(rootMdPath, {}, rpc as unknown as ReturnType<typeof makeRpc>);
    await screen.findByText("# Root");
    fireEvent.click(screen.getByRole("button", { name: "プレビュー" }));
    await waitFor(() =>
      expect(rpc).toHaveBeenCalledWith("fs.preview_image", {
        workspace_id: "ws-1",
        session_id: "sess-1",
        path: "/shot.png",
      }),
    );
    cleanup();

    renderViewer(extMdPath, {}, rpc as unknown as ReturnType<typeof makeRpc>);
    await screen.findByText("# Ext");
    fireEvent.click(screen.getByRole("button", { name: "プレビュー" }));
    await waitFor(() =>
      expect(rpc).toHaveBeenCalledWith("fs.preview_image", {
        workspace_id: "ws-1",
        session_id: "sess-1",
        path: "/external/notes/shot.png",
      }),
    );
  });

  it("外部フォルダ A から別外部フォルダ B へ移った後、B 配下のサブフォルダを開いても treeRoot が B に維持される", async () => {
    const extAFile = "/ext-a/a.txt";
    const extBFile = "/ext-b/b.txt";
    const extBSubFile = "/ext-b/sub/c.txt";
    const rpc = makeRpc(
      {
        [extAFile]: {
          resolved_path: extAFile,
          relative_path: "a.txt",
          root_path: "/ext-a",
          file_name: "a.txt",
          byte_length: 8,
          is_binary: false,
          truncated: false,
          content_kind: "utf8_text",
          content: "body A",
        },
        [extBFile]: {
          resolved_path: extBFile,
          relative_path: "b.txt",
          root_path: "/ext-b",
          file_name: "b.txt",
          byte_length: 8,
          is_binary: false,
          truncated: false,
          content_kind: "utf8_text",
          content: "body B",
        },
        [extBSubFile]: {
          resolved_path: extBSubFile,
          relative_path: "c.txt",
          root_path: "/ext-b/sub",
          file_name: "c.txt",
          byte_length: 8,
          is_binary: false,
          truncated: false,
          content_kind: "utf8_text",
          content: "body C",
        },
      },
      {
        "/ext-a": [{ name: "a.txt", path: extAFile, relative_path: "a.txt", kind: "file", byte_length: 8, is_hidden: false }],
        "/ext-b": [
          { name: "sub", path: "/ext-b/sub", relative_path: "sub", kind: "directory", byte_length: 0, is_hidden: false },
          { name: "b.txt", path: extBFile, relative_path: "b.txt", kind: "file", byte_length: 8, is_hidden: false },
        ],
        "/ext-b/sub": [
          { name: "c.txt", path: extBSubFile, relative_path: "c.txt", kind: "file", byte_length: 8, is_hidden: false },
        ],
      },
    );
    const { rerender, onClose } = renderViewer(extAFile, {}, rpc);
    await screen.findByText("body A");

    rerender(
      <FileViewerModal
        rpc={rpc as unknown as RpcCaller}
        workspaceId="ws-1"
        sessionId="sess-1"
        workspaceRoot={ROOT}
        initialTarget={{ path: extBFile }}
        onClose={onClose}
      />,
    );
    await screen.findByText("body B");
    const tree = await findTree();
    fireEvent.click(await within(tree).findByText("sub"));
    fireEvent.click(await within(tree).findByText("c.txt"));
    await screen.findByText("body C");

    const crumbs = document.querySelector(".fv-breadcrumbs");
    expect(crumbs?.textContent).toContain("ext-b");
    expect(crumbs?.textContent).toContain("sub");
    expect(crumbs?.textContent).toContain("c.txt");
    expect(within(tree).getByText("b.txt")).toBeTruthy();
  });
});

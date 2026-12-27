import type { FsReadFileResult } from "@nexum/rpc-types";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RpcCaller } from "./daemon-client";
import {
  desktopPlatform,
  detectEditors,
  downloadWorkspaceFile,
  isImageViewerPath,
  openImageInViewer,
  isExecutablePath,
  isDesktopShellAvailable,
  openExternalUrl,
  openFileWith,
  openLocalHtmlInBrowser,
  readDroppedFile,
  readResultToBlob,
  revealInExplorer,
  sanitizeFileName,
  saveBlob,
  validateExternalUrl,
} from "./desktop-shell";

it.each([
  ["windows", ["exe", "bat", "cmd", "ps1"], "sh"],
  ["macos", ["sh", "bash", "zsh", "command", "app"], "appimage"],
  ["linux", ["sh", "bash", "zsh", "appimage"], "exe"],
] as const)("%s の実行対象を拡張子で絞る", (platform, allowed, denied) => {
  for (const ext of allowed) {
    expect(isExecutablePath("dir/run." + ext.toUpperCase(), platform)).toBe(true);
  }
  expect(isExecutablePath("run." + denied, platform)).toBe(false);
  expect(isExecutablePath("run.sh.txt", platform)).toBe(false);
});

it("画像ビューアの対象からフォルダ・SVG・実行形式を除く", () => {
  for (const ext of ["PNG", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif", "tif", "tiff", "heic", "heif"]) {
    expect(isImageViewerPath("a." + ext)).toBe(true);
  }
  expect(isImageViewerPath("dir.png", true)).toBe(false);
  for (const ext of ["svg", "svgz", "png.exe", "html"]) expect(isImageViewerPath("a." + ext)).toBe(false);
});

function installBridge() {
  const bridge = {
    platform: "windows" as const,
    detectEditors: vi.fn(async () => [{ kind: "vscode" as const, displayName: "VS Code", available: true }]),
    openFileWith: vi.fn(async () => undefined),
    openImageInViewer: vi.fn(),
    executeFile: vi.fn(),
    copyFileToClipboard: vi.fn(),
    revealInExplorer: vi.fn(async () => undefined),
    openExternalUrl: vi.fn(async () => undefined),
    openLocalHtmlInBrowser: vi.fn(async () => undefined),
    readDroppedFile: vi.fn(async () => ({ fileName: "a.txt", mimeType: "text/plain", byteLength: 1, dataBase64: "YQ==" })),
  };
  window.__NEXUM_DESKTOP_SHELL__ = bridge;
  return bridge;
}

function readResult(overrides: Partial<FsReadFileResult>): FsReadFileResult {
  return {
    resolved_path: "/repo/a.txt",
    relative_path: "a.txt",
    root_path: "/repo",
    file_name: "a.txt",
    byte_length: 5,
    is_binary: false,
    truncated: false,
    content_kind: "utf8_text",
    ...overrides,
  };
}

describe("validateExternalUrl", () => {
  it("http / https のホスト付き URL だけを正規化して許可する", () => {
    expect(validateExternalUrl("https://example.com/docs?q=1")).toBe("https://example.com/docs?q=1");
    expect(validateExternalUrl("http://EXAMPLE.com")).toBe("http://example.com/");
  });

  it.each([
    "http:example.com",
    "http:/example.com",
    "http:///example.com",
    "http:\\\\example.com",
    "https:\\\\example.com",
    "\nhttps://example.com",
    "https://example.com\t",
    " https://example.com ",
    "javascript:alert(1)",
    "data:text/html,<script>alert(1)</script>",
    "file:///C:/Windows/system32/calc.exe",
    "ms-msdt:/id",
    "ftp://example.com/",
    "https://user:pass@example.com/",
    "https://user@example.com/",
    "https://exa\u0000mple.com/",
    "https://example.com/\u0085",
    "not a url",
    "",
  ])("%s を拒否する", (raw) => {
    expect(validateExternalUrl(raw)).toBeNull();
  });
});

describe("desktop-shell（Web フォールバック）", () => {
  it("ブリッジが無い環境では利用不可と判定し、デスクトップ専用操作は reject する", async () => {
    expect(isDesktopShellAvailable()).toBe(false);
    expect(desktopPlatform()).toBeNull();
    await expect(detectEditors()).resolves.toEqual([]);
    await expect(openFileWith({ workspaceId: "w", path: "/repo/a.ts", editor: "vscode" })).rejects.toThrow(
      "unavailable",
    );
    await expect(revealInExplorer({ workspaceId: "w", path: "/repo/a.ts" })).rejects.toThrow("unavailable");
    await expect(openLocalHtmlInBrowser({ workspaceId: "w", path: "/repo/a.html" })).rejects.toThrow("unavailable");
    await expect(readDroppedFile("/tmp/a.txt")).rejects.toThrow("unavailable");
  });

  it("外部 URL は noopener,noreferrer 付き新規タブで開き、危険スキームは開かない", async () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    await openExternalUrl("https://example.com/a");
    expect(open).toHaveBeenCalledWith("https://example.com/a", "_blank", "noopener,noreferrer");
    await expect(openExternalUrl("javascript:alert(1)")).rejects.toThrow("unsupported");
    expect(open).toHaveBeenCalledTimes(1);
  });
});

describe("desktop-shell（デスクトップブリッジ）", () => {
  let bridge: ReturnType<typeof installBridge>;

  beforeEach(() => {
    bridge = installBridge();
  });

  afterEach(() => {
    delete window.__NEXUM_DESKTOP_SHELL__;
    vi.restoreAllMocks();
  });

  it("各操作をブリッジへ委譲する", async () => {
    expect(isDesktopShellAvailable()).toBe(true);
    expect(desktopPlatform()).toBe("windows");
    await expect(detectEditors()).resolves.toHaveLength(1);
    const scope = { workspaceId: "w", sessionId: "s", path: "./a.PNG" };
    await openImageInViewer(scope);
    expect(bridge.openImageInViewer).toHaveBeenCalledWith(scope);
    await openFileWith({ workspaceId: "w", path: "C:/repo/a.ts", editor: "intellij", line: 3 });
    expect(bridge.openFileWith).toHaveBeenCalledWith({ workspaceId: "w", path: "C:/repo/a.ts", editor: "intellij", line: 3 });
    await revealInExplorer({ workspaceId: "w", path: "C:/repo/a.ts" });
    expect(bridge.revealInExplorer).toHaveBeenCalledWith({ workspaceId: "w", path: "C:/repo/a.ts" });
    await openLocalHtmlInBrowser({ workspaceId: "w", sessionId: "s", path: "C:/repo/a.html" });
    expect(bridge.openLocalHtmlInBrowser).toHaveBeenCalledWith({ workspaceId: "w", sessionId: "s", path: "C:/repo/a.html" });
    await expect(readDroppedFile("C:/tmp/a.txt")).resolves.toMatchObject({ fileName: "a.txt" });
  });

  it("外部 URL は検証・正規化してからシェルへ渡し、新規タブは開かない", async () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    await openExternalUrl("https://EXAMPLE.com");
    expect(bridge.openExternalUrl).toHaveBeenCalledWith("https://example.com/");
    expect(open).not.toHaveBeenCalled();
    await expect(openExternalUrl("file:///etc/passwd")).rejects.toThrow("unsupported");
    expect(bridge.openExternalUrl).toHaveBeenCalledTimes(1);
  });
});

describe("ダウンロード", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("Base64 バイナリ・テキストを Blob 化し、本文なしは null を返す", () => {
    const binary = readResultToBlob(readResult({ data_base64: "AAEC", mime_type: "application/zip", content_kind: "base64_binary" }));
    expect(binary?.size).toBe(3);
    expect(binary?.type).toBe("application/zip");
    const text = readResultToBlob(readResult({ content: "hello" }));
    expect(text?.size).toBe(5);
    expect(readResultToBlob(readResult({ content_kind: "metadata_only" }))).toBeNull();
  });

  it("破損した Base64 は例外にせず null を返す", () => {
    expect(readResultToBlob(readResult({ data_base64: "%%%not-base64%%%", content_kind: "base64_binary" }))).toBeNull();
  });

  it.each([
    ["../../etc/passwd", ".._.._etc_passwd"],
    ["C:\\repo\\a.txt", "C__repo_a.txt"],
    ['a<b>:"c|d?e*.txt', "a_b___c_d_e_.txt"],
    ["re\u0000port\n.txt", "re_port_.txt"],
    ["", "download"],
    [".", "download"],
    ["..", "download"],
    ["  ", "download"],
  ])("ファイル名 %j を %j へサニタイズする", (raw, expected) => {
    expect(sanitizeFileName(raw)).toBe(expected);
  });

  it("保存時はサニタイズ済みファイル名を使い、クリック失敗時もアンカー除去と URL 解放を行う", () => {
    vi.useFakeTimers();
    const revokeObjectURL = vi.fn();
    Object.defineProperty(URL, "createObjectURL", { value: vi.fn(() => "blob:x"), configurable: true });
    Object.defineProperty(URL, "revokeObjectURL", { value: revokeObjectURL, configurable: true });
    const names: string[] = [];
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
      names.push(this.download);
      throw new Error("blocked");
    });
    try {
      expect(() => saveBlob(new Blob(["x"]), "../secret.txt")).toThrow("blocked");
      expect(names).toEqual([".._secret.txt"]);
      expect(document.querySelector("a[download]")).toBeNull();
      vi.runAllTimers();
      expect(revokeObjectURL).toHaveBeenCalledWith("blob:x");
    } finally {
      vi.useRealTimers();
    }
  });

  it("include_binary_base64 付きで全量取得して保存し、途中までしか読めない場合は reject する", async () => {
    const createObjectURL = vi.fn(() => "blob:download");
    const revokeObjectURL = vi.fn();
    Object.defineProperty(URL, "createObjectURL", { value: createObjectURL, configurable: true });
    Object.defineProperty(URL, "revokeObjectURL", { value: revokeObjectURL, configurable: true });
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => undefined);
    const rpc = vi.fn(async () => readResult({ content: "hello" }));

    await downloadWorkspaceFile(rpc as unknown as RpcCaller, { workspace_id: "w", session_id: "s", path: "/repo/a.txt" });
    expect(rpc).toHaveBeenCalledWith("fs.read_file", {
      workspace_id: "w",
      session_id: "s",
      path: "/repo/a.txt",
      max_bytes: 16 * 1024 * 1024,
      include_binary_base64: true,
    });
    expect(createObjectURL).toHaveBeenCalledTimes(1);
    expect(click).toHaveBeenCalledTimes(1);

    rpc.mockResolvedValueOnce(readResult({ content: "hel", truncated: true }));
    await expect(
      downloadWorkspaceFile(rpc as unknown as RpcCaller, { workspace_id: "w", path: "/repo/a.txt" }),
    ).rejects.toThrow("too large");
    expect(click).toHaveBeenCalledTimes(1);
  });
});

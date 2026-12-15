import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import type { RpcCaller } from "../daemon-client";
import IntegratedBrowserModal, { EXTERNAL_FRAME_SANDBOX, normalizeAddressInput } from "./IntegratedBrowserModal";

afterEach(() => {
  cleanup();
  delete window.__NEXUM_DESKTOP_SHELL__;
  vi.restoreAllMocks();
});

function frame(): HTMLIFrameElement {
  return document.querySelector(".ib-frame") as HTMLIFrameElement;
}

function submitAddress(value: string) {
  const input = screen.getByRole("textbox", { name: "統合ブラウザー" });
  fireEvent.change(input, { target: { value } });
  fireEvent.submit(input.closest("form") as HTMLFormElement);
}

describe("normalizeAddressInput", () => {
  it("スキーム省略時は https を補い、http / https 以外は拒否する", () => {
    expect(normalizeAddressInput("example.com/docs")).toBe("https://example.com/docs");
    expect(normalizeAddressInput("http://localhost:5173")).toBe("http://localhost:5173/");
    expect(normalizeAddressInput("javascript:alert(1)")).toBeNull();
    expect(normalizeAddressInput("file:///etc/passwd")).toBeNull();
    expect(normalizeAddressInput("   ")).toBeNull();
  });

  it("host:port 形式は https を補い、前後空白はアドレスバー側でだけ除去する", () => {
    expect(normalizeAddressInput("localhost:5173")).toBe("https://localhost:5173/");
    expect(normalizeAddressInput("example.com:8080/docs")).toBe("https://example.com:8080/docs");
    expect(normalizeAddressInput("localhost:5173?q=1")).toBe("https://localhost:5173/?q=1");
    expect(normalizeAddressInput("  https://example.com  ")).toBe("https://example.com/");
  });

  it.each(["//evil.com", "\\\\evil.com", "http:example.com", "data:text/html,x", "blob:https://example.com/x", "javascript:1", "data:1", "file:80"])(
    "%s を拒否する",
    (raw) => {
      expect(normalizeAddressInput(raw)).toBeNull();
    },
  );
});

describe("IntegratedBrowserModal", () => {
  it("外部 URL を same-origin なしの sandbox iframe で表示し、埋め込み拒否時の案内を常設する", () => {
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={vi.fn()} />);
    expect(document.querySelector("[data-integrated-browser-modal-root='true']")).toBeTruthy();
    expect(frame().getAttribute("src")).toBe("https://example.com/a");
    expect(frame().getAttribute("sandbox")).toBe(EXTERNAL_FRAME_SANDBOX);
    expect(EXTERNAL_FRAME_SANDBOX).not.toContain("allow-same-origin");
    expect(frame().getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(screen.getByRole("note").textContent).toContain("CSP / X-Frame-Options");
  });

  it("アドレスバーで移動し、戻る / 進む で履歴を辿る", () => {
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={vi.fn()} />);
    const back = screen.getByRole("button", { name: "戻る" }) as HTMLButtonElement;
    const forward = screen.getByRole("button", { name: "進む" }) as HTMLButtonElement;
    expect(back.disabled).toBe(true);

    submitAddress("example.org/b");
    expect(frame().getAttribute("src")).toBe("https://example.org/b");
    expect(back.disabled).toBe(false);

    fireEvent.click(back);
    expect(frame().getAttribute("src")).toBe("https://example.com/a");
    expect(forward.disabled).toBe(false);
    fireEvent.click(forward);
    expect(frame().getAttribute("src")).toBe("https://example.org/b");
  });

  it("不正な URL は読み込まずエラーを表示する", () => {
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={vi.fn()} />);
    submitAddress("javascript:alert(1)");
    expect(screen.getByRole("alert").textContent).toBe("開けない URL 形式です（http / https のみ対応）。");
    expect(frame().getAttribute("src")).toBe("https://example.com/a");
    cleanup();

    render(<IntegratedBrowserModal source={{ kind: "url", url: "data:text/html,x" }} onClose={vi.fn()} />);
    expect(frame()).toBeNull();
    expect(screen.getByRole("alert")).toBeTruthy();
  });

  it("再読込で iframe を作り直し、リンクコピー・デフォルトブラウザー起動を行う", async () => {
    const writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={vi.fn()} />);
    const before = frame();
    fireEvent.click(screen.getByRole("button", { name: "再読込" }));
    expect(frame()).not.toBe(before);

    fireEvent.click(screen.getByRole("button", { name: "リンクをコピー" }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("https://example.com/a"));

    // ツールバーと埋め込み案内バーの両方から開ける。
    const buttons = screen.getAllByRole("button", { name: "デフォルトブラウザーで開く" });
    expect(buttons).toHaveLength(2);
    for (const button of buttons) fireEvent.click(button);
    await waitFor(() => expect(open).toHaveBeenCalledTimes(2));
    expect(open).toHaveBeenCalledWith("https://example.com/a", "_blank", "noopener,noreferrer");
  });

  it("ローカル HTML は fs.read_file の本文を厳格 CSP 付き srcDoc で sandbox 表示する", async () => {
    const rpc = vi.fn(async () => ({ content: "<h1>Report</h1><script>alert(1)</script>" }));
    render(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", sessionId: "s-1", path: "/repo/out/report.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    await waitFor(() => expect(frame()).toBeTruthy());
    expect(rpc).toHaveBeenCalledWith("fs.read_file", {
      workspace_id: "ws-1",
      session_id: "s-1",
      path: "/repo/out/report.html",
      include_binary_base64: false,
    });
    expect(frame().getAttribute("sandbox")).toBe("");
    expect(frame().getAttribute("srcdoc")).toContain("Content-Security-Policy");
    expect(frame().getAttribute("srcdoc")).toContain("Report");
    expect(frame().getAttribute("srcdoc")).not.toContain("<script>");
    expect(frame().getAttribute("src")).toBeNull();
    expect(screen.getByText("ローカル HTML プレビュー")).toBeTruthy();
    expect((screen.getByRole("button", { name: "デフォルトブラウザーで開く" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("デスクトップではローカル HTML をシェル経由で既定ブラウザーに渡す", async () => {
    const openLocalHtmlInBrowser = vi.fn(async () => undefined);
    window.__NEXUM_DESKTOP_SHELL__ = { platform: "windows", openLocalHtmlInBrowser } as unknown as NexumDesktopShellBridge;
    const rpc = vi.fn(async () => ({ content: "<p>x</p>" }));
    render(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", path: "/repo/a.htm" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "デフォルトブラウザーで開く" }));
    await waitFor(() => expect(openLocalHtmlInBrowser).toHaveBeenCalledWith({ workspaceId: "ws-1", path: "/repo/a.htm" }));
  });

  it("読み込み失敗を表示し、Escape・背景クリックで閉じる", async () => {
    const rpc = vi.fn(async () => {
      throw new Error("permission denied");
    });
    const onClose = vi.fn();
    render(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", path: "/repo/a.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={onClose}
      />,
    );
    expect((await screen.findByRole("alert")).textContent).toBe("ファイルを読み込めませんでした: permission denied");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    fireEvent.click(document.querySelector(".ib-backdrop") as HTMLElement);
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("IME 変換中の Escape ではモーダルを閉じない", () => {
    const onClose = vi.fn();
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={onClose} />);
    fireEvent.keyDown(window, { key: "Escape", isComposing: true });
    fireEvent.keyDown(window, { key: "Escape", keyCode: 229 });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("local_html の切替・再読込で古い応答が新しい表示を上書きしない", async () => {
    const pending = new Map<string, (value: { content: string }) => void>();
    const rpc = vi.fn(
      (_method: string, params: { path: string }) =>
        new Promise<{ content: string }>((resolve) => pending.set(params.path, resolve)),
    );
    const { rerender } = render(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", path: "/repo/old.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    rerender(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", path: "/repo/new.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    expect((screen.getByRole("textbox", { name: "統合ブラウザー" }) as HTMLInputElement).value).toBe("/repo/new.html");
    await act(async () => pending.get("/repo/new.html")?.({ content: "<p>NEW</p>" }));
    await act(async () => pending.get("/repo/old.html")?.({ content: "<p>OLD</p>" }));
    expect(frame().getAttribute("srcdoc")).toContain("NEW");
    expect(frame().getAttribute("srcdoc")).not.toContain("OLD");
  });

  it("表示元 URL が差し替わったら履歴とアドレスを同期リセットする", () => {
    const { rerender } = render(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://example.com/a" }} onClose={vi.fn()} />,
    );
    submitAddress("example.org/b");
    rerender(<IntegratedBrowserModal source={{ kind: "url", url: "https://example.net/c" }} onClose={vi.fn()} />);
    expect(frame().getAttribute("src")).toBe("https://example.net/c");
    expect((screen.getByRole("textbox", { name: "統合ブラウザー" }) as HTMLInputElement).value).toBe("https://example.net/c");
    expect((screen.getByRole("button", { name: "戻る" }) as HTMLButtonElement).disabled).toBe(true);
  });
});

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import type { RpcCaller } from "../daemon-client";
import { closeView, getOpenViewsState, openBrowserView, resetOpenViews } from "../open-views/openViewsStore";
import IntegratedBrowserModal, { EXTERNAL_FRAME_SANDBOX, normalizeAddressInput } from "./IntegratedBrowserModal";

afterEach(() => {
  cleanup();
  delete window.__NEXUM_DESKTOP_SHELL__;
  delete window.__NEXUM_BROWSER__;
  resetOpenViews();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function installNativeBrowser() {
  let emit: (event: NexumBrowserEvent) => void = () => {};
  const unsubscribe = vi.fn();
  const bridge = {
    open: vi.fn(async () => undefined),
    navigate: vi.fn(async () => undefined),
    setBounds: vi.fn(async () => undefined),
    setVisible: vi.fn(async () => undefined),
    goBack: vi.fn(async () => undefined),
    goForward: vi.fn(async () => undefined),
    reload: vi.fn(async () => undefined),
    close: vi.fn(async () => undefined),
    onEvent: vi.fn((cb: (event: NexumBrowserEvent) => void) => {
      emit = cb;
      return unsubscribe;
    }),
  };
  const observed: Element[] = [];
  let resize: () => void = () => {};
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(cb: () => void) {
        resize = cb;
      }
      observe(element: Element) {
        observed.push(element);
      }
      disconnect() {}
    },
  );
  window.__NEXUM_BROWSER__ = bridge;
  return { bridge, unsubscribe, observed, emit: (event: NexumBrowserEvent) => act(() => emit(event)), resize: () => resize() };
}

function stubSlotRect(width: number, height: number) {
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({
    x: 10,
    y: 20,
    left: 10,
    top: 20,
    width,
    height,
    right: 10 + width,
    bottom: 20 + height,
    toJSON: () => ({}),
  } as DOMRect);
}

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<undefined>((r) => {
    resolve = () => r(undefined);
  });
  return { promise, resolve };
}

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

  it("ピアのローカル HTML はデスクトップでも既定ブラウザーへ渡さず、sandbox 表示は続ける", async () => {
    const openLocalHtmlInBrowser = vi.fn(async () => undefined);
    window.__NEXUM_DESKTOP_SHELL__ = { platform: "windows", openLocalHtmlInBrowser } as unknown as NexumDesktopShellBridge;
    const rpc = vi.fn(async () => ({ content: "<p>remote</p>" }));
    render(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "peer::pc_b::w9", sessionId: "peer::pc_b::s9", path: "/repo/a.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    await waitFor(() => expect(frame().getAttribute("srcdoc")).toContain("remote"));
    const button = screen.getByRole("button", { name: "デフォルトブラウザーで開く" }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    expect(button.title).toBe("接続先 PC のファイルは自端末のアプリで開けません");
    fireEvent.click(button);
    expect(openLocalHtmlInBrowser).not.toHaveBeenCalled();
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

describe("IntegratedBrowserModal（ネイティブ子 WebView）", () => {
  it("外部 URL はネイティブ子 WebView を矩形付きで開き、iframe と埋め込み案内を出さない", async () => {
    const { bridge, observed, resize } = installNativeBrowser();
    stubSlotRect(640, 480);
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />);
    const slot = document.querySelector(".nx-ib-native-slot") as HTMLElement;
    expect(slot).toBeTruthy();
    expect(frame()).toBeNull();
    expect(screen.queryByRole("note")).toBeNull();
    await waitFor(() =>
      expect(bridge.open).toHaveBeenCalledWith("https://github.com/a", { x: 10, y: 20, width: 640, height: 480 }),
    );
    expect(observed).toEqual([slot]);
    resize();
    fireEvent(window, new Event("resize"));
    expect(bridge.setBounds).toHaveBeenCalledTimes(2);
  });

  it("0x0 矩形（非表示・未レイアウト）は setBounds を送らない", () => {
    const { bridge, resize } = installNativeBrowser();
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />);
    resize();
    fireEvent(window, new Event("resize"));
    expect(bridge.setBounds).not.toHaveBeenCalled();
  });

  it("ネイティブ操作の失敗は内部コード・生の英語を出さず翻訳文言へ正規化し、遷移成功で消す", async () => {
    const { bridge, emit } = installNativeBrowser();
    bridge.open.mockRejectedValueOnce("daemon_port_blocked");
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />);
    expect((await screen.findByRole("alert")).textContent).toBe("許可されていない宛先 URL です");

    emit({ kind: "navigated", url: "https://github.com/b", canGoBack: true, canGoForward: false });
    expect(screen.queryByRole("alert")).toBeNull();

    bridge.goBack.mockRejectedValueOnce(new Error("credentials_not_allowed"));
    fireEvent.click(screen.getByRole("button", { name: "戻る" }));
    expect((await screen.findByRole("alert")).textContent).toBe("開けない URL 形式です（http / https のみ対応）。");

    bridge.reload.mockRejectedValueOnce("failed to reload webview");
    fireEvent.click(screen.getByRole("button", { name: "再読込" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toBe("処理に失敗しました。しばらく待ってから再度お試しください。"),
    );
    expect(document.body.textContent).not.toMatch(/daemon_port_blocked|credentials_not_allowed|failed to/);
  });

  it("子 WebView 内の遷移を親が source.url へ反映しても再 open せず戻る状態を保ち、別 URL では開き直す", async () => {
    const { bridge, emit } = installNativeBrowser();
    let switchTo: (url: string) => void = () => {};
    function Host() {
      const [url, setUrl] = useState("https://github.com/a");
      switchTo = setUrl;
      return <IntegratedBrowserModal source={{ kind: "url", url }} onClose={vi.fn()} onUrlChange={setUrl} />;
    }
    render(<Host />);
    await waitFor(() => expect(bridge.open).toHaveBeenCalledTimes(1));

    emit({ kind: "navigated", url: "https://github.com/b", canGoBack: true, canGoForward: false });
    expect(bridge.open).toHaveBeenCalledTimes(1);
    expect((screen.getByRole("button", { name: "戻る" }) as HTMLButtonElement).disabled).toBe(false);
    expect((screen.getByRole("textbox", { name: "統合ブラウザー" }) as HTMLInputElement).value).toBe("https://github.com/b");

    act(() => switchTo("https://docs.rs/"));
    await waitFor(() => expect(bridge.open).toHaveBeenCalledTimes(2));
    expect(bridge.open).toHaveBeenLastCalledWith("https://docs.rs/", expect.anything());
    expect((screen.getByRole("button", { name: "戻る" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("不正 URL へ切り替えると前ページを隠し、アドレスバー移動で開き直す", () => {
    const { bridge } = installNativeBrowser();
    const { rerender } = render(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />,
    );
    rerender(<IntegratedBrowserModal source={{ kind: "url", url: "javascript:alert(1)" }} onClose={vi.fn()} />);
    expect(bridge.setVisible).toHaveBeenCalledWith(false);

    submitAddress("docs.rs");
    expect(bridge.navigate).not.toHaveBeenCalled();
    expect(bridge.open).toHaveBeenLastCalledWith("https://docs.rs/", expect.anything());
  });

  it("open() 解決前にアンマウントされたら解決後に追撃解放する", async () => {
    const { bridge } = installNativeBrowser();
    const pending = deferred();
    bridge.open.mockReturnValueOnce(pending.promise);
    const { unmount } = render(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />,
    );
    unmount();
    expect(bridge.close).toHaveBeenCalledTimes(1);
    await act(async () => pending.resolve());
    expect(bridge.close).toHaveBeenCalledTimes(2);
  });

  it("ネイティブ側のナビゲーション・読込イベントでアドレスバーと戻る/進むを同期し、操作をブリッジへ委譲する", () => {
    const { bridge, emit } = installNativeBrowser();
    const onUrlChange = vi.fn();
    render(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} onUrlChange={onUrlChange} />,
    );
    const back = screen.getByRole("button", { name: "戻る" }) as HTMLButtonElement;
    const forward = screen.getByRole("button", { name: "進む" }) as HTMLButtonElement;
    expect(back.disabled).toBe(true);

    emit({ kind: "navigated", url: "https://github.com/b", canGoBack: true, canGoForward: false });
    expect((screen.getByRole("textbox", { name: "統合ブラウザー" }) as HTMLInputElement).value).toBe("https://github.com/b");
    expect(onUrlChange).toHaveBeenCalledWith("https://github.com/b");
    expect(back.disabled).toBe(false);
    expect(forward.disabled).toBe(true);

    emit({ kind: "loading", loading: true });
    expect(screen.getByRole("button", { name: "再読込" }).getAttribute("aria-busy")).toBe("true");

    fireEvent.click(back);
    expect(bridge.goBack).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "再読込" }));
    expect(bridge.reload).toHaveBeenCalledTimes(1);
    submitAddress("docs.rs");
    expect(bridge.navigate).toHaveBeenCalledWith("https://docs.rs/");
  });

  it("ネイティブ側の遮断イベントを内部値なしで表示する", () => {
    const { emit } = installNativeBrowser();
    render(<IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />);
    emit({ kind: "blocked", reason: "daemon_port_blocked" });
    expect(screen.getByRole("alert").textContent).toBe("許可されていない宛先 URL です");
  });

  it("最小化ボタンは子 WebView を先に隠し、onMinimize 未指定時は表示しない", () => {
    const { bridge } = installNativeBrowser();
    const onMinimize = vi.fn();
    const { rerender } = render(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />,
    );
    expect(screen.queryByRole("button", { name: "最小化" })).toBeNull();
    rerender(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} onMinimize={onMinimize} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "最小化" }));
    expect(bridge.setVisible).toHaveBeenCalledWith(false);
    expect(onMinimize).toHaveBeenCalledTimes(1);
  });

  it("アンマウント時は外部 URL ビューが残れば隠し、残らなければ破棄する", () => {
    const { bridge, unsubscribe } = installNativeBrowser();
    const id = openBrowserView({ kind: "url", url: "https://github.com/a" });
    const first = render(<IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />);
    first.unmount();
    expect(unsubscribe).toHaveBeenCalledTimes(1);
    expect(bridge.setVisible).toHaveBeenCalledWith(false);
    expect(bridge.close).not.toHaveBeenCalled();

    // モーダル非マウント中に最後の外部 URL ビューを閉じた時点で破棄する。
    closeView(id);
    expect(getOpenViewsState().views).toHaveLength(0);
    expect(bridge.close).toHaveBeenCalledTimes(1);
    const second = render(<IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} onClose={vi.fn()} />);
    second.unmount();
    expect(bridge.close).toHaveBeenCalledTimes(2);
  });

  it("ローカル HTML へ切り替えると子 WebView を外して sandbox iframe で表示する", async () => {
    const { bridge } = installNativeBrowser();
    const rpc = vi.fn(async () => ({ content: "<p>LOCAL</p>" }));
    const { rerender } = render(
      <IntegratedBrowserModal source={{ kind: "url", url: "https://github.com/a" }} rpc={rpc as unknown as RpcCaller} onClose={vi.fn()} />,
    );
    rerender(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", path: "/repo/a.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    expect(bridge.close).toHaveBeenCalledTimes(1);
    expect(document.querySelector(".nx-ib-native-slot")).toBeNull();
    await waitFor(() => expect(frame().getAttribute("srcdoc")).toContain("LOCAL"));
    expect(frame().getAttribute("sandbox")).toBe("");
  });
});

describe("IntegratedBrowserModal（開いているビュー・エラー整形）", () => {
  it("開いているビュー一覧サイドバーで切替・個別閉鎖・新規ブラウザー・すべて閉じるを委譲する", () => {
    const handlers = { onActivate: vi.fn(), onClose: vi.fn(), onNewBrowser: vi.fn(), onCloseAll: vi.fn() };
    const fileId = "file:sess-1:/repo/App.tsx";
    render(
      <IntegratedBrowserModal
        source={{ kind: "url", url: "https://github.com/a" }}
        onClose={vi.fn()}
        openViews={{
          views: [
            {
              id: fileId,
              kind: "file",
              title: "App.tsx",
              subtitle: "/repo/App.tsx",
              target: { path: "/repo/App.tsx" },
              scope: { workspaceId: "ws-1", sessionId: "sess-1" },
              openedAtMs: 1,
            },
            {
              id: "browser:1",
              kind: "browser",
              title: "github.com",
              subtitle: "https://github.com/a",
              source: { kind: "url", url: "https://github.com/a" },
              openedAtMs: 2,
            },
          ],
          activeViewId: "browser:1",
          ...handlers,
        }}
      />,
    );
    const sidebar = screen.getByRole("navigation", { name: "開いているビュー" });
    expect(sidebar.querySelector("[aria-current='true']")?.textContent).toBe("github.com");
    fireEvent.click(screen.getByRole("button", { name: "App.tsx" }));
    expect(handlers.onActivate).toHaveBeenCalledWith(fileId);
    fireEvent.click(screen.getByRole("button", { name: "ビューを閉じる: github.com" }));
    expect(handlers.onClose).toHaveBeenCalledWith("browser:1");
    fireEvent.click(screen.getByRole("button", { name: "新規ブラウザー" }));
    expect(handlers.onNewBrowser).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "すべて閉じる" }));
    expect(handlers.onCloseAll).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "ビュー一覧の表示切替" }));
    expect(sidebar.getAttribute("data-collapsed")).toBe("true");
    expect(screen.queryByRole("button", { name: "App.tsx" })).toBeNull();
  });

  it("ローカル HTML 読込失敗の内部診断文言を露出しない", async () => {
    const rpc = vi.fn(async () => {
      throw new Error("missing field `content` at line 1 column 2");
    });
    render(
      <IntegratedBrowserModal
        source={{ kind: "local_html", workspaceId: "ws-1", path: "/repo/a.html" }}
        rpc={rpc as unknown as RpcCaller}
        onClose={vi.fn()}
      />,
    );
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("ファイルを読み込めませんでした: 処理に失敗しました。しばらく待ってから再度お試しください。");
  });
});

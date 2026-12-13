import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { resetDesktopUpdaterForTest } from "../desktop-updater";
import "../i18n";
import AboutNoticesModal from "./AboutNoticesModal";

const brand = vi.hoisted(() => ({
  appName: "Forked",
  daemonName: "forkedd",
  cliName: "forked",
  repoUrl: "https://example.com/forked",
  defaultDaemonPort: 1,
  version: "9.8",
}));
vi.mock("virtual:nexum-brand", () => ({ default: brand }));

function updaterState(overrides: Partial<UpdaterStateSnapshot> = {}): UpdaterStateSnapshot {
  return {
    enabled: true,
    canAutoInstall: true,
    status: "idle",
    currentVersion: "1.1.0",
    availableVersion: null,
    releaseNotes: null,
    pubDate: null,
    downloadedBytes: 0,
    totalBytes: null,
    errorMessage: null,
    checkedAtEpochMs: null,
    ...overrides,
  };
}

function installUpdater(initial: UpdaterStateSnapshot, checked: UpdaterStateSnapshot) {
  const bridge = {
    getState: vi.fn(async () => initial),
    check: vi.fn(async () => checked),
    downloadAndInstall: vi.fn(async () => checked),
    onStateChange: vi.fn(() => () => {}),
  };
  window.__NEXUM_UPDATER__ = bridge;
  return bridge;
}

describe("AboutNoticesModal", () => {
  afterEach(() => {
    cleanup();
    brand.repoUrl = "https://example.com/forked";
    resetDesktopUpdaterForTest();
    delete window.__NEXUM_UPDATER__;
  });

  it("ブランド名・バージョン・ライセンス・リポジトリリンクを表示する", () => {
    render(<AboutNoticesModal onClose={() => {}} />);
    const dialog = screen.getByRole("dialog");
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect(dialog.getAttribute("aria-label")).toContain("Forked");
    expect(screen.getByText("v9.8")).toBeTruthy();
    expect(screen.getByText("MIT License")).toBeTruthy();
    const repo = screen.getByRole("link", { name: "https://example.com/forked" });
    expect(repo.getAttribute("href")).toBe("https://example.com/forked");
    expect(repo.getAttribute("target")).toBe("_blank");
    expect(repo.getAttribute("rel")).toBe("noopener noreferrer");
  });

  it("http(s) 以外のリポジトリ URL はリンクにしない", () => {
    brand.repoUrl = "javascript:alert(1)";
    render(<AboutNoticesModal onClose={() => {}} />);
    expect(screen.getByText("javascript:alert(1)").closest("a")).toBeNull();
  });

  it("通知をサンドボックス iframe と新しいタブのリンクで開く", () => {
    const { container, rerender } = render(<AboutNoticesModal onClose={() => {}} />);
    const frame = container.querySelector("iframe");
    expect(frame?.getAttribute("sandbox")).toBe("");
    expect(frame?.getAttribute("src")).toBe("/third-party-notices.html");
    const open = screen.getByRole("link", { name: "新しいタブで開く" });
    expect(open.getAttribute("href")).toBe("/third-party-notices.html");
    expect(open.getAttribute("target")).toBe("_blank");
    expect(open.getAttribute("rel")).toBe("noopener noreferrer");

    rerender(<AboutNoticesModal onClose={() => {}} noticesUrl="http://127.0.0.1:1/notices" />);
    expect(container.querySelector("iframe")?.getAttribute("src")).toBe("http://127.0.0.1:1/notices");
  });

  it("不正な noticesUrl は既定の /third-party-notices.html へフォールバックする", () => {
    const unsafeUrls = [
      "javascript:alert(1)",
      "data:text/html,<script>alert(1)</script>",
      "//evil.example/notices",
      "/\\evil",
      "/notices\tbad",
      " https://example.com/notices",
      "http://[::1",
    ];
    for (const url of unsafeUrls) {
      const { container, unmount } = render(<AboutNoticesModal onClose={() => {}} noticesUrl={url} />);
      expect(container.querySelector("iframe")?.getAttribute("src")).toBe("/third-party-notices.html");
      const open = screen.getByRole("link", { name: "新しいタブで開く" });
      expect(open.getAttribute("href")).toBe("/third-party-notices.html");
      unmount();
    }
  });

  it("Escape・背景クリック・閉じるボタンで閉じ、ダイアログ内のクリックでは閉じない", () => {
    const onClose = vi.fn();
    render(<AboutNoticesModal onClose={onClose} />);
    fireEvent.click(screen.getByRole("dialog"));
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(screen.getByRole("dialog").parentElement!);
    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    expect(onClose).toHaveBeenCalledTimes(3);
  });

  it("ブラウザ・PWA（ブリッジ未提供）とアップデータ無効時は更新導線を表示しない", async () => {
    const { unmount } = render(<AboutNoticesModal onClose={() => {}} onOpenUpdater={() => {}} />);
    await act(async () => {});
    expect(screen.queryByText("アップデート")).toBeNull();
    expect(screen.queryByRole("button", { name: "更新を確認" })).toBeNull();
    unmount();

    installUpdater(updaterState({ enabled: false, status: "disabled" }), updaterState({ enabled: false }));
    render(<AboutNoticesModal onClose={() => {}} />);
    await act(async () => {});
    expect(screen.queryByRole("button", { name: "更新を確認" })).toBeNull();
  });

  it("更新を確認して新版が見つかればアップデートモーダルを開く", async () => {
    const bridge = installUpdater(updaterState(), updaterState({ status: "available", availableVersion: "1.2.0" }));
    const onOpenUpdater = vi.fn();
    render(<AboutNoticesModal onClose={() => {}} onOpenUpdater={onOpenUpdater} />);
    fireEvent.click(await screen.findByRole("button", { name: "更新を確認" }));
    await act(async () => {});
    expect(bridge.check).toHaveBeenCalledTimes(1);
    expect(onOpenUpdater).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "v1.2.0 の更新を開く" }));
    expect(onOpenUpdater).toHaveBeenCalledTimes(2);
  });

  it("最新版ならインラインで通知し、確認エラーは alert で示す", async () => {
    const bridge = installUpdater(updaterState(), updaterState({ status: "up_to_date" }));
    const onOpenUpdater = vi.fn();
    render(<AboutNoticesModal onClose={() => {}} onOpenUpdater={onOpenUpdater} />);
    fireEvent.click(await screen.findByRole("button", { name: "更新を確認" }));
    expect(await screen.findByText("最新バージョン（v1.1.0）を利用中です。")).toBeTruthy();
    expect(onOpenUpdater).not.toHaveBeenCalled();

    bridge.check.mockResolvedValueOnce(updaterState({ status: "error", errorMessage: "offline" }));
    fireEvent.click(screen.getByRole("button", { name: "更新を確認" }));
    expect((await screen.findByRole("alert")).textContent).toBe("アップデートに失敗しました: offline");
  });
});

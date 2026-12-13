import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { resetDesktopUpdaterForTest } from "../desktop-updater";
import "../i18n";
import UpdateModal, { releasesUrl } from "./UpdateModal";

const brand = vi.hoisted(() => ({
  appName: "Forked",
  daemonName: "forkedd",
  cliName: "forked",
  repoUrl: "https://example.com/forked",
  defaultDaemonPort: 1,
  version: "1.1",
}));
vi.mock("virtual:nexum-brand", () => ({ default: brand }));

function state(overrides: Partial<UpdaterStateSnapshot> = {}): UpdaterStateSnapshot {
  return {
    enabled: true,
    canAutoInstall: true,
    status: "available",
    currentVersion: "1.1.0",
    availableVersion: "1.2.0",
    releaseNotes: "- 高速化\n- 不具合修正",
    pubDate: "2026-12-01T00:00:00Z",
    downloadedBytes: 0,
    totalBytes: null,
    errorMessage: null,
    checkedAtEpochMs: 1,
    ...overrides,
  };
}

function installBridge(initial: UpdaterStateSnapshot) {
  let push: (snapshot: UpdaterStateSnapshot) => void = () => {};
  const bridge = {
    getState: vi.fn(async () => initial),
    check: vi.fn(async () => state()),
    downloadAndInstall: vi.fn(async () => state({ status: "downloading" })),
    onStateChange: vi.fn((cb: (snapshot: UpdaterStateSnapshot) => void) => {
      push = cb;
      return () => {};
    }),
  };
  window.__NEXUM_UPDATER__ = bridge;
  return { bridge, push: (snapshot: UpdaterStateSnapshot) => act(() => push(snapshot)) };
}

async function renderModal(initial: UpdaterStateSnapshot, onClose = vi.fn()) {
  const fake = installBridge(initial);
  const view = render(<UpdateModal onClose={onClose} />);
  await act(async () => {});
  return { ...fake, view, onClose };
}

describe("UpdateModal", () => {
  afterEach(() => {
    cleanup();
    resetDesktopUpdaterForTest();
    delete window.__NEXUM_UPDATER__;
    brand.repoUrl = "https://example.com/forked";
  });

  it("版数比較・公開日・プレーンテキストのリリースノートを表示し、ワンクリックで適用を開始する", async () => {
    const { bridge, view } = await renderModal(
      state({ releaseNotes: '<img src=x onerror="alert(1)"><script>alert(1)</script>' }),
    );
    expect(view.container.querySelector("[data-update-modal-root]")).toBeTruthy();
    expect(screen.getByRole("dialog").getAttribute("aria-label")).toBe("Forked のアップデート");
    expect(screen.getByText("現在 v1.1.0 → 最新 v1.2.0")).toBeTruthy();
    expect(screen.getByText(/^公開日: 2026/)).toBeTruthy();
    const notes = view.container.querySelector("pre.update-notes")!;
    expect(notes.textContent).toBe('<img src=x onerror="alert(1)"><script>alert(1)</script>');
    expect(view.container.querySelector("script, img")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "ダウンロードしてインストール" }));
    await act(async () => {});
    expect(bridge.downloadAndInstall).toHaveBeenCalledTimes(1);
    expect(screen.getByText("アップデートをダウンロードしています…")).toBeTruthy();
  });

  it("不正な公開日は生文字列のまま、空のリリースノートは案内文を表示する", async () => {
    await renderModal(state({ pubDate: "not-a-date", releaseNotes: "  " }));
    expect(screen.getByText("公開日: not-a-date")).toBeTruthy();
    expect(screen.getByText("リリースノートはありません。")).toBeTruthy();
  });

  it("ダウンロード進捗を % とバイト数で示し、総量不明時は不確定表示にする", async () => {
    const { push, view } = await renderModal(
      state({ status: "downloading", downloadedBytes: 1024 * 1024, totalBytes: 4 * 1024 * 1024 }),
    );
    const progress = view.container.querySelector("progress")!;
    expect(progress.getAttribute("value")).toBe("25");
    expect(screen.getByText("25%（1.0 MiB / 4.0 MiB）")).toBeTruthy();

    push(state({ status: "downloading", downloadedBytes: 2048, totalBytes: null }));
    expect(view.container.querySelector("progress")!.hasAttribute("value")).toBe(false);
    expect(screen.getByText("2.0 KiB ダウンロード済み")).toBeTruthy();
  });

  it("署名検証・デーモン停止・インストール・再起動の各段階をブランド名で表示し、停止以降は閉じられない", async () => {
    const onClose = vi.fn();
    const { push } = await renderModal(state({ status: "verifying" }), onClose);
    expect(screen.getByText("Ed25519 署名を検証しています…")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    const close = screen.getByRole("button", { name: "閉じる" }) as HTMLButtonElement;
    expect(close.disabled).toBe(false);
    push(state({ status: "shutting_down_daemon" }));
    expect(screen.getByText("forkedd を安全に停止しています…")).toBeTruthy();
    expect(close.disabled).toBe(true);
    expect(close.getAttribute("aria-disabled")).toBe("true");
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(close);
    fireEvent.click(screen.getByRole("dialog").parentElement!);

    push(state({ status: "installing" }));
    expect(screen.getByText(/インストールしています/)).toBeTruthy();
    push(state({ status: "restarting" }));
    expect(screen.getByText("Forked を再起動しています…")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("ポータブル版は自動適用せず https のリリースページへ案内し、https 以外の URL はリンクにしない", async () => {
    const { bridge, view } = await renderModal(state({ canAutoInstall: false }));
    expect(screen.queryByRole("button", { name: "ダウンロードしてインストール" })).toBeNull();
    expect(screen.getByText(/ポータブル版として実行中/)).toBeTruthy();
    const link = screen.getByRole("link", { name: "リリースページを開く" });
    expect(link.getAttribute("href")).toBe("https://example.com/forked/releases/latest");
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("rel")).toBe("noopener noreferrer");
    expect(bridge.downloadAndInstall).not.toHaveBeenCalled();
    view.unmount();

    brand.repoUrl = "http://example.com/forked";
    render(<UpdateModal onClose={() => {}} />);
    await act(async () => {});
    expect(screen.queryByRole("link", { name: "リリースページを開く" })).toBeNull();
  });

  it("releasesUrl は https 以外・資格情報付き・不正な URL を拒否する", () => {
    expect(releasesUrl("https://example.com/forked/")).toBe("https://example.com/forked/releases/latest");
    expect(releasesUrl("http://example.com/forked")).toBeNull();
    expect(releasesUrl("javascript:alert(1)")).toBeNull();
    expect(releasesUrl("https://user:pass@example.com/forked")).toBeNull();
    expect(releasesUrl("not a url")).toBeNull();
    expect(releasesUrl("https://")).toBeNull();
    expect(releasesUrl(" https://example.com/forked?tab=readme#top ")).toBe("https://example.com/forked/releases/latest");
  });

  it("エラーは alert で示し、更新が判明していれば再適用、未判明なら再確認する", async () => {
    const { bridge, push } = await renderModal(state({ status: "error", errorMessage: "signature mismatch" }));
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("アップデートに失敗しました");
    expect(alert.textContent).toContain("signature mismatch");
    fireEvent.click(screen.getByRole("button", { name: "再試行" }));
    await act(async () => {});
    expect(bridge.downloadAndInstall).toHaveBeenCalledTimes(1);

    push(state({ status: "error", availableVersion: null, errorMessage: "offline" }));
    fireEvent.click(screen.getByRole("button", { name: "再試行" }));
    await act(async () => {});
    expect(bridge.check).toHaveBeenCalledTimes(1);
  });

  it("最新版のときは現在の版と再確認ボタンを表示し、ブリッジの失敗を通知する", async () => {
    const { bridge } = await renderModal(state({ status: "up_to_date", availableVersion: null, releaseNotes: null }));
    expect(screen.getByText("最新バージョン（v1.1.0）を利用中です。")).toBeTruthy();
    expect(screen.queryByText("リリースノート")).toBeNull();
    bridge.check.mockRejectedValueOnce(new Error("window not authorized"));
    fireEvent.click(screen.getByRole("button", { name: "再確認" }));
    await act(async () => {});
    expect(screen.getByRole("alert").textContent).toContain("window not authorized");
  });
});

import { afterEach, describe, expect, it, vi } from "vitest";
import {
  checkForUpdates,
  checkForUpdatesOnStartup,
  downloadPercent,
  getUpdaterSnapshot,
  refreshUpdaterState,
  resetDesktopUpdaterForTest,
  shouldShowUpdatePill,
  subscribeUpdater,
} from "./desktop-updater";

function state(overrides: Partial<UpdaterStateSnapshot> = {}): UpdaterStateSnapshot {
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

function installBridge(initial: UpdaterStateSnapshot, checked = state({ status: "available", availableVersion: "1.2.0" })) {
  let push: ((snapshot: UpdaterStateSnapshot) => void) | null = null;
  const unsubscribe = vi.fn();
  const bridge = {
    getState: vi.fn(async () => initial),
    check: vi.fn(async () => checked),
    downloadAndInstall: vi.fn(async () => state({ status: "downloading" })),
    onStateChange: vi.fn((cb: (snapshot: UpdaterStateSnapshot) => void) => {
      push = cb;
      return unsubscribe;
    }),
  };
  window.__NEXUM_UPDATER__ = bridge;
  return { bridge, unsubscribe, push: (snapshot: UpdaterStateSnapshot) => push?.(snapshot) };
}

describe("desktop-updater", () => {
  afterEach(() => {
    resetDesktopUpdaterForTest();
    delete window.__NEXUM_UPDATER__;
  });

  it("ブリッジが無い環境では null を返し、購読・確認とも何もしない", async () => {
    const listener = vi.fn();
    const unsubscribe = subscribeUpdater(listener);
    expect(getUpdaterSnapshot()).toBeNull();
    expect(await checkForUpdates()).toBeNull();
    await checkForUpdatesOnStartup();
    unsubscribe();
    expect(listener).not.toHaveBeenCalled();
  });

  it("状態変化の通知を 1 回だけ購読し、購読者へ最新スナップショットを配る", () => {
    const { bridge, push } = installBridge(state());
    const first = vi.fn();
    const second = vi.fn();
    const unsubscribeFirst = subscribeUpdater(first);
    subscribeUpdater(second);
    expect(bridge.onStateChange).toHaveBeenCalledTimes(1);

    const next = state({ status: "downloading", downloadedBytes: 10, totalBytes: 100 });
    push(next);
    expect(getUpdaterSnapshot()).toEqual(next);
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(1);

    unsubscribeFirst();
    push(state({ status: "verifying" }));
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(2);
  });

  it("起動時は enabled かつ idle のときだけ 1 回確認し、結果をストアへ反映する", async () => {
    const { bridge } = installBridge(state());
    await checkForUpdatesOnStartup();
    await checkForUpdatesOnStartup();
    expect(bridge.getState).toHaveBeenCalledTimes(1);
    expect(bridge.check).toHaveBeenCalledTimes(1);
    expect(getUpdaterSnapshot()?.status).toBe("available");
  });

  it.each([state({ enabled: false, status: "disabled" }), state({ status: "up_to_date" }), state({ status: "downloading" })])(
    "起動時に $status（enabled=$enabled）なら確認しない",
    async (initial) => {
      const { bridge } = installBridge(initial);
      await checkForUpdatesOnStartup();
      expect(bridge.check).not.toHaveBeenCalled();
      expect(getUpdaterSnapshot()).toEqual(initial);
    },
  );

  it("起動時の確認失敗は投げずに握りつぶす", async () => {
    const { bridge } = installBridge(state());
    bridge.check.mockRejectedValueOnce(new Error("offline"));
    await expect(checkForUpdatesOnStartup()).resolves.toBeUndefined();
    expect(getUpdaterSnapshot()?.status).toBe("idle");
  });

  it("手動の確認失敗は呼び出し元へ伝える", async () => {
    const { bridge } = installBridge(state());
    bridge.check.mockRejectedValueOnce(new Error("unauthorized window"));
    await expect(checkForUpdates()).rejects.toThrow("unauthorized window");
  });

  it("取得待機中に新しい状態が届いたら古い getState 結果で上書きせず、リセットを跨いだ応答は破棄する", async () => {
    const { bridge, push } = installBridge(state());
    let resolveState: (snapshot: UpdaterStateSnapshot) => void = () => {};
    bridge.getState.mockImplementationOnce(() => new Promise((resolve) => (resolveState = resolve)));
    const refreshing = refreshUpdaterState();
    const newer = state({ status: "downloading", downloadedBytes: 10, totalBytes: 100 });
    push(newer);
    resolveState(state({ status: "available", availableVersion: "1.2.0" }));
    expect(await refreshing).toEqual(newer);
    expect(getUpdaterSnapshot()).toEqual(newer);

    let resolveCheck: (snapshot: UpdaterStateSnapshot) => void = () => {};
    bridge.check.mockImplementationOnce(() => new Promise((resolve) => (resolveCheck = resolve)));
    const checking = checkForUpdates();
    resetDesktopUpdaterForTest();
    resolveCheck(state({ status: "available", availableVersion: "1.2.0" }));
    expect(await checking).toBeNull();
    expect(getUpdaterSnapshot()).toBeNull();
  });

  it("更新ピルは enabled かつ更新あり・適用中の段階だけ表示する", () => {
    const shown: UpdaterPhase[] = ["available", "downloading", "verifying", "shutting_down_daemon", "installing", "restarting"];
    const hidden: UpdaterPhase[] = ["disabled", "idle", "checking", "up_to_date", "error"];
    for (const status of shown) expect(shouldShowUpdatePill(state({ status }))).toBe(true);
    for (const status of hidden) expect(shouldShowUpdatePill(state({ status }))).toBe(false);
    expect(shouldShowUpdatePill(state({ enabled: false, status: "available" }))).toBe(false);
    expect(shouldShowUpdatePill(null)).toBe(false);
  });

  it("進捗率は総バイト数が分かる場合だけ 0〜100 の整数で返す", () => {
    expect(downloadPercent(state({ downloadedBytes: 512, totalBytes: 1024 }))).toBe(50);
    expect(downloadPercent(state({ downloadedBytes: 2048, totalBytes: 1024 }))).toBe(100);
    expect(downloadPercent(state({ downloadedBytes: 512, totalBytes: null }))).toBeNull();
    expect(downloadPercent(state({ downloadedBytes: 0, totalBytes: 0 }))).toBeNull();
  });
});

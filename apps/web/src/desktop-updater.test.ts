import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  AUTO_UPDATE_INTERVAL_MS,
  AUTO_UPDATE_STARTUP_DELAY_MS,
  checkForUpdates,
  checkForUpdatesSilently,
  downloadAndInstallUpdate,
  downloadPercent,
  formatSimVer,
  getUpdaterSnapshot,
  isDesktopUpdaterAvailable,
  refreshUpdaterState,
  resetDesktopUpdaterForTest,
  shouldShowUpdatePill,
  subscribeUpdater,
  useAutoUpdateCheck,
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

const available = state({ status: "available", availableVersion: "1.2.0" });

/** 外部から解決できる Promise。 */
function deferred<T>() {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

function setVisibility(value: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", { value, configurable: true });
  document.dispatchEvent(new Event("visibilitychange"));
}

/** フェイクタイマーを進め、発火した確認の Promise 連鎖まで解決させる。 */
async function advance(ms: number) {
  await act(() => vi.advanceTimersByTimeAsync(ms));
}

describe("desktop-updater", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    resetDesktopUpdaterForTest();
    delete window.__NEXUM_UPDATER__;
    Reflect.deleteProperty(document, "visibilityState");
  });

  it("ブリッジが無い環境では null を返し、購読・確認とも何もしない", async () => {
    const listener = vi.fn();
    const unsubscribe = subscribeUpdater(listener);
    expect(getUpdaterSnapshot()).toBeNull();
    expect(await checkForUpdates()).toBeNull();
    expect(await checkForUpdatesSilently()).toBeNull();
    unsubscribe();
    expect(listener).not.toHaveBeenCalled();
  });

  it("ブリッジの有無でデスクトップ版のアップデータ利用可否を判定する", () => {
    expect(isDesktopUpdaterAvailable()).toBe(false);
    installBridge(state());
    expect(isDesktopUpdaterAvailable()).toBe(true);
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

  it("サイレント確認は未取得なら状態を取得してから silent 指定で確認し、結果をストアへ反映する", async () => {
    const { bridge } = installBridge(state());
    expect(await checkForUpdatesSilently()).toEqual(available);
    expect(bridge.getState).toHaveBeenCalledTimes(1);
    expect(bridge.check).toHaveBeenCalledWith({ silent: true });
    expect(getUpdaterSnapshot()).toEqual(available);
  });

  it.each([state({ enabled: false, status: "disabled" }), state({ status: "downloading" }), state({ status: "installing" })])(
    "サイレント確認は $status（enabled=$enabled）なら確認しない",
    async (initial) => {
      const { bridge } = installBridge(initial);
      expect(await checkForUpdatesSilently()).toBeNull();
      expect(bridge.check).not.toHaveBeenCalled();
      expect(getUpdaterSnapshot()).toEqual(initial);
    },
  );

  it("サイレント確認の失敗・error 応答・確認中の通知は投げずに捨て、既存の更新ありを保持する", async () => {
    const { bridge, push } = installBridge(available);
    await refreshUpdaterState();
    bridge.check.mockRejectedValueOnce(new Error("offline"));
    await expect(checkForUpdatesSilently()).resolves.toBeNull();
    expect(getUpdaterSnapshot()).toEqual(available);

    bridge.check.mockImplementationOnce(async () => {
      push(state({ status: "checking" }));
      push(state({ status: "error", errorMessage: "timeout" }));
      return state({ status: "error", errorMessage: "timeout" });
    });
    await expect(checkForUpdatesSilently()).resolves.toBeNull();
    expect(getUpdaterSnapshot()).toEqual(available);

    push(state({ status: "error", errorMessage: "manual" }));
    expect(getUpdaterSnapshot()?.status).toBe("error");
  });

  it("SimVer 表記へ正規化する", () => {
    expect(formatSimVer("1.4.0")).toBe("v1.4");
    expect(formatSimVer("v1.4.0")).toBe("v1.4");
    expect(formatSimVer("1.4.1")).toBe("v1.4.1");
    expect(formatSimVer("1.4")).toBe("v1.4");
    expect(formatSimVer("1.4.0-rc.1")).toBe("v1.4.0-rc.1");
    expect(formatSimVer("")).toBe("");
    expect(formatSimVer("   ")).toBe("");
    expect(formatSimVer("v")).toBe("");
  });

  it("サイレント確認の応答待ち中に始めた手動適用の通知は抑止せず、遅れたサイレント応答で上書きしない", async () => {
    const { bridge, push } = installBridge(available);
    await refreshUpdaterState();
    const silentCheck = deferred<UpdaterStateSnapshot>();
    bridge.check.mockImplementationOnce(() => silentCheck.promise);
    const silent = checkForUpdatesSilently();
    await vi.waitFor(() => expect(bridge.check).toHaveBeenCalledTimes(1));

    const install = deferred<UpdaterStateSnapshot>();
    bridge.downloadAndInstall.mockImplementationOnce(() => install.promise);
    const installing = downloadAndInstallUpdate();
    push(state({ status: "downloading", availableVersion: "1.2.0" }));
    expect(getUpdaterSnapshot()?.status).toBe("downloading");
    const failed = state({ status: "error", availableVersion: "1.2.0", errorMessage: "signature" });
    push(failed);
    expect(getUpdaterSnapshot()).toEqual(failed);
    install.resolve(failed);
    expect(await installing).toEqual(failed);

    silentCheck.resolve(available);
    expect(await silent).toBeNull();
    expect(getUpdaterSnapshot()).toEqual(failed);
  });

  it("サイレント確認の応答待ち中に始めた手動確認の通知は抑止せず、完了後に届いたサイレント応答で上書きしない", async () => {
    const { bridge, push } = installBridge(state({ status: "up_to_date" }));
    await refreshUpdaterState();
    const silentCheck = deferred<UpdaterStateSnapshot>();
    const manualCheck = deferred<UpdaterStateSnapshot>();
    bridge.check.mockImplementationOnce(() => silentCheck.promise).mockImplementationOnce(() => manualCheck.promise);
    const silent = checkForUpdatesSilently();
    await vi.waitFor(() => expect(bridge.check).toHaveBeenCalledTimes(1));

    const manual = checkForUpdates();
    push(state({ status: "checking" }));
    expect(getUpdaterSnapshot()?.status).toBe("checking");
    const latest = state({ status: "up_to_date", checkedAtEpochMs: 2 });
    manualCheck.resolve(latest);
    expect(await manual).toEqual(latest);

    silentCheck.resolve(available);
    expect(await silent).toBeNull();
    expect(getUpdaterSnapshot()).toEqual(latest);
    expect(await checkForUpdatesSilently()).toEqual(available);
  });

  it("手動操作の実行中はサイレント確認を始めない", async () => {
    const { bridge } = installBridge(state());
    await refreshUpdaterState();
    const install = deferred<UpdaterStateSnapshot>();
    bridge.downloadAndInstall.mockImplementationOnce(() => install.promise);
    const installing = downloadAndInstallUpdate();
    expect(await checkForUpdatesSilently()).toBeNull();
    expect(bridge.check).not.toHaveBeenCalled();
    install.resolve(state({ status: "installing" }));
    await installing;
  });

  it("マウント 5 秒後に初回確認し、以後 4 時間周期で再確認する", async () => {
    vi.useFakeTimers();
    const { bridge } = installBridge(state(), state({ status: "up_to_date" }));
    renderHook(() => useAutoUpdateCheck());
    await advance(AUTO_UPDATE_STARTUP_DELAY_MS - 1);
    expect(bridge.check).not.toHaveBeenCalled();
    await advance(1);
    expect(bridge.check).toHaveBeenCalledTimes(1);
    await advance(AUTO_UPDATE_INTERVAL_MS - 1);
    expect(bridge.check).toHaveBeenCalledTimes(1);
    await advance(1);
    expect(bridge.check).toHaveBeenCalledTimes(2);
  });

  it("表示へ戻ったときは前回確認から 4 時間以上経過した場合だけ再確認する", async () => {
    vi.useFakeTimers();
    const { bridge } = installBridge(state(), state({ status: "up_to_date" }));
    renderHook(() => useAutoUpdateCheck());
    setVisibility("visible");
    await advance(AUTO_UPDATE_STARTUP_DELAY_MS);
    expect(bridge.check).toHaveBeenCalledTimes(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + AUTO_UPDATE_INTERVAL_MS - 1);
    setVisibility("visible");
    await advance(0);
    expect(bridge.check).toHaveBeenCalledTimes(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + 1);
    setVisibility("visible");
    await advance(0);
    expect(bridge.check).toHaveBeenCalledTimes(2);
  });

  it("表示復帰で確認した場合はその時点から 4 時間後へ再予約し、周期の位相ずれで確認を飛ばさない", async () => {
    vi.useFakeTimers();
    const { bridge } = installBridge(state(), state({ status: "up_to_date" }));
    renderHook(() => useAutoUpdateCheck());
    await advance(AUTO_UPDATE_STARTUP_DELAY_MS);
    expect(bridge.check).toHaveBeenCalledTimes(1);

    vi.setSystemTime(Date.now() + AUTO_UPDATE_INTERVAL_MS + 1);
    setVisibility("visible");
    await advance(0);
    expect(bridge.check).toHaveBeenCalledTimes(2);

    await advance(AUTO_UPDATE_INTERVAL_MS - 1);
    expect(bridge.check).toHaveBeenCalledTimes(2);
    await advance(1);
    expect(bridge.check).toHaveBeenCalledTimes(3);
  });

  it("アンマウント後に届いた自動確認の応答は共有ストアへ反映しない", async () => {
    vi.useFakeTimers();
    const { bridge } = installBridge(state());
    const pending = deferred<UpdaterStateSnapshot>();
    bridge.check.mockImplementationOnce(() => pending.promise);
    const { unmount } = renderHook(() => useAutoUpdateCheck());
    await advance(AUTO_UPDATE_STARTUP_DELAY_MS);
    expect(bridge.check).toHaveBeenCalledTimes(1);
    unmount();
    pending.resolve(available);
    await advance(0);
    expect(getUpdaterSnapshot()).toEqual(state());
  });

  it("一時停止中と更新の適用中は自動確認を見送る", async () => {
    vi.useFakeTimers();
    const { bridge, push } = installBridge(state(), state({ status: "up_to_date" }));
    const { rerender } = renderHook(({ paused }) => useAutoUpdateCheck({ paused }), { initialProps: { paused: true } });
    await advance(AUTO_UPDATE_STARTUP_DELAY_MS);
    expect(bridge.check).not.toHaveBeenCalled();

    rerender({ paused: false });
    act(() => push(state({ status: "downloading", availableVersion: "1.2.0" })));
    await advance(AUTO_UPDATE_INTERVAL_MS);
    expect(bridge.check).not.toHaveBeenCalled();

    act(() => push(state({ status: "idle" })));
    await advance(AUTO_UPDATE_INTERVAL_MS);
    expect(bridge.check).toHaveBeenCalledTimes(1);
  });

  it("ブリッジが無い環境ではタイマーもリスナーも登録しない", () => {
    vi.useFakeTimers();
    const addListener = vi.spyOn(document, "addEventListener");
    renderHook(() => useAutoUpdateCheck());
    expect(vi.getTimerCount()).toBe(0);
    expect(addListener).not.toHaveBeenCalledWith("visibilitychange", expect.any(Function));
  });

  it("アンマウント時にタイマーと visibilitychange リスナーを解放する", async () => {
    vi.useFakeTimers();
    const { bridge } = installBridge(state(), state({ status: "up_to_date" }));
    const removeListener = vi.spyOn(document, "removeEventListener");
    const { unmount } = renderHook(() => useAutoUpdateCheck());
    await advance(AUTO_UPDATE_STARTUP_DELAY_MS);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
    expect(removeListener).toHaveBeenCalledWith("visibilitychange", expect.any(Function));
    vi.setSystemTime(Date.now() + AUTO_UPDATE_INTERVAL_MS);
    setVisibility("visible");
    await advance(AUTO_UPDATE_INTERVAL_MS);
    expect(bridge.check).toHaveBeenCalledTimes(1);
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
    resolveState(available);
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
    for (const status of shown) expect(shouldShowUpdatePill(state({ status, availableVersion: "1.2.0" }))).toBe(true);
    for (const status of hidden) expect(shouldShowUpdatePill(state({ status, availableVersion: "1.2.0" }))).toBe(false);
    expect(shouldShowUpdatePill(state({ status: "available", availableVersion: null }))).toBe(false);
    for (const availableVersion of ["", "   ", "v"]) {
      expect(shouldShowUpdatePill(state({ status: "available", availableVersion }))).toBe(false);
    }
    expect(shouldShowUpdatePill(state({ enabled: false, status: "available", availableVersion: "1.2.0" }))).toBe(false);
    expect(shouldShowUpdatePill(null)).toBe(false);
  });

  it("進捗率は総バイト数が分かる場合だけ 0〜100 の整数で返す", () => {
    expect(downloadPercent(state({ downloadedBytes: 512, totalBytes: 1024 }))).toBe(50);
    expect(downloadPercent(state({ downloadedBytes: 2048, totalBytes: 1024 }))).toBe(100);
    expect(downloadPercent(state({ downloadedBytes: 512, totalBytes: null }))).toBeNull();
    expect(downloadPercent(state({ downloadedBytes: 0, totalBytes: 0 }))).toBeNull();
  });
});

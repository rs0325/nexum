import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { DaemonConnection } from "./daemon-client";
import i18n from "./i18n";

describe("App", () => {
  afterEach(async () => {
    cleanup();
    await i18n.changeLanguage("ja");
    delete window.__NEXUM_ON_UI_READY__;
  });

  it("初回描画後に nexum:ui-ready を 1 回だけ記録して通知する", async () => {
    const onReady = vi.fn();
    window.__NEXUM_ON_UI_READY__ = onReady;
    const { unmount } = render(<App connection={new DaemonConnection(null)} />);
    await act(() => new Promise((resolve) => requestAnimationFrame(resolve)));
    unmount();
    render(<App connection={new DaemonConnection(null)} />);
    await act(() => new Promise((resolve) => requestAnimationFrame(resolve)));

    expect(performance.getEntriesByName("nexum:ui-ready")).toHaveLength(1);
    expect(onReady).toHaveBeenCalledTimes(1);
    expect(onReady.mock.calls[0][0].uiReadyEpochMs).toEqual(expect.any(Number));
  });

  it("ブランド名と SimVer を表示し、未設定時は接続案内を出す", () => {
    render(<App connection={new DaemonConnection(null)} />);
    expect(screen.getByText(brand.appName)).toBeTruthy();
    expect(screen.getByText(`v${brand.version}`)).toBeTruthy();
    expect(screen.getByRole("status").textContent).toContain("未設定");
    expect(screen.getByText(/VITE_NEXUM_AUTH_TOKEN/)).toBeTruthy();
  });

  it("ヘッダから言語とテーマを即時に切り替える", () => {
    render(<App connection={new DaemonConnection(null)} />);
    fireEvent.click(screen.getByRole("button", { name: "English" }));
    expect(screen.getByRole("status").textContent).toContain("Not configured");
    expect(document.documentElement.lang).toBe("en");

    fireEvent.click(screen.getByRole("button", { name: "Switch to light theme" }));
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(localStorage.getItem("nexum.theme")).toBe("light");
  });
});

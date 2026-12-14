import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { getAppearanceSettings, resetAppearanceSettingsForTests } from "../appearance/appearanceStore";
import { getPromptSettings, resetPromptSettingsForTests } from "../composer/promptSettingsStore";
import "../i18n";
import { getSoundSettings, resetSoundSettingsForTests } from "../sound/soundSettingsStore";
import * as synth from "../sound/soundSynth";
import SettingsModal from "./SettingsModal";

function renderModal() {
  const onClose = vi.fn();
  const view = render(<SettingsModal onClose={onClose} />);
  return { ...view, onClose };
}

const openTab = (name: string) => fireEvent.click(screen.getByRole("tab", { name }));

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  delete window.__NEXUM_CLOSE__;
  localStorage.clear();
  resetAppearanceSettingsForTests();
  resetSoundSettingsForTests();
  resetPromptSettingsForTests();
});

describe("SettingsModal", () => {
  it("縦タブで 3 タブを表示し、Web / PWA では閉じ方タブを出さない", () => {
    const { container, onClose } = renderModal();
    expect(container.ownerDocument.querySelector("[data-settings-modal-root]")).not.toBeNull();
    const tablist = screen.getByRole("tablist", { name: "設定" });
    expect(tablist.getAttribute("aria-orientation")).toBe("vertical");
    expect(within(tablist).getAllByRole("tab").map((tab) => tab.textContent)).toEqual(["外観・背景", "通知サウンド", "プロンプト操作"]);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
  });

  it("外観タブで背景モード・画像・不透明度・ドット背景を即時反映する", async () => {
    renderModal();
    expect(screen.queryByLabelText(/画像を選択/)).toBeNull();

    fireEvent.click(screen.getByLabelText("全ビュー統一"));
    expect(getAppearanceSettings().backgroundMode).toBe("unified");
    const upload = screen.getByLabelText("全ビュー統一: 画像を選択") as HTMLInputElement;
    expect(upload.accept).toBe("image/png,image/jpeg,image/webp,image/gif,image/avif");
    const clear = screen.getByRole("button", { name: "全ビュー統一: クリア" }) as HTMLButtonElement;
    expect(clear.disabled).toBe(true);

    await act(async () => {
      fireEvent.change(upload, { target: { files: [new File(["x"], "sky.webp", { type: "image/webp" })] } });
    });
    expect(getAppearanceSettings().slots.unified).toMatchObject({ hasImage: true, fileName: "sky.webp" });
    expect(screen.getByText("sky.webp")).toBeTruthy();
    expect(clear.disabled).toBe(false);

    fireEvent.change(screen.getByLabelText("全ビュー統一: 不透明度"), { target: { value: "65" } });
    expect(getAppearanceSettings().slots.unified.opacity).toBe(0.65);
    expect(screen.getByText("65%")).toBeTruthy();

    await act(async () => {
      fireEvent.click(clear);
    });
    expect(getAppearanceSettings().slots.unified.hasImage).toBe(false);

    fireEvent.click(screen.getByLabelText("ビュー別"));
    expect(screen.getByLabelText("Dock: 画像を選択")).toBeTruthy();
    expect(screen.getByLabelText("Canvas: 画像を選択")).toBeTruthy();
    expect(screen.getByLabelText("Inbox: 画像を選択")).toBeTruthy();

    fireEvent.click(screen.getByLabelText("Canvas ドット背景"));
    expect(getAppearanceSettings().canvasDotGrid).toBe(false);
  });

  it("許可外の画像形式はエラーを表示して保存しない", async () => {
    renderModal();
    fireEvent.click(screen.getByLabelText("ビュー別"));
    await act(async () => {
      fireEvent.change(screen.getByLabelText("Dock: 画像を選択"), {
        target: { files: [new File(["<svg/>"], "x.svg", { type: "image/svg+xml" })] },
      });
    });
    expect(screen.getByRole("alert").textContent).toContain("PNG");
    expect(getAppearanceSettings().slots.dock.hasImage).toBe(false);
  });

  it("通知サウンドタブで ON/OFF・音量・イベント別・再生タイミングを保存し、テスト再生を呼ぶ", () => {
    const play = vi.spyOn(synth, "testPlaySound").mockReturnValue(true);
    renderModal();
    openTab("通知サウンド");
    fireEvent.change(screen.getByLabelText("音量"), { target: { value: "80" } });
    expect(getSoundSettings().volume).toBe(0.8);
    fireEvent.click(screen.getByLabelText("エラー発生時"));
    expect(getSoundSettings().onError).toBe(false);
    fireEvent.click(screen.getByLabelText("バックグラウンドのみ"));
    expect(getSoundSettings().onlyWhenUnfocused).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "ターン完了時: テスト再生" }));
    fireEvent.click(screen.getByRole("button", { name: "承認・質問待ち時: テスト再生" }));
    fireEvent.click(screen.getByRole("button", { name: "エラー発生時: テスト再生" }));
    expect(play.mock.calls.map(([kind]) => kind)).toEqual(["complete", "attention", "error"]);

    fireEvent.click(screen.getByLabelText("通知音を有効にする"));
    expect(getSoundSettings().enabled).toBe(false);
    expect(screen.getByLabelText("音量").matches(":disabled")).toBe(true);
  });

  it("プロンプト操作タブで送信キーと既定表示を promptSettingsStore へ反映する", () => {
    renderModal();
    openTab("プロンプト操作");
    expect((screen.getByLabelText("Enter で送信（Shift+Enter で改行）") as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByLabelText("Ctrl/Cmd+Enter で送信"));
    expect(getPromptSettings().sendKeybind).toBe("mod_enter");
    fireEvent.click(screen.getByLabelText("生テキスト"));
    expect(getPromptSettings().defaultMessageViewMode).toBe("raw");
  });

  it("デスクトップでは閉じ方タブに現在値を読み込み、選択を即時同期する", async () => {
    const setBehavior = vi.fn(async (behavior: DesktopCloseBehavior) => ({ behavior }));
    window.__NEXUM_CLOSE__ = {
      getBehavior: vi.fn(async () => ({ behavior: "tray" as const })),
      setBehavior,
      executeAction: vi.fn(async () => {}),
      onCloseRequested: () => () => {},
    };
    renderModal();
    await act(async () => openTab("閉じ方・常駐"));
    expect((screen.getByLabelText("トレイに格納して常駐") as HTMLInputElement).checked).toBe(true);
    await act(async () => {
      fireEvent.click(screen.getByLabelText("デーモンを含めて完全終了"));
    });
    expect(setBehavior).toHaveBeenCalledWith("quit_all");
    expect((screen.getByLabelText("デーモンを含めて完全終了") as HTMLInputElement).checked).toBe(true);
  });

  it("StrictMode の二重 effect でも閉じ方の現在値を読み込み、ラジオ操作を受け付ける", async () => {
    const getBehavior = vi.fn(async () => ({ behavior: "ask" as const }));
    const setBehavior = vi.fn(async (behavior: DesktopCloseBehavior) => ({ behavior }));
    window.__NEXUM_CLOSE__ = {
      getBehavior,
      setBehavior,
      executeAction: vi.fn(async () => {}),
      onCloseRequested: () => () => {},
    };
    render(
      <StrictMode>
        <SettingsModal onClose={vi.fn()} />
      </StrictMode>,
    );
    await act(async () => openTab("閉じ方・常駐"));
    expect(getBehavior.mock.calls.length).toBeGreaterThanOrEqual(2);
    const tray = screen.getByLabelText("トレイに格納して常駐") as HTMLInputElement;
    expect((screen.getByLabelText("毎回確認する（既定）") as HTMLInputElement).checked).toBe(true);
    expect(tray.matches(":disabled")).toBe(false);
    await act(async () => {
      fireEvent.click(tray);
    });
    expect(setBehavior).toHaveBeenCalledWith("tray");
    expect(tray.checked).toBe(true);
  });
});

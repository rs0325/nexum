import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { StrictMode, type ComponentProps } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getAppearanceSettings, resetAppearanceSettingsForTests } from "../appearance/appearanceStore";
import { getPromptSettings, resetPromptSettingsForTests } from "../composer/promptSettingsStore";
import i18n from "../i18n";
import { reloadKeybindsForTests, setKeybind } from "../keybindings/keybindStore";
import { getSoundSettings, resetSoundSettingsForTests } from "../sound/soundSettingsStore";
import * as synth from "../sound/soundSynth";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import SettingsModal from "./SettingsModal";

function renderModal(props: Partial<ComponentProps<typeof SettingsModal>> = {}) {
  const onClose = vi.fn();
  const view = render(<SettingsModal onClose={onClose} {...props} />);
  return { ...view, onClose };
}

function mockDesktopClose(current: DesktopCloseBehavior = "ask") {
  const getBehavior = vi.fn(async () => ({ behavior: current }));
  const setBehavior = vi.fn(async (behavior: DesktopCloseBehavior) => ({ behavior }));
  window.__NEXUM_CLOSE__ = {
    getBehavior,
    setBehavior,
    executeAction: vi.fn(async () => {}),
    onCloseRequested: () => () => {},
  };
  return { getBehavior, setBehavior };
}

const WEB_TABS = [
  "一般",
  "外観・背景",
  "プロンプト操作",
  "キーバインド",
  "通知サウンド",
  "略語・用語辞書",
  "プロバイダー",
  "遠隔アクセス",
  "PC グループ",
  "会話の引き継ぎ",
  "アプリ情報・ライセンス",
];

const openTab = (name: string) => fireEvent.click(screen.getByRole("tab", { name }));

beforeEach(() => {
  URL.createObjectURL = vi.fn(() => "blob:preview");
  URL.revokeObjectURL = vi.fn();
});

afterEach(async () => {
  cleanup();
  await i18n.changeLanguage("ja");
  vi.restoreAllMocks();
  delete window.__NEXUM_CLOSE__;
  localStorage.clear();
  resetAppearanceSettingsForTests();
  resetSoundSettingsForTests();
  resetPromptSettingsForTests();
  reloadKeybindsForTests();
  delete document.documentElement.dataset.theme;
});

describe("SettingsModal", () => {
  it("縦タブで 11 タブを表示し、Web / PWA では閉じ方タブを出さない", () => {
    const { container, onClose } = renderModal();
    expect(container.ownerDocument.querySelector('[data-settings-modal-root="true"]')).not.toBeNull();
    expect(screen.getByRole("dialog", { name: "設定" }).getAttribute("aria-modal")).toBe("true");
    const tablist = screen.getByRole("tablist", { name: "設定カテゴリ" });
    expect(tablist.getAttribute("aria-orientation")).toBe("vertical");
    expect(within(tablist).getAllByRole("tab").map((tab) => tab.textContent)).toEqual(WEB_TABS);
    expect(screen.getByRole("tab", { name: "一般" }).getAttribute("aria-selected")).toBe("true");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
  });

  it("デスクトップでは閉じ方タブを含む 12 タブを表示する", () => {
    mockDesktopClose();
    renderModal();
    const tabs = within(screen.getByRole("tablist")).getAllByRole("tab").map((tab) => tab.textContent);
    expect(tabs).toEqual([...WEB_TABS.slice(0, 10), "閉じ方・常駐", "アプリ情報・ライセンス"]);
  });

  it("上下・Home・End キーでタブを移動し、選択とフォーカスを追従させる", () => {
    renderModal();
    const general = screen.getByRole("tab", { name: "一般" });
    general.focus();
    fireEvent.keyDown(general, { key: "ArrowDown" });
    const appearance = screen.getByRole("tab", { name: "外観・背景" });
    expect(appearance.getAttribute("aria-selected")).toBe("true");
    expect(document.activeElement).toBe(appearance);
    expect(appearance.tabIndex).toBe(0);
    expect(general.tabIndex).toBe(-1);
    fireEvent.keyDown(appearance, { key: "ArrowUp" });
    fireEvent.keyDown(general, { key: "ArrowUp" });
    expect(document.activeElement).toBe(screen.getByRole("tab", { name: "アプリ情報・ライセンス" }));
    fireEvent.keyDown(document.activeElement!, { key: "Home" });
    expect(document.activeElement).toBe(general);
    fireEvent.keyDown(general, { key: "End" });
    expect(screen.getByRole("tab", { name: "アプリ情報・ライセンス" }).getAttribute("aria-selected")).toBe("true");
  });

  it("PC グループタブへ矢印キーとクリックで移動し、既定では PeerGroupSettingsPanel を遅延読み込みする", async () => {
    const callRpc = vi.fn(async () => ({
      local_peer: { peer_id: "peer-local", display_name: "Main PC", detected_lan_urls: [], lan_listener_active: false },
      members: [],
      peer_workspaces: [],
      peer_sessions: [],
      peer_attentions: [],
    })) as unknown as RpcCaller;
    const store = new CoreStore(callRpc);
    render(
      <CoreProvider value={{ store, connection: { callRpc } as DaemonConnection }}>
        <SettingsModal onClose={vi.fn()} initialTab="remoteAccess" />
      </CoreProvider>,
    );
    const remote = screen.getByRole("tab", { name: "遠隔アクセス" });
    remote.focus();
    fireEvent.keyDown(remote, { key: "ArrowDown" });
    const peerGroup = screen.getByRole("tab", { name: "PC グループ" });
    expect(peerGroup.getAttribute("aria-selected")).toBe("true");
    expect(document.activeElement).toBe(peerGroup);
    expect(await screen.findByText("新しい PC グループを作成")).toBeTruthy();
    expect(callRpc).toHaveBeenCalledWith("peer_group.status");
    fireEvent.keyDown(peerGroup, { key: "ArrowDown" });
    expect(screen.getByRole("tab", { name: "会話の引き継ぎ" }).getAttribute("aria-selected")).toBe("true");
    openTab("PC グループ");
    expect(peerGroup.getAttribute("aria-selected")).toBe("true");
  });

  it("プロバイダータブは既定で ProviderSettingsPanel を遅延読み込みし、render 指定時はそれを優先する", async () => {
    const callRpc = vi.fn(async () => ({ providers: [], checked_at_ms: Date.now() })) as unknown as RpcCaller;
    const store = new CoreStore(callRpc);
    const view = render(
      <CoreProvider value={{ store, connection: { callRpc } as DaemonConnection }}>
        <SettingsModal onClose={vi.fn()} />
      </CoreProvider>,
    );
    openTab("プロバイダー");
    expect(await screen.findByText("プロバイダーが見つかりません。")).toBeTruthy();
    expect(document.querySelector("[data-provider-settings-root]")).not.toBeNull();
    expect(callRpc).toHaveBeenCalledWith("provider.connections.list");
    view.unmount();

    renderModal({ initialTab: "providers", renderProvidersTab: () => <p>custom providers</p> });
    expect(screen.getByRole("tabpanel").textContent).toBe("custom providers");
  });

  it("renderPeerGroupTab を渡すと PC グループタブはその描画を優先する", () => {
    renderModal({ initialTab: "peerGroup", renderPeerGroupTab: () => <p>custom peer panel</p> });
    expect(screen.getByRole("tabpanel").textContent).toBe("custom peer panel");
  });

  it("バックドロップクリックで閉じ、ダイアログ内クリックでは閉じない", () => {
    const { container, onClose } = renderModal();
    fireEvent.click(screen.getByRole("dialog"));
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.click(container.ownerDocument.querySelector("[data-settings-modal-root]")!);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("子要素が Escape を preventDefault した場合はモーダルを閉じない", () => {
    const { onClose } = renderModal({
      initialTab: "keybindings",
      renderKeybindingsTab: () => <input aria-label="キー入力" onKeyDown={(event) => event.preventDefault()} />,
    });
    fireEvent.keyDown(screen.getByLabelText("キー入力"), { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("IME 変換中の Escape ではモーダルを閉じない", () => {
    const { onClose } = renderModal();
    fireEvent.keyDown(window, { key: "Escape", isComposing: true });
    fireEvent.keyDown(window, { key: "Escape", keyCode: 229 });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("一般タブで表示言語を即時に切り替え、コールバックへ通知する", async () => {
    const onLanguageChange = vi.fn();
    renderModal({ onLanguageChange });
    await act(async () => {
      fireEvent.click(screen.getByLabelText("English"));
    });
    expect(onLanguageChange).toHaveBeenCalledWith("en");
    expect(await screen.findByRole("tab", { name: "General" })).toBeTruthy();
    expect(i18n.language).toBe("en");
    await act(async () => {
      fireEvent.click(screen.getByLabelText("日本語"));
    });
    await waitFor(() => expect(i18n.language).toBe("ja"));
    expect(onLanguageChange).toHaveBeenLastCalledWith("ja");
  });

  it("一般タブのテーマは onThemeChange があれば委ね、無ければ data-theme を書き換える", () => {
    const onThemeChange = vi.fn();
    const { unmount } = renderModal({ theme: "dark", onThemeChange });
    expect((screen.getByLabelText("ダーク") as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByLabelText("ライト"));
    expect(onThemeChange).toHaveBeenCalledWith("light");
    expect(document.documentElement.dataset.theme).toBeUndefined();
    unmount();

    renderModal();
    fireEvent.click(screen.getByLabelText("ライト"));
    expect(document.documentElement.dataset.theme).toBe("light");
    expect((screen.getByLabelText("ライト") as HTMLInputElement).checked).toBe(true);
  });

  it("外観タブで背景モード・画像・不透明度・ドット背景を即時反映する", async () => {
    renderModal({ initialTab: "appearance" });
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

  it("画像を設定したスロットだけにプレビューを出し、ドラッグ・ホイール・キー・スライダー・プリセット・フィットで位置と拡大率を調整する", async () => {
    renderModal({ initialTab: "appearance" });
    fireEvent.click(screen.getByLabelText("ビュー別"));
    expect(screen.queryByRole("group", { name: "Dock: 背景のプレビュー" })).toBeNull();
    await act(async () => {
      fireEvent.change(screen.getByLabelText("Dock: 画像を選択"), {
        target: { files: [new File(["x"], "dock.png", { type: "image/png" })] },
      });
    });
    expect(screen.queryByRole("group", { name: "Canvas: 背景のプレビュー" })).toBeNull();
    const stage = screen.getByRole("group", { name: "Dock: 背景のプレビュー" });
    await waitFor(() => expect(stage.querySelector<HTMLElement>(".view-bg-image")?.style.backgroundImage).toContain("blob:preview"));
    expect(stage.textContent).toContain("100% · 50%, 50%");
    const dock = () => getAppearanceSettings().slots.dock;
    const reset = screen.getByRole("button", { name: "Dock: 位置・拡大を既定に戻す" }) as HTMLButtonElement;
    expect(reset.disabled).toBe(true);

    // 画面を覆う表示では右へドラッグすると左側が見える（位置が減る）。
    fireEvent.pointerDown(stage, { button: 0, clientX: 100, clientY: 100 });
    fireEvent.pointerMove(stage, { clientX: 124, clientY: 86.5 });
    fireEvent.pointerUp(stage);
    expect(dock()).toMatchObject({ positionX: 40, positionY: 60 });
    fireEvent.pointerMove(stage, { clientX: 300, clientY: 300 });
    expect(dock()).toMatchObject({ positionX: 40, positionY: 60 });

    fireEvent.wheel(stage, { deltaY: 0 });
    expect(dock().scale).toBe(1);
    fireEvent.wheel(stage, { deltaY: -100 });
    fireEvent.wheel(stage, { deltaY: -100 });
    expect(dock().scale).toBe(1.2);
    fireEvent.wheel(stage, { deltaY: 100 });
    expect(dock().scale).toBe(1.1);
    expect(stage.querySelector<HTMLElement>(".view-bg-image")!.style.transform).toBe("scale(1.1)");

    // 修飾キー付きショートカットと IME 変換中は背景操作へ奪わない。
    fireEvent.keyDown(stage, { key: "0", ctrlKey: true });
    fireEvent.keyDown(stage, { key: "+", metaKey: true });
    fireEvent.keyDown(stage, { key: "ArrowLeft", altKey: true });
    fireEvent.keyDown(stage, { key: "ArrowRight", isComposing: true });
    expect(dock()).toMatchObject({ positionX: 40, positionY: 60, scale: 1.1 });

    // 右クリックは無視し、ドラッグ中の別ポインターで上書きされず lostpointercapture で終了する。
    fireEvent.pointerDown(stage, { button: 2, pointerId: 2, clientX: 0, clientY: 0 });
    fireEvent.pointerMove(stage, { pointerId: 2, clientX: 50, clientY: 50 });
    expect(dock()).toMatchObject({ positionX: 40, positionY: 60 });
    fireEvent.pointerDown(stage, { button: 0, pointerId: 3, clientX: 0, clientY: 0 });
    fireEvent.pointerDown(stage, { button: 0, pointerId: 9, clientX: 0, clientY: 0 });
    fireEvent.pointerUp(stage, { pointerId: 9 });
    fireEvent.lostPointerCapture(stage, { pointerId: 3 });
    fireEvent.pointerMove(stage, { pointerId: 3, clientX: 50, clientY: 50 });
    expect(dock()).toMatchObject({ positionX: 40, positionY: 60 });

    fireEvent.keyDown(stage, { key: "ArrowRight" });
    fireEvent.keyDown(stage, { key: "ArrowUp", shiftKey: true });
    fireEvent.keyDown(stage, { key: "+" });
    expect(dock()).toMatchObject({ positionX: 45, positionY: 59, scale: 1.2 });
    fireEvent.keyDown(stage, { key: "0" });
    expect(dock()).toMatchObject({ positionX: 50, positionY: 50, scale: 1, fit: "cover" });

    fireEvent.change(screen.getByLabelText("Dock: 拡大率"), { target: { value: "250" } });
    fireEvent.change(screen.getByLabelText("Dock: 横位置"), { target: { value: "30" } });
    fireEvent.change(screen.getByLabelText("Dock: 縦位置"), { target: { value: "70" } });
    expect(dock()).toMatchObject({ positionX: 30, positionY: 70, scale: 2.5 });
    expect(stage.textContent).toContain("250% · 30%, 70%");

    const topRight = screen.getByRole("button", { name: "右上" });
    expect(topRight.getAttribute("aria-pressed")).toBe("false");
    expect(topRight.getAttribute("title")).toBe("右上");
    fireEvent.click(topRight);
    expect(dock()).toMatchObject({ positionX: 100, positionY: 0 });
    expect(topRight.getAttribute("aria-pressed")).toBe("true");

    const contain = screen.getByRole("button", { name: "画像全体を表示" });
    fireEvent.click(contain);
    expect(dock().fit).toBe("contain");
    expect(contain.getAttribute("aria-pressed")).toBe("true");
    // 拡大中（250%）の contain では画像を掴んで動かす向きになる。
    fireEvent.click(screen.getByRole("button", { name: "中央" }));
    fireEvent.pointerDown(stage, { button: 0, pointerId: 4, clientX: 0, clientY: 0 });
    fireEvent.pointerMove(stage, { pointerId: 4, clientX: 24, clientY: 13.5 });
    fireEvent.pointerCancel(stage, { pointerId: 4 });
    expect(dock()).toMatchObject({ positionX: 40, positionY: 40 });
    // 等倍（100%）の contain では枠内に収まるため画像自体をドラッグ方向へ動かす。
    fireEvent.change(screen.getByLabelText("Dock: 拡大率"), { target: { value: "100" } });
    fireEvent.click(screen.getByRole("button", { name: "中央" }));
    fireEvent.pointerDown(stage, { button: 0, pointerId: 5, clientX: 0, clientY: 0 });
    fireEvent.pointerMove(stage, { pointerId: 5, clientX: 24, clientY: 13.5 });
    fireEvent.pointerUp(stage, { pointerId: 5 });
    expect(dock()).toMatchObject({ positionX: 60, positionY: 60 });

    expect(reset.disabled).toBe(false);
    fireEvent.click(reset);
    expect(dock()).toMatchObject({ hasImage: true, positionX: 50, positionY: 50, scale: 1, fit: "cover" });
    expect(reset.disabled).toBe(true);
  });

  it("縮小の下限は cover で 100%、contain で 50% になり、cover へ戻すと等倍で表示する", async () => {
    renderModal({ initialTab: "appearance" });
    fireEvent.click(screen.getByLabelText("ビュー別"));
    await act(async () => {
      fireEvent.change(screen.getByLabelText("Dock: 画像を選択"), {
        target: { files: [new File(["x"], "dock.png", { type: "image/png" })] },
      });
    });
    const stage = screen.getByRole("group", { name: "Dock: 背景のプレビュー" });
    const slider = screen.getByLabelText("Dock: 拡大率") as HTMLInputElement;
    const dock = () => getAppearanceSettings().slots.dock;

    expect(slider.min).toBe("100");
    fireEvent.wheel(stage, { deltaY: 100 });
    fireEvent.keyDown(stage, { key: "-" });
    expect(dock().scale).toBe(1);

    fireEvent.click(screen.getByRole("button", { name: "画像全体を表示" }));
    expect(slider.min).toBe("50");
    fireEvent.change(slider, { target: { value: "60" } });
    fireEvent.keyDown(stage, { key: "-" });
    fireEvent.wheel(stage, { deltaY: 100 });
    expect(dock().scale).toBe(0.5);
    expect(stage.textContent).toContain("50% · 50%, 50%");

    fireEvent.click(screen.getByRole("button", { name: "画面いっぱいに表示" }));
    expect(dock().scale).toBe(0.5);
    expect(slider.min).toBe("100");
    expect(slider.value).toBe("100");
    expect(stage.textContent).toContain("100% · 50%, 50%");
    fireEvent.keyDown(stage, { key: "+" });
    expect(dock().scale).toBe(1.1);
  });

  it.each([
    [1200, 1000, 1.2],
    [400, 1000, 0.75],
    [3000, 1000, 2.4],
    [0, 0, 16 / 9],
  ])("プレビューの縦横比を表示中のビュー（%i×%i）に合わせる", async (width, height, ratio) => {
    const hidden = document.createElement("div");
    hidden.className = "workbench-layer";
    hidden.hidden = true;
    const layer = document.createElement("div");
    layer.className = "workbench-layer";
    layer.getBoundingClientRect = () => new DOMRect(0, 0, width, height);
    document.body.append(hidden, layer);
    try {
      renderModal({ initialTab: "appearance" });
      fireEvent.click(screen.getByLabelText("ビュー別"));
      await act(async () => {
        fireEvent.change(screen.getByLabelText("Dock: 画像を選択"), {
          target: { files: [new File(["x"], "dock.png", { type: "image/png" })] },
        });
      });
      const stage = screen.getByRole("group", { name: "Dock: 背景のプレビュー" });
      expect(Number(stage.style.getPropertyValue("--bg-stage-ratio"))).toBeCloseTo(ratio);
    } finally {
      hidden.remove();
      layer.remove();
    }
  });

  it("外観タブでカード不透明度を即時反映し、リセットで既定へ戻す", () => {
    renderModal({ initialTab: "appearance" });
    const reset = screen.getByRole("button", { name: "不透明度を既定に戻す" }) as HTMLButtonElement;
    expect(reset.disabled).toBe(true);

    fireEvent.change(screen.getByLabelText("プロンプトカードの不透明度"), { target: { value: "40" } });
    fireEvent.change(screen.getByLabelText("応答カードの不透明度"), { target: { value: "72" } });
    expect(getAppearanceSettings()).toMatchObject({ promptCardOpacity: 0.4, assistantCardOpacity: 0.72 });
    expect(document.documentElement.style.getPropertyValue("--nx-prompt-card-opacity")).toBe("0.4");
    expect(screen.getByText("40%")).toBeTruthy();
    expect(screen.getByText("72%")).toBeTruthy();

    expect(reset.disabled).toBe(false);
    fireEvent.click(reset);
    expect(getAppearanceSettings()).toMatchObject({ promptCardOpacity: 1, assistantCardOpacity: 1 });
    expect(screen.getAllByText("100%")).toHaveLength(2);
  });

  it("外観タブで文字サイズをプリセット・スライダーから即時反映し、リセットで既定へ戻す", () => {
    renderModal({ initialTab: "appearance" });
    const cssSize = () => document.documentElement.style.getPropertyValue("--nx-chat-font-size");
    const group = within(screen.getByRole("group", { name: "プロンプト・応答の文字サイズ" }));
    const slider = group.getByRole("slider") as HTMLInputElement;
    const reset = group.getByRole("button", { name: "文字サイズを既定に戻す" }) as HTMLButtonElement;
    const pressed = () => group.queryAllByRole("button", { pressed: true }).map((button) => button.textContent);
    expect([slider.min, slider.max, slider.step, slider.value]).toEqual(["12", "18", "1", "14"]);
    expect(pressed()).toEqual(["標準 14px"]);
    expect(reset.disabled).toBe(true);

    for (const [name, px] of [["小 12px", 12], ["標準 14px", 14], ["大 16px", 16], ["特大 18px", 18]] as const) {
      fireEvent.click(group.getByRole("button", { name }));
      expect(getAppearanceSettings().chatFontSize).toBe(px);
      expect(cssSize()).toBe(`${px}px`);
      expect(slider.value).toBe(String(px));
      expect(pressed()).toEqual([name]);
    }

    fireEvent.change(slider, { target: { value: "15" } });
    expect(cssSize()).toBe("15px");
    expect(slider.getAttribute("aria-valuetext")).toBe("15px");
    expect(group.getByText("15px")).toBeTruthy();
    expect(pressed()).toEqual([]);

    fireEvent.click(reset);
    expect(getAppearanceSettings().chatFontSize).toBe(14);
    expect(pressed()).toEqual(["標準 14px"]);
    expect(reset.disabled).toBe(true);
  });

  it("許可外の画像形式はエラーを表示して保存しない", async () => {
    renderModal({ initialTab: "appearance" });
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

  it("プロンプト操作タブは旧 2 択ラジオを出さず、現在の送信キーバインドを表示してキーバインドタブへ移動する", () => {
    renderModal({ renderKeybindingsTab: () => <p>keybindings-panel</p> });
    openTab("プロンプト操作");
    expect(screen.queryByLabelText("Enter で送信（Shift+Enter で改行）")).toBeNull();
    expect(screen.queryByLabelText("Ctrl/Cmd+Enter で送信")).toBeNull();
    const panel = screen.getByRole("tabpanel");
    expect(panel.querySelector("kbd")?.textContent).toBe("Enter");
    act(() => setKeybind("composer.submit", "Mod+Shift+Enter"));
    expect(panel.querySelector("kbd")?.textContent).toBe("Ctrl+Shift+Enter");
    expect(panel.textContent).toContain("（現在の設定: Ctrl+Shift+Enter）");

    fireEvent.click(screen.getByRole("button", { name: "キーバインド設定で変更…" }));
    const keybindingsTab = screen.getByRole("tab", { name: "キーバインド" });
    expect(keybindingsTab.getAttribute("aria-selected")).toBe("true");
    expect(document.activeElement).toBe(keybindingsTab);
    expect(screen.getByRole("tabpanel").textContent).toBe("keybindings-panel");
  });

  it("プロンプト操作タブで既定表示を promptSettingsStore へ反映する", () => {
    renderModal();
    openTab("プロンプト操作");
    fireEvent.click(screen.getByLabelText("生テキスト"));
    expect(getPromptSettings().defaultMessageViewMode).toBe("raw");
    expect(screen.queryByText("プロンプト入力モード")).toBeNull();
  });

  it("プロンプト操作タブで composerInputMode が渡されたときだけ入力モードを切り替えられる", () => {
    const onComposerInputModeChange = vi.fn();
    renderModal({ initialTab: "prompt", composerInputMode: "markdown_live", onComposerInputModeChange });
    expect((screen.getByLabelText("Markdown 自動整形") as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByLabelText("生テキスト (Raw)"));
    expect(onComposerInputModeChange).toHaveBeenCalledWith("raw");
  });

  it.each([
    ["keybindings", "renderKeybindingsTab", "キーバインド"],
    ["glossary", "renderGlossaryTab", "略語・用語辞書"],
    ["remoteAccess", "renderRemoteAccessTab", "遠隔アクセス"],
    ["import", "renderImportTab", "会話の引き継ぎ"],
    ["about", "renderAboutTab", "アプリ情報・ライセンス"],
  ] as const)("initialTab=%s で %s スロットを描画する", (initialTab, slot, label) => {
    renderModal({ initialTab, [slot]: () => <p>slot-{initialTab}</p> });
    expect(screen.getByRole("tab", { name: label }).getAttribute("aria-selected")).toBe("true");
    expect(screen.getByRole("tabpanel").textContent).toBe(`slot-${initialTab}`);
  });

  it("スロット未指定のタブは案内を表示し、アプリ情報は既存画面を埋め込む", async () => {
    renderModal({ initialTab: "keybindings" });
    expect(screen.getByRole("tabpanel").textContent).toContain("準備中");
    openTab("遠隔アクセス");
    expect(screen.getByRole("tabpanel").textContent).toContain("「遠隔アクセス設定」から開けます。");
    openTab("会話の引き継ぎ");
    expect(screen.getByRole("tabpanel").textContent).toContain("「会話を引き継ぐ」から開けます。");
    openTab("アプリ情報・ライセンス");
    expect(await screen.findByText("アプリ情報")).toBeTruthy();
    expect(screen.getByRole("tabpanel").querySelector(".nx-settings-embedded-host [data-about-notices-root]")).not.toBeNull();
  });

  it("Web / PWA で initialTab=close を指定しても一般タブを開く", () => {
    renderModal({ initialTab: "close" });
    expect(screen.queryByRole("tab", { name: "閉じ方・常駐" })).toBeNull();
    expect(screen.getByRole("tab", { name: "一般" }).getAttribute("aria-selected")).toBe("true");
  });

  it("デスクトップでは閉じ方タブに現在値を読み込み、選択を即時同期する", async () => {
    const { setBehavior } = mockDesktopClose("tray");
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
    const { getBehavior, setBehavior } = mockDesktopClose();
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

  it("デスクトップでは initialTab=close で閉じ方タブを直接開き、StrictMode でも現在値を読み込む", async () => {
    const { getBehavior } = mockDesktopClose("quit_app");
    await act(async () => {
      render(
        <StrictMode>
          <SettingsModal onClose={vi.fn()} initialTab="close" />
        </StrictMode>,
      );
    });
    expect(getBehavior).toHaveBeenCalled();
    expect((screen.getByLabelText("アプリのみ終了（デーモン継続）") as HTMLInputElement).checked).toBe(true);
  });
});

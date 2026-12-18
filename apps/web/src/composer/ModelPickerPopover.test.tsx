import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import { ModelPickerPopover, type ModelPickerOption } from "./ModelPickerPopover";

const option = (id: string, providerId: string): ModelPickerOption => ({ id, displayName: id, providerId, providerName: providerId });
const names = () => screen.queryAllByRole("option").map((el) => el.querySelector(".nx-mp-model-name")?.textContent);

afterEach(cleanup);

describe("ModelPickerPopover", () => {
  it("複数プロバイダーではレールを出し、絞り込みで選択中のプロバイダーが消えたら「すべて」へ戻す", () => {
    const { rerender } = render(
      <ModelPickerPopover options={[option("a-1", "anthropic"), option("o-1", "openai")]} onSelectModel={vi.fn()} defaultOpen />,
    );
    expect(document.querySelector(".nx-mp-rail")).not.toBeNull();
    fireEvent.click(screen.getByRole("tab", { name: "openai" }));
    expect(names()).toEqual(["o-1"]);

    rerender(<ModelPickerPopover options={[option("a-1", "anthropic"), option("a-2", "anthropic")]} onSelectModel={vi.fn()} defaultOpen />);
    expect(names()).toEqual(["a-1", "a-2"]);
    expect(document.querySelector(".nx-mp-rail")).toBeNull();
    expect(document.querySelector(".nx-model-picker-popover.is-compact")).not.toBeNull();
  });

  it("お気に入りがあれば単一プロバイダーでもレールを残す", () => {
    render(
      <ModelPickerPopover options={[{ ...option("a-1", "anthropic"), favorite: true }]} onSelectModel={vi.fn()} defaultOpen />,
    );
    expect(screen.getByRole("tab", { name: "お気に入り" })).toBeTruthy();
    expect(document.querySelector(".nx-mp-rail")).not.toBeNull();
  });

  it("候補 0 件では案内を出し、導線未指定ならボタンを出さずカスタム ID は使える", () => {
    const onSelectModel = vi.fn();
    render(<ModelPickerPopover options={[]} onSelectModel={onSelectModel} defaultOpen />);
    expect(screen.getByText("利用可能なモデルがありません。プロバイダーを有効化・認証してください。")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "プロバイダー設定を開く" })).toBeNull();
    fireEvent.change(screen.getByRole("textbox", { name: "カスタムモデル ID" }), { target: { value: "my-model" } });
    fireEvent.click(screen.getByRole("button", { name: "適用" }));
    expect(onSelectModel).toHaveBeenCalledWith("my-model");
  });

  it("同じモデル ID が複数ドライバーにあっても両方を出し、選択中ドライバーの候補だけを強調して候補ごと通知する", () => {
    const onSelectModel = vi.fn();
    const options: ModelPickerOption[] = [
      { ...option("claude-sonnet-4-6", "claude-code"), providerName: "Claude Code CLI", driverId: "claude-cli" },
      { ...option("claude-sonnet-4-6", "agy"), providerName: "AGY", driverId: "acp:agy" },
    ];
    render(
      <ModelPickerPopover
        options={options}
        selectedModelId="claude-sonnet-4-6"
        selectedDriverId="claude-cli"
        onSelectModel={onSelectModel}
        defaultOpen
      />,
    );
    const rows = screen.getAllByRole("option");
    expect(rows).toHaveLength(2);
    expect(rows.map((el) => el.querySelector(".nx-mp-provider-badge")?.textContent)).toEqual(["Claude Code CLI", "AGY"]);
    expect(rows.map((el) => el.getAttribute("aria-selected"))).toEqual(["true", "false"]);

    fireEvent.click(rows[1]);
    expect(onSelectModel).toHaveBeenCalledWith("claude-sonnet-4-6", options[1]);
  });

  it("プロバイダー絞り込み中はバッジを省き、Ctrl+数字とカスタム ID もそのプロバイダーの候補として通知する", () => {
    const onSelectModel = vi.fn();
    const options: ModelPickerOption[] = [
      { ...option("a-1", "anthropic"), driverId: "claude-cli" },
      { ...option("o-1", "openai"), driverId: "nexum-harness" },
    ];
    render(<ModelPickerPopover options={options} onSelectModel={onSelectModel} defaultOpen />);
    fireEvent.keyDown(screen.getByRole("dialog"), { key: "1", ctrlKey: true });
    expect(onSelectModel).toHaveBeenLastCalledWith("a-1", options[0]);

    fireEvent.click(document.querySelector(".nx-model-picker-trigger")!);
    fireEvent.click(screen.getByRole("tab", { name: "openai" }));
    expect(document.querySelector(".nx-mp-provider-badge")).toBeNull();
    fireEvent.change(screen.getByRole("textbox", { name: "カスタムモデル ID" }), { target: { value: " custom-x " } });
    fireEvent.click(screen.getByRole("button", { name: "適用" }));
    expect(onSelectModel).toHaveBeenLastCalledWith("custom-x", {
      id: "custom-x",
      displayName: "custom-x",
      providerId: "openai",
      providerName: "openai",
      driverId: "nexum-harness",
    });
  });

  it("選択中ドライバーに一致する候補がなければ、別ドライバーの同名モデルへアイコン・強調を帰属させない", () => {
    const options: ModelPickerOption[] = [
      { ...option("claude-sonnet-4-6", "agy"), providerName: "AGY", driverId: "acp:agy" },
    ];
    render(
      <ModelPickerPopover
        options={options}
        selectedModelId="claude-sonnet-4-6"
        selectedDriverId="claude-cli"
        fallbackDriverId="claude-cli"
        onSelectModel={vi.fn()}
        defaultOpen
      />,
    );
    const trigger = document.querySelector(".nx-model-picker-trigger")!;
    expect(trigger.querySelector("[data-model-brand]")?.getAttribute("data-model-brand")).toBe("anthropic");
    expect(screen.getByRole("option").getAttribute("aria-selected")).toBe("false");
  });

  it("同じドライバー内で同名モデルを複数プロバイダーが出すとき、選択中プロバイダーの候補だけを強調する", () => {
    const options: ModelPickerOption[] = [
      { ...option("gemini-2.5-pro", "gemini"), driverId: "nexum-harness" },
      { ...option("gemini-2.5-pro", "vertex"), driverId: "nexum-harness" },
    ];
    render(
      <ModelPickerPopover
        options={options}
        selectedModelId="gemini-2.5-pro"
        selectedDriverId="nexum-harness"
        selectedProviderId="vertex"
        onSelectModel={vi.fn()}
        defaultOpen
      />,
    );
    expect(screen.getAllByRole("option").map((el) => el.getAttribute("aria-selected"))).toEqual(["false", "true"]);
  });

  it("お気に入りタブでも複数プロバイダーならプロバイダーバッジを出す", () => {
    const options: ModelPickerOption[] = [
      { ...option("a-1", "anthropic"), favorite: true },
      { ...option("o-1", "openai"), favorite: true },
    ];
    render(<ModelPickerPopover options={options} onSelectModel={vi.fn()} defaultOpen />);
    fireEvent.click(screen.getByRole("tab", { name: "お気に入り" }));
    expect(Array.from(document.querySelectorAll(".nx-mp-provider-badge")).map((el) => el.textContent)).toEqual([
      "anthropic",
      "openai",
    ]);
  });

  it("既定の推論レベルも Default ピルで常に示し、モデル未選択時は代替ラベルと無効理由を出す", () => {
    const { rerender } = render(
      <ModelPickerPopover options={[option("a-1", "anthropic")]} onSelectModel={vi.fn()} fallbackModelLabel="Claude Code（既定）" />,
    );
    const trigger = document.querySelector<HTMLButtonElement>(".nx-model-picker-trigger")!;
    const pill = trigger.querySelector<HTMLElement>(".nx-model-picker-reasoning-pill")!;
    expect(trigger.querySelector(".nx-model-picker-label")?.textContent).toBe("Claude Code（既定）");
    expect(pill.textContent).toBe("Default");
    expect(pill.classList.contains("is-default")).toBe(true);
    expect(pill.dataset.reasoning).toBe("default");
    expect(trigger.title).toBe("Claude Code（既定） · 思考レベル: Default");

    rerender(
      <ModelPickerPopover
        options={[option("a-1", "anthropic")]}
        selectedModelId="a-1"
        selectedReasoning="extra"
        onSelectModel={vi.fn()}
        disabled
        disabledTitle="実行中はモデルを変更できません"
      />,
    );
    expect(pill.textContent).toBe("Extra");
    expect(pill.classList.contains("is-default")).toBe(false);
    expect(trigger.title).toBe("実行中はモデルを変更できません");
  });

  it("モデル未選択で代替ラベルもなければ汎用ラベルを出す", () => {
    render(<ModelPickerPopover options={[]} onSelectModel={vi.fn()} />);
    expect(document.querySelector(".nx-model-picker-label")?.textContent).toBe("モデル");
  });

  it("候補外の既知モデル ID は整形名で表示し、空白のみの ID は代替ラベルへ戻す", () => {
    const { rerender } = render(
      <ModelPickerPopover
        options={[]}
        selectedModelId="claude-opus-4-6"
        selectedReasoning="medium"
        onSelectModel={vi.fn()}
        disabled
      />,
    );
    const trigger = document.querySelector<HTMLButtonElement>(".nx-model-picker-trigger")!;
    expect(trigger.querySelector(".nx-model-picker-label")?.textContent).toBe("Claude Opus 4.6");
    expect(trigger.title).toBe("Claude Opus 4.6 · 思考レベル: Medium");

    rerender(
      <ModelPickerPopover
        options={[]}
        selectedModelId="   "
        fallbackModelLabel="Claude Code（既定）"
        onSelectModel={vi.fn()}
      />,
    );
    expect(trigger.querySelector(".nx-model-picker-label")?.textContent).toBe("Claude Code（既定）");
  });

  it("既定の推論レベルが判明していればピルと Default 項目に具体レベルを示し、既定スタイルは保つ", () => {
    const onSelectReasoning = vi.fn();
    render(
      <ModelPickerPopover
        options={[option("claude-opus-5-5", "claude-cli")]}
        onSelectModel={vi.fn()}
        onSelectReasoning={onSelectReasoning}
        fallbackModelLabel="Claude Opus 5.5"
        defaultReasoningLabel="Medium"
      />,
    );
    const trigger = document.querySelector<HTMLButtonElement>(".nx-model-picker-trigger")!;
    const pill = trigger.querySelector<HTMLElement>(".nx-model-picker-reasoning-pill")!;
    expect(trigger.querySelector(".nx-model-picker-label")?.textContent).toBe("Claude Opus 5.5");
    expect(pill.textContent).toBe("Medium");
    expect(pill.classList.contains("is-default")).toBe(true);
    expect(pill.dataset.reasoning).toBe("default");
    expect(trigger.title).toBe("Claude Opus 5.5 · 思考レベル: Medium");

    fireEvent.click(trigger);
    const radios = screen.getAllByRole("radio");
    expect(radios[0].querySelector(".nx-mp-reasoning-label")?.textContent).toBe("Default (Medium)");
    expect(radios[0].getAttribute("aria-checked")).toBe("true");
    expect(radios[2].querySelector(".nx-mp-reasoning-label")?.textContent).toBe("Medium");
    fireEvent.click(radios[0]);
    expect(onSelectReasoning).toHaveBeenCalledWith("default");
  });
});

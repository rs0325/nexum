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
});

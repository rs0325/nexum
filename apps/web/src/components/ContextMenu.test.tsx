import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ContextMenu, type ContextMenuItem } from "./ContextMenu";
import { ModelIcon, resolveModelBrand } from "./ModelIcon";

afterEach(() => {
  cleanup();
});

describe("ContextMenu", () => {
  it("ビューポート端を超えない座標へクランプして表示する", () => {
    Object.defineProperty(window, "innerWidth", { value: 400, configurable: true });
    Object.defineProperty(window, "innerHeight", { value: 300, configurable: true });

    const items: ContextMenuItem[] = [
      { id: "open", label: "開く", onSelect: vi.fn() },
      { type: "separator" },
      { id: "delete", label: "削除", danger: true, onSelect: vi.fn() },
    ];

    render(<ContextMenu open x={390} y={290} items={items} onClose={vi.fn()} />);

    const menu = screen.getByRole("menu");
    const left = Number.parseFloat(menu.style.left);
    const top = Number.parseFloat(menu.style.top);
    expect(left).toBeLessThanOrEqual(400 - 8);
    expect(top).toBeLessThanOrEqual(300 - 8);
    expect(left).toBeGreaterThanOrEqual(8);
    expect(top).toBeGreaterThanOrEqual(8);
  });

  it("キーボードの ArrowDown / ArrowUp / Enter / Esc で操作でき、ネスト項目と danger 属性を扱う", () => {
    const onRename = vi.fn();
    const onMoveToAlpha = vi.fn();
    const onDelete = vi.fn();
    const onClose = vi.fn();

    const items: ContextMenuItem[] = [
      { id: "rename", label: "リネーム", icon: "edit", onSelect: onRename },
      {
        id: "move",
        label: "プロジェクトへ移動",
        icon: "project",
        children: [{ id: "proj-a", label: "Alpha", onSelect: onMoveToAlpha }],
      },
      { type: "separator" },
      { id: "disabled", label: "無効項目", disabled: true, onSelect: vi.fn() },
      { id: "delete", label: "削除", icon: "trash", danger: true, onSelect: onDelete },
    ];

    render(<ContextMenu open x={20} y={20} items={items} onClose={onClose} />);

    const menu = screen.getByRole("menu");
    // 初期フォーカスは先頭項目 (rename) -> ArrowDown で move へ
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    // Enter でネスト展開
    fireEvent.keyDown(menu, { key: "Enter" });
    expect(screen.getByRole("menuitem", { name: "Alpha" })).toBeTruthy();

    // ArrowDown で Alpha へ移動し Enter で実行
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.keyDown(menu, { key: "Enter" });
    expect(onMoveToAlpha).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);

    const deleteItem = screen.getByRole("menuitem", { name: "削除" });
    expect(deleteItem.getAttribute("data-danger")).toBe("true");
  });

  it("Escape キーおよび外側クリックで閉じる", () => {
    const onClose = vi.fn();
    render(
      <ContextMenu
        open
        x={24}
        y={24}
        items={[{ id: "copy", label: "コピー", onSelect: vi.fn() }]}
        onClose={onClose}
      />,
    );

    const menu = screen.getByRole("menu");
    fireEvent.keyDown(menu, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.mouseDown(document.body);
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("returnFocusTo は Escape 時のみフォーカス復帰し、外側クリック・スクロール・リサイズ時は呼ばない", () => {
    const onClose = vi.fn();
    const trigger = document.createElement("button");
    document.body.appendChild(trigger);
    const focusSpy = vi.spyOn(trigger, "focus");

    render(
      <ContextMenu
        open
        x={20}
        y={20}
        items={[{ id: "open", label: "開く", onSelect: vi.fn() }]}
        onClose={onClose}
        returnFocusTo={trigger}
      />,
    );

    fireEvent.mouseDown(document.body);
    fireEvent.scroll(window);
    fireEvent.resize(window);
    expect(onClose).toHaveBeenCalledTimes(3);
    expect(focusSpy).not.toHaveBeenCalled();

    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(4);
    expect(focusSpy).toHaveBeenCalledTimes(1);

    trigger.remove();
  });

  it("open 中は document 経由の Escape / Tab でもメニューを閉じる", () => {
    const onClose = vi.fn();
    render(
      <ContextMenu
        open
        x={20}
        y={20}
        items={[{ id: "copy", label: "コピー", onSelect: vi.fn() }]}
        onClose={onClose}
      />,
    );

    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.keyDown(document, { key: "Tab" });
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("items や座標が変化すると expandedIds をリセットし activeId と先頭フォーカスを最新へ同期する", () => {
    const onClose = vi.fn();
    const firstItems: ContextMenuItem[] = [
      {
        id: "move",
        label: "移動",
        children: [{ id: "proj-a", label: "Alpha", onSelect: vi.fn() }],
      },
      { id: "delete", label: "削除", onSelect: vi.fn() },
    ];
    const secondItems: ContextMenuItem[] = [
      { id: "rename", label: "リネーム", onSelect: vi.fn() },
      { id: "duplicate", label: "複製", onSelect: vi.fn() },
    ];

    const { rerender } = render(
      <ContextMenu open x={10} y={10} items={firstItems} onClose={onClose} />,
    );
    const menu = screen.getByRole("menu");
    fireEvent.keyDown(menu, { key: "ArrowRight" });
    expect(screen.getByRole("menuitem", { name: "Alpha" })).toBeTruthy();

    rerender(<ContextMenu open x={40} y={40} items={secondItems} onClose={onClose} />);
    expect(screen.queryByRole("menuitem", { name: "Alpha" })).toBeNull();
    const renameItem = screen.getByRole("menuitem", { name: "リネーム" });
    expect(renameItem.getAttribute("data-active")).toBe("true");
    expect(document.activeElement).toBe(renameItem);
  });

  it("サブメニュー項目で ArrowRight 展開と ArrowLeft 折り畳みができる", () => {
    const onClose = vi.fn();
    const items: ContextMenuItem[] = [
      {
        id: "move",
        label: "移動",
        children: [{ id: "proj-a", label: "Alpha", onSelect: vi.fn() }],
      },
    ];

    render(<ContextMenu open x={16} y={16} items={items} onClose={onClose} />);
    const menu = screen.getByRole("menu");
    const moveItem = screen.getByRole("menuitem", { name: "移動" });

    // ArrowRight で展開
    fireEvent.keyDown(menu, { key: "ArrowRight" });
    expect(screen.getByRole("menuitem", { name: "Alpha" })).toBeTruthy();

    // 子項目へ移動してから ArrowLeft で折り畳み＋親へフォーカス復帰
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.keyDown(menu, { key: "ArrowLeft" });
    expect(screen.queryByRole("menuitem", { name: "Alpha" })).toBeNull();
    expect(document.activeElement).toBe(moveItem);

    // 親項目上で ArrowRight -> ArrowLeft でも展開・折り畳みできる
    fireEvent.keyDown(menu, { key: "ArrowRight" });
    expect(screen.getByRole("menuitem", { name: "Alpha" })).toBeTruthy();
    fireEvent.keyDown(menu, { key: "ArrowLeft" });
    expect(screen.queryByRole("menuitem", { name: "Alpha" })).toBeNull();
  });
});

describe("ModelIcon & resolveModelBrand", () => {
  it("モデル名・ドライバー・プロバイダから全ブランドを正しく判別して SVG を描画する", () => {
    expect(resolveModelBrand({ model: "claude-sonnet-4-6" })).toBe("anthropic");
    expect(resolveModelBrand({ driverId: "acp:codex" })).toBe("openai");
    expect(resolveModelBrand({ model: "gemini-2.5-pro" })).toBe("google");
    expect(resolveModelBrand({ driverId: "opencode" })).toBe("opencode");
    expect(resolveModelBrand({ provider: "ollama", model: "qwen3" })).toBe("ollama");
    expect(resolveModelBrand({ provider: "bedrock" })).toBe("bedrock");
    expect(resolveModelBrand({ provider: "aws", model: "claude-3-5-sonnet" })).toBe("bedrock");
    expect(resolveModelBrand({ provider: "openrouter" })).toBe("openrouter");
    expect(resolveModelBrand({ model: "openrouter/anthropic/claude-sonnet-4.5" })).toBe(
      "openrouter",
    );
    expect(resolveModelBrand({ model: "claws-local-v1" })).toBe("generic");
    expect(resolveModelBrand({ model: "raws-coder" })).toBe("generic");
    expect(resolveModelBrand({ model: "custom-local" })).toBe("generic");

    const { container } = render(<ModelIcon model="claude-sonnet-4-6" size={18} />);
    const icon = container.querySelector("[data-model-brand]");
    expect(icon?.getAttribute("data-model-brand")).toBe("anthropic");
    expect(icon?.getAttribute("width")).toBe("18");
  });
});

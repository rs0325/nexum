import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Collapsible } from "./Collapsible";

afterEach(() => {
  cleanup();
});

describe("Collapsible", () => {
  it("開閉状態に応じて data-open・aria-hidden・inert 属性を同期する", () => {
    const { rerender } = render(
      <Collapsible open={false} id="section-1" className="custom-root" innerClassName="custom-inner">
        <button type="button">内部ボタン</button>
      </Collapsible>,
    );

    const root = document.getElementById("section-1") as HTMLDivElement | null;
    expect(root).not.toBeNull();
    expect(root?.className).toContain("nx-collapsible");
    expect(root?.className).toContain("custom-root");
    expect(root?.getAttribute("data-open")).toBe("false");
    expect(root?.getAttribute("aria-hidden")).toBe("true");
    expect(root?.inert).toBe(true);
    expect(root?.hasAttribute("inert")).toBe(true);

    const inner = root?.firstElementChild;
    expect(inner?.className).toContain("nx-collapsible-inner");
    expect(inner?.className).toContain("custom-inner");

    rerender(
      <Collapsible open id="section-1" className="custom-root" innerClassName="custom-inner">
        <button type="button">内部ボタン</button>
      </Collapsible>,
    );

    expect(root?.getAttribute("data-open")).toBe("true");
    expect(root?.getAttribute("aria-hidden")).toBe("false");
    expect(root?.inert).toBe(false);
    expect(root?.hasAttribute("inert")).toBe(false);
    expect(screen.getByRole("button", { name: "内部ボタン" })).toBeTruthy();

    rerender(
      <Collapsible open={false} id="section-1">
        <button type="button">内部ボタン</button>
      </Collapsible>,
    );

    expect(root?.getAttribute("data-open")).toBe("false");
    expect(root?.getAttribute("aria-hidden")).toBe("true");
    expect(root?.inert).toBe(true);
    expect(root?.hasAttribute("inert")).toBe(true);
  });

  it("lazy 指定時は初回展開まで子要素をマウントせず、外枠属性を維持し、一度開いた後は閉じても DOM を保持する", () => {
    const { rerender } = render(
      <Collapsible open={false} lazy id="lazy-section" innerClassName="lazy-inner">
        <button type="button">遅延ボタン</button>
      </Collapsible>,
    );

    const root = document.getElementById("lazy-section") as HTMLDivElement | null;
    expect(root).not.toBeNull();
    expect(root?.getAttribute("data-open")).toBe("false");
    expect(root?.getAttribute("aria-hidden")).toBe("true");
    expect(root?.inert).toBe(true);
    expect(root?.firstElementChild?.className).toContain("lazy-inner");
    expect(screen.queryByRole("button", { name: "遅延ボタン" })).toBeNull();

    rerender(
      <Collapsible open lazy id="lazy-section" innerClassName="lazy-inner">
        <button type="button">遅延ボタン</button>
      </Collapsible>,
    );

    expect(root?.getAttribute("data-open")).toBe("true");
    expect(root?.getAttribute("aria-hidden")).toBe("false");
    expect(root?.inert).toBe(false);
    expect(screen.getByRole("button", { name: "遅延ボタン" })).toBeTruthy();

    rerender(
      <Collapsible open={false} lazy id="lazy-section" innerClassName="lazy-inner">
        <button type="button">遅延ボタン</button>
      </Collapsible>,
    );

    expect(root?.getAttribute("data-open")).toBe("false");
    expect(root?.getAttribute("aria-hidden")).toBe("true");
    expect(root?.inert).toBe(true);
    expect(screen.getByRole("button", { name: "遅延ボタン", hidden: true })).toBeTruthy();
  });

  it("lazy 指定でも初期 open={true} の場合は初回から子要素をマウントする", () => {
    render(
      <Collapsible open lazy id="lazy-open-section">
        <button type="button">初期展開ボタン</button>
      </Collapsible>,
    );

    expect(screen.getByRole("button", { name: "初期展開ボタン" })).toBeTruthy();
  });
});

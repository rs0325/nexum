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
});

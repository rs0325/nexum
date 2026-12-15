import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Icon, type IconName, ModelIcon, resolveModelBrand } from "./icons";

afterEach(cleanup);

describe("Icon", () => {
  it("設定アイコンは外周で連結した 8 枚歯の閉じた輪郭と中央の円穴で構成される", () => {
    const { container } = render(<Icon name="settings" />);
    const d = container.querySelector("path")?.getAttribute("d") ?? "";
    const [outline, hole] = d.split(/(?=M)/);
    expect(outline.endsWith("Z")).toBe(true);
    expect(hole).toBe("M15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z");
    expect(d).not.toMatch(/M12 3v3/);
  });

  it.each<IconName>([
    "sliders",
    "barChart",
    "splitHorizontal",
    "splitVertical",
    "globe",
    "externalLink",
    "folderOpen",
    "download",
    "wrapText",
    "keyboard",
    "code",
  ])("追加アイコン %s を描画できる", (name) => {
    const { container } = render(<Icon name={name} />);
    expect(container.querySelector("path")?.getAttribute("d")).toMatch(/^M/);
  });
});

describe("resolveModelBrand", () => {
  it("Antigravity ドライバーはモデル名より優先して識別する", () => {
    expect(resolveModelBrand({ driverId: "acp:agy" })).toBe("antigravity");
    expect(resolveModelBrand({ driverId: "acp:agy", model: "gemini-3-pro" })).toBe("antigravity");
    expect(resolveModelBrand({ driverId: "antigravity" })).toBe("antigravity");
  });

  it("Vertex AI は Gemini、OpenAI 互換・local プロバイダはローカルとして扱う", () => {
    expect(resolveModelBrand({ provider: "vertex" })).toBe("google");
    expect(resolveModelBrand({ driverId: "acp:gemini" })).toBe("google");
    expect(resolveModelBrand({ provider: "openai-compatible", model: "qwen3" })).toBe("local");
    expect(resolveModelBrand({ provider: "local" })).toBe("local");
  });

  it("内蔵ハーネスはベンダー不明時だけハーネスとし、モデルのベンダーを優先する", () => {
    expect(resolveModelBrand({ driverId: "nexum-harness" })).toBe("harness");
    expect(resolveModelBrand({ driverId: "builtin-harness" })).toBe("harness");
    expect(resolveModelBrand({ driverId: "nexum-harness", model: "claude-opus-4-1" })).toBe("anthropic");
    expect(resolveModelBrand({ driverId: "harnessed-agent" })).toBe("generic");
  });
});

describe("ModelIcon", () => {
  it("ブランド名をツールチップで示し、ボタン等のアクセシブル名には混入させない", () => {
    const { container } = render(
      <button type="button">
        <ModelIcon model="claude-sonnet-4-6" />
        モデル
      </button>,
    );
    expect(container.querySelector("svg title")?.textContent).toBe("Claude (Anthropic)");
    expect(screen.getByRole("button", { name: "モデル" })).toBeTruthy();
    expect(container.querySelector('[stroke="#D97757"]')).not.toBeNull();
  });

  it.each([
    [{ driverId: "acp:codex" }, "openai", "#10A37F"],
    [{ driverId: "acp:agy" }, "antigravity", "#38BDF8"],
    [{ model: "gemini-2.5-pro" }, "google", "#4F8CFF"],
    [{ driverId: "opencode" }, "opencode", "#8B5CF6"],
    [{ provider: "ollama" }, "ollama", "#0EA5E9"],
    [{ provider: "bedrock" }, "bedrock", "#F59E0B"],
    [{ provider: "local" }, "local", "#84CC16"],
    [{ driverId: "nexum-harness" }, "harness", "#6366F1"],
  ] as const)("%o は %s のシルエットを %s で描画する", (props, brand, color) => {
    const { container } = render(<ModelIcon {...props} />);
    const svg = container.querySelector("svg");
    expect(svg?.getAttribute("data-model-brand")).toBe(brand);
    expect(svg?.innerHTML).toContain(color);
    expect(svg?.querySelectorAll("path, ellipse").length).toBeGreaterThan(0);
  });

  it("グラデーション ID はインスタンスごとに一意で参照と一致する", () => {
    const { container } = render(
      <>
        <ModelIcon driverId="acp:agy" />
        <ModelIcon driverId="acp:agy" />
      </>,
    );
    const ids = [...container.querySelectorAll("linearGradient")].map((el) => el.id);
    expect(new Set(ids).size).toBe(2);
    const fills = [...container.querySelectorAll("path[fill^='url(']")].map((el) => el.getAttribute("fill"));
    expect(fills).toEqual(ids.map((id) => `url(#${id})`));
  });
});

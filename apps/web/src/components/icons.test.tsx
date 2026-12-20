import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Icon, type IconName } from "./icons";
import { ModelIcon, resolveModelBrand } from "./ModelIcon";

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

  it("Vertex AI は専用ブランド、Gemini ACP は Google、OpenAI 互換・local プロバイダはローカルとして扱う", () => {
    expect(resolveModelBrand({ provider: "vertex" })).toBe("vertex");
    expect(resolveModelBrand({ provider: "vertex", model: "gemini-2.5-pro" })).toBe("vertex");
    expect(resolveModelBrand({ driverId: "acp:gemini" })).toBe("google");
    expect(resolveModelBrand({ driverId: "acp:codex" })).toBe("openai");
    expect(resolveModelBrand({ driverId: "claude-cli" })).toBe("anthropic");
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
    const icon = container.querySelector("img")!;
    expect(icon.getAttribute("title")).toBe("Claude (Anthropic)");
    expect(icon.getAttribute("alt")).toBe("");
    expect(icon.getAttribute("aria-hidden")).toBe("true");
    expect(icon.getAttribute("draggable")).toBe("false");
    expect(screen.getByRole("button", { name: "モデル" })).toBeTruthy();
  });

  it.each([
    [{ driverId: "acp:codex" }, "openai", "openai.svg", true],
    [{ driverId: "claude-cli" }, "anthropic", "claude-color.svg", false],
    [{ driverId: "acp:agy" }, "antigravity", "antigravity-color.svg", false],
    [{ driverId: "acp:gemini" }, "google", "gemini-color.svg", false],
    [{ provider: "vertex" }, "vertex", "vertexai-color.svg", false],
    [{ driverId: "acp:opencode" }, "opencode", "opencode.svg", true],
    [{ provider: "ollama" }, "ollama", "ollama.svg", true],
    [{ provider: "bedrock" }, "bedrock", "bedrock-color.svg", false],
    [{ provider: "openrouter" }, "openrouter", "openrouter.svg", true],
  ] as const)("%o は %s の標準ブランド SVG（%s）を枠なしで描画する", (props, brand, file, mono) => {
    const { container } = render(<ModelIcon {...props} size={20} />);
    const icon = container.querySelector("img")!;
    expect(icon.getAttribute("data-model-brand")).toBe(brand);
    expect(icon.getAttribute("src")).toContain(file.replace(".svg", ""));
    expect(icon.getAttribute("width")).toBe("20");
    expect(icon.getAttribute("height")).toBe("20");
    expect(icon.classList.contains("nx-model-icon-mono")).toBe(mono);
    expect(container.querySelector("rect")).toBeNull();
  });

  it.each([
    [{ provider: "local" }, "local"],
    [{ driverId: "nexum-harness" }, "harness"],
    [{ model: "custom-local" }, "generic"],
  ] as const)("%o は %s の枠なしインライン SVG を currentColor で描画する", (props, brand) => {
    const { container } = render(<ModelIcon {...props} />);
    const svg = container.querySelector("svg")!;
    expect(svg.getAttribute("data-model-brand")).toBe(brand);
    expect(svg.getAttribute("aria-hidden")).toBe("true");
    expect(svg.getAttribute("stroke")).toBe("currentColor");
    expect(svg.querySelector("rect")).toBeNull();
    expect(svg.querySelector("path")?.getAttribute("d")).toMatch(/^M/);
  });
});

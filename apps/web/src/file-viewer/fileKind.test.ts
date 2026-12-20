import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { classifyFileKind, type FileKind } from "./fileKind";

const SAMPLES: Record<FileKind, string[]> = {
  directory: ["src/", "src\\"],
  "code-rust": ["main.rs"],
  "code-ts": ["a.ts", "a.tsx", "a.mts", "a.cts"],
  "code-js": ["a.js", "a.jsx", "a.mjs", "a.cjs"],
  "code-py": ["a.py", "a.pyi"],
  "code-style": ["a.css", "a.scss", "a.less"],
  "code-markup": ["a.html", "a.htm", "a.vue", "a.svelte", "a.xml"],
  script: ["a.sh", "a.bash", "a.zsh", "a.ps1", "a.bat", "a.cmd", "Dockerfile", "build/Makefile"],
  config: ["a.json", "a.jsonc", "a.toml", "a.yaml", "a.yml", "a.ini", "a.lock", "a.sql", ".env", ".env.local", "Cargo.toml", "Cargo.lock"],
  doc: ["a.md", "a.mdx", "a.txt", "a.rst", "LICENSE", "NOTICE"],
  image: ["a.png", "a.jpg", "a.jpeg", "a.gif", "a.webp", "a.svg", "a.ico", "a.bmp", "a.avif"],
};

describe("classifyFileKind", () => {
  it.each(Object.entries(SAMPLES))("%s に属する名前を分類する", (kind, names) => {
    for (const name of names) expect(classifyFileKind(name), name).toBe(kind);
  });

  it("行アンカー・クエリ・区切り文字・大小文字の違いを吸収する", () => {
    expect(classifyFileKind("src/main.rs#L12-L20")).toBe("code-rust");
    expect(classifyFileKind("file:///C:/repo/src/App.tsx")).toBe("code-ts");
    expect(classifyFileKind("file:///C:/repo/src/App.tsx#L3C1-L4C2")).toBe("code-ts");
    expect(classifyFileKind("assets/logo.svg?v=1/2#L3")).toBe("image");
    expect(classifyFileKind("C:\\repo\\README.MD")).toBe("doc");
    expect(classifyFileKind("src/#L10")).toBe("directory");
  });

  it("isDir を拡張子より優先し、未知の拡張子は分類しない", () => {
    expect(classifyFileKind("packages/foo.ts", { isDir: true })).toBe("directory");
    for (const name of ["a.zip", "src.rs/binary", "src", "rs", ""]) {
      expect(classifyFileKind(name), name).toBeUndefined();
    }
  });
});

type Rgb = [number, number, number];

function parseHexRgb(hex: string): Rgb {
  const clean = hex.startsWith("#") ? hex.slice(1) : hex;
  return [0, 2, 4].map((offset) => parseInt(clean.slice(offset, offset + 2), 16)) as Rgb;
}

// フォーク境界 #1（branding/theme.css）の差し替えに依存しないよう、Nexum 標準テーマの基準色を定数で持つ。
const STANDARD_THEME_TOKENS: Record<
  "dark" | "light",
  {
    bg: Rgb;
    surface: Rgb;
    elevated: Rgb;
    hover: Rgb;
    selected: Rgb;
    accent: Rgb;
  }
> = {
  dark: {
    bg: parseHexRgb("#09090b"),
    surface: parseHexRgb("#111113"),
    elevated: parseHexRgb("#18181b"),
    hover: parseHexRgb("#222226"),
    selected: parseHexRgb("#27272a"),
    accent: parseHexRgb("#fafafa"),
  },
  light: {
    bg: parseHexRgb("#f4f4f5"),
    surface: parseHexRgb("#ffffff"),
    elevated: parseHexRgb("#fafafa"),
    hover: parseHexRgb("#e4e4e7"),
    selected: parseHexRgb("#e4e4e7"),
    accent: parseHexRgb("#18181b"),
  },
};

/** `[data-theme="light"]` を境にダーク・ライトそれぞれの 16 進カラートークンを読む。 */
function readTokens(path: string): Record<"dark" | "light", Record<string, Rgb>> {
  const [dark, light] = readFileSync(path, "utf8")
    .split('[data-theme="light"] {')
    .map((css) =>
      Object.fromEntries(
        [...css.matchAll(/(--[\w-]+):\s*#([0-9a-f]{6});/gi)].map(([, name, hex]): [string, Rgb] => [
          name,
          parseHexRgb(hex),
        ]),
      ),
    );
  return { dark, light };
}

function luminance(rgb: Rgb): number {
  const [r, g, b] = rgb.map((value) => {
    const channel = value / 255;
    return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(a: Rgb, b: Rgb): number {
  const [high, low] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (high + 0.05) / (low + 0.05);
}

describe("file-kind.css", () => {
  const colors = readTokens("src/file-viewer/file-kind.css");

  it.each(["dark", "light"] as const)("%s テーマの全種別が各背景で 4.5:1 以上のコントラストを保つ", (mode) => {
    const tokens = STANDARD_THEME_TOKENS[mode];
    const backgrounds: Record<string, Rgb> = {
      bg: tokens.bg,
      surface: tokens.surface,
      elevated: tokens.elevated,
      hover: tokens.hover,
      selected: tokens.selected,
      // `.nx-autocomplete-item.is-active` の背景（accent 16% を surface に重ねた色）。
      autocompleteActive: tokens.surface.map((value, i) => value * 0.84 + tokens.accent[i] * 0.16) as Rgb,
    };
    for (const kind of Object.keys(SAMPLES)) {
      for (const [name, background] of Object.entries(backgrounds)) {
        expect(contrast(colors[mode][`--nx-file-${kind}`], background), `${kind} / ${name}`).toBeGreaterThanOrEqual(4.5);
      }
    }
  });
});

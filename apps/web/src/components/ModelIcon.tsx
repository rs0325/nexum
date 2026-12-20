import antigravityIcon from "@lobehub/icons-static-svg/icons/antigravity-color.svg?no-inline";
import bedrockIcon from "@lobehub/icons-static-svg/icons/bedrock-color.svg?no-inline";
import claudeIcon from "@lobehub/icons-static-svg/icons/claude-color.svg?no-inline";
import geminiIcon from "@lobehub/icons-static-svg/icons/gemini-color.svg?no-inline";
import ollamaIcon from "@lobehub/icons-static-svg/icons/ollama.svg?no-inline";
import openaiIcon from "@lobehub/icons-static-svg/icons/openai.svg?no-inline";
import opencodeIcon from "@lobehub/icons-static-svg/icons/opencode.svg?no-inline";
import openrouterIcon from "@lobehub/icons-static-svg/icons/openrouter.svg?no-inline";
import vertexIcon from "@lobehub/icons-static-svg/icons/vertexai-color.svg?no-inline";

export type ModelBrand =
  | "anthropic"
  | "antigravity"
  | "openai"
  | "google"
  | "vertex"
  | "opencode"
  | "ollama"
  | "bedrock"
  | "openrouter"
  | "local"
  | "harness"
  | "generic";

export interface ModelIconProps {
  model?: string | null;
  driverId?: string | null;
  provider?: string | null;
  size?: number;
  className?: string;
}

/**
 * モデル名・ドライバー ID・プロバイダ ID から対応するブランド識別子を判定する。
 * エージェント単位のドライバー（OpenCode / Antigravity）はモデル名より優先し、
 * 内蔵ハーネスはベンダーを判別できない場合だけ採用する。Codex は OpenAI として扱う。
 */
export function resolveModelBrand(input: {
  model?: string | null;
  driverId?: string | null;
  provider?: string | null;
}): ModelBrand {
  const combined = [input.provider, input.model, input.driverId]
    .filter((v): v is string => typeof v === "string" && v.trim().length > 0)
    .join(" ")
    .toLowerCase();
  const provider = input.provider?.trim().toLowerCase();

  if (combined.includes("openrouter")) return "openrouter";
  if (combined.includes("bedrock") || /\baws\b/.test(combined)) return "bedrock";
  if (combined.includes("ollama")) return "ollama";
  if (provider === "local" || provider === "openai-compatible") return "local";
  if (combined.includes("opencode")) return "opencode";
  if (combined.includes("antigravity") || /\bagy\b/.test(combined)) return "antigravity";
  if (provider === "vertex" || provider === "vertexai") return "vertex";
  if (
    combined.includes("anthropic") ||
    combined.includes("claude") ||
    combined.includes("sonnet") ||
    combined.includes("opus") ||
    combined.includes("haiku")
  ) {
    return "anthropic";
  }
  if (
    combined.includes("openai") ||
    combined.includes("codex") ||
    combined.includes("gpt") ||
    /\bo[134](?:-|\b)/.test(combined)
  ) {
    return "openai";
  }
  if (combined.includes("vertex")) return "vertex";
  if (combined.includes("google") || combined.includes("gemini")) return "google";
  if (/(?:^|[-:])harness$/.test(input.driverId?.trim().toLowerCase() ?? "")) return "harness";
  return "generic";
}

const MODEL_BRAND_LABELS: Record<ModelBrand, string> = {
  anthropic: "Claude (Anthropic)",
  antigravity: "Antigravity",
  openai: "OpenAI / Codex",
  google: "Gemini (Google)",
  vertex: "Vertex AI (Google Cloud)",
  opencode: "OpenCode",
  ollama: "Ollama",
  bedrock: "Amazon Bedrock",
  openrouter: "OpenRouter",
  local: "Local",
  harness: "Harness",
  generic: "AI",
};

// ブランド SVG は個別ファイルとして配信し、初期 JS へ data URI で埋め込まない。
const BRAND_ICON_SOURCES: Partial<Record<ModelBrand, { src: string; mono: boolean }>> = {
  openai: { src: openaiIcon, mono: true },
  anthropic: { src: claudeIcon, mono: false },
  antigravity: { src: antigravityIcon, mono: false },
  google: { src: geminiIcon, mono: false },
  vertex: { src: vertexIcon, mono: false },
  opencode: { src: opencodeIcon, mono: true },
  ollama: { src: ollamaIcon, mono: true },
  bedrock: { src: bedrockIcon, mono: false },
  openrouter: { src: openrouterIcon, mono: true },
};

const FALLBACK_GLYPHS: Record<"local" | "harness" | "generic", string> = {
  local: "M8 8h8v8H8zM10.5 5v3M13.5 5v3M10.5 16v3M13.5 16v3M5 10.5h3M5 13.5h3M16 10.5h3M16 13.5h3",
  harness: "M12 4.5 19 8.5v7L12 19.5 5 15.5v-7ZM12 4.5V12l7 3.5M12 12l-7 3.5",
  generic: "M12 3.5 13.9 10.1 20.5 12 13.9 13.9 12 20.5 10.1 13.9 3.5 12 10.1 10.1Z",
};

/**
 * 純 MIT の標準ブランド SVG（`@lobehub/icons-static-svg`）によるモデル・プロバイダアイコン。
 * ホバー時はブランド名をツールチップ表示し、支援技術には隣接するラベルで伝えるため装飾として扱う。
 * モノクロ SVG は `nx-model-icon-mono` でテーマに合わせて明暗を反転する。
 */
export function ModelIcon({ model, driverId, provider, size = 16, className }: ModelIconProps) {
  const brand = resolveModelBrand({ model, driverId, provider });
  const label = MODEL_BRAND_LABELS[brand];
  const source = BRAND_ICON_SOURCES[brand];
  const classes = ["nx-model-icon", source?.mono && "nx-model-icon-mono", className].filter(Boolean).join(" ");

  if (!source) {
    const glyph = FALLBACK_GLYPHS[brand as keyof typeof FALLBACK_GLYPHS];
    return (
      <svg
        width={size}
        height={size}
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
        data-model-brand={brand}
        className={classes}
      >
        <title>{label}</title>
        <path d={glyph} />
      </svg>
    );
  }

  return (
    <img
      src={source.src}
      width={size}
      height={size}
      alt=""
      aria-hidden="true"
      data-model-brand={brand}
      title={label}
      draggable={false}
      className={classes}
    />
  );
}

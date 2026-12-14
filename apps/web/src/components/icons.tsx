const PATHS = {
  plus: "M12 5v14M5 12h14",
  trash: "M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3",
  terminal: "M4 5h16v14H4zM8 10l3 2-3 2M13 15h3",
  search: "M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14ZM20 20l-4-4",
  sidebar: "M4 5h16v14H4zM9 5v14",
  sidebarRight: "M4 5h16v14H4zM15 5v14",
  stop: "M7 7h10v10H7z",
  send: "M5 12h13M13 6l6 6-6 6",
  x: "M6 6l12 12M18 6 6 18",
  refresh: "M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7",
  branch: "M7 4v12M7 16a2 2 0 1 0 0 4 2 2 0 0 0 0-4ZM17 8a2 2 0 1 0 0-4 2 2 0 0 0 0 4ZM17 8c0 5-10 3-10 8",
  chat: "M5 5h14v10H9l-4 4z",
  server: "M4 4h16v6H4zM4 14h16v6H4zM8 7h.01M8 17h.01",
  folder: "M3 6h6l2 2h10v11H3z",
  file: "M6 3h8l4 4v14H6zM14 3v4h4",
  database: "M4 6c0-3 16-3 16 0v12c0 3-16 3-16 0zM4 6c0 3 16 3 16 0M4 12c0 3 16 3 16 0",
  inbox: "M4 13h4l2 3h4l2-3h4M4 13l2-8h12l2 8v6H4z",
  menu: "M4 7h16M4 12h16M4 17h16",
  remote: "M8 3h8v18H8zM11 18h2",
  import: "M12 4v11M7 10l5 5 5-5M5 20h14",
  info: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM12 11v5M12 8h.01",
  activity: "M3 12h4l3-8 4 16 3-8h4",
  update: "M12 3v10M8 9l4 4 4-4M4 14v6h16v-6",
  book: "M5 4h10a3 3 0 0 1 3 3v13H8a3 3 0 0 1-3-3zM5 17a3 3 0 0 1 3-3h10M9 8h5",
  settings:
    "M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6ZM12 3v3M12 18v3M3 12h3M18 12h3M5.6 5.6l2.1 2.1M16.3 16.3l2.1 2.1M5.6 18.4l2.1-2.1M16.3 7.7l2.1-2.1",
  project: "M12 3 3 8l9 5 9-5-9-5ZM3 13l9 5 9-5M3 18l9 5 9-5",
  mic: "M12 3a3 3 0 0 0-3 3v5a3 3 0 0 0 6 0V6a3 3 0 0 0-3-3ZM5 11a7 7 0 0 0 14 0M12 18v3M9 21h6",
  micOff: "M12 3a3 3 0 0 0-3 3v3M15 11V6a3 3 0 0 0-3-3M5 11a7 7 0 0 0 11.3 5.5M12 18v3M9 21h6M3 3l18 18",
  paperclip: "M21 11.5l-8.8 8.8a5 5 0 0 1-7.1-7.1l9.2-9.2a3.5 3.5 0 0 1 5 5l-9.2 9.2a2 2 0 0 1-2.8-2.8l8.1-8.1",
  copy: "M9 9h10v10H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1",
  edit: "M4 20h4l10.5-10.5a2.1 2.1 0 0 0-3-3L5 17v3zM13.5 7.5l3 3",
  check: "M5 13l4 4L19 7",
  checkCircle: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM8.5 12.5l2.5 2.5 5-5",
  volume: "M5 9v6h4l5 4V5L9 9H5ZM17.5 8.5a5 5 0 0 1 0 7M20 6a8.5 8.5 0 0 1 0 12",
  volumeOff: "M5 9v6h4l5 4V5L9 9H5ZM17 9l5 6M22 9l-5 6",
  github:
    "M9 19c-4 1.3-4-2-5.5-2.5M15 21v-3.5a3 3 0 0 0-.9-2.3c3-.3 6.2-1.5 6.2-6.6a5.1 5.1 0 0 0-1.4-3.6 4.8 4.8 0 0 0-.1-3.5s-1.1-.4-3.6 1.3a12.4 12.4 0 0 0-6.4 0C6.3 1.1 5.2 1.5 5.2 1.5a4.8 4.8 0 0 0-.1 3.5 5.1 5.1 0 0 0-1.4 3.6c0 5.1 3.2 6.3 6.2 6.6a3 3 0 0 0-.9 2.3V21",
  gauge: "M4 17a8 8 0 1 1 16 0M12 17l4-5M12 9v1M7 12l.8.6M17 12l-.8.6",
  winMinimize: "M5 12h14",
  winMaximize: "M5 5h14v14H5z",
  winRestore: "M7 9h10v10H7zM9 9V6h9v9h-3",
  winClose: "M6 6l12 12M18 6 6 18",
  dotsGrid:
    "M6 6h.01M12 6h.01M18 6h.01M6 12h.01M12 12h.01M18 12h.01M6 18h.01M12 18h.01M18 18h.01",
  moreHorizontal: "M6 12h.01M12 12h.01M18 12h.01",
  chevronRight: "M9 6l6 6-6 6",
  chevronDown: "M6 9l6 6 6-6",
  chevronUp: "M6 15l6-6 6 6",
  grip: "M9 6h.01M15 6h.01M9 12h.01M15 12h.01M9 18h.01M15 18h.01",
  zap: "M13 2 4 14h7l-1 8 9-12h-7l1-8z",
  image: "M4 5h16v14H4zM8.5 10a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM20 16l-5-5-4 4-2-2-5 5",
  eye: "M2 12s3.8-6 10-6 10 6 10 6-3.8 6-10 6-10-6-10-6ZM12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6Z",
  code: "M8 7l-5 5 5 5M16 7l5 5-5 5M14 4l-4 16",
} as const;

export type IconName = keyof typeof PATHS;

export function Icon({ name }: { name: IconName }) {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <path d={PATHS[name]} />
    </svg>
  );
}

export type ModelBrand =
  | "anthropic"
  | "openai"
  | "google"
  | "opencode"
  | "ollama"
  | "bedrock"
  | "openrouter"
  | "generic";

export interface ModelIconProps {
  model?: string | null;
  driverId?: string | null;
  provider?: string | null;
  size?: number;
  className?: string;
}

/** モデル名・ドライバー ID・プロバイダ ID から対応するブランド識別子を判定する。 */
export function resolveModelBrand(input: {
  model?: string | null;
  driverId?: string | null;
  provider?: string | null;
}): ModelBrand {
  const combined = [input.provider, input.model, input.driverId]
    .filter((v): v is string => typeof v === "string" && v.trim().length > 0)
    .join(" ")
    .toLowerCase();

  if (combined.includes("openrouter")) return "openrouter";
  if (combined.includes("bedrock") || /\baws\b/.test(combined)) return "bedrock";
  if (combined.includes("ollama")) return "ollama";
  if (combined.includes("opencode")) return "opencode";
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
  if (
    combined.includes("google") ||
    combined.includes("gemini") ||
    combined.includes("antigravity")
  ) {
    return "google";
  }
  return "generic";
}

const MODEL_BRAND_COLORS: Record<ModelBrand, string> = {
  anthropic: "#D97757",
  openai: "#10A37F",
  google: "#4285F4",
  opencode: "#8B5CF6",
  ollama: "#0EA5E9",
  bedrock: "#F59E0B",
  openrouter: "#EC4899",
  generic: "#64748B",
};

/** 純 MIT 自作のインライン SVG モデル・プロバイダアイコン。 */
export function ModelIcon({
  model,
  driverId,
  provider,
  size = 16,
  className,
}: ModelIconProps) {
  const brand = resolveModelBrand({ model, driverId, provider });
  const color = MODEL_BRAND_COLORS[brand];

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
      data-model-brand={brand}
      className={className}
      style={{ flexShrink: 0, display: "inline-block", verticalAlign: "middle" }}
    >
      <rect x="2" y="2" width="20" height="20" rx="6" fill={color} fillOpacity="0.16" />
      <rect x="2.75" y="2.75" width="18.5" height="18.5" rx="5.25" stroke={color} strokeWidth="1.5" />
      {brand === "anthropic" && (
        <path
          d="M12 6.5 17 17.5h-2.3l-1.1-2.6h-3.2l-1.1 2.6H7L12 6.5Zm0 4-1.1 2.7h2.2L12 10.5Z"
          fill={color}
        />
      )}
      {brand === "openai" && (
        <path
          d="M12 6.5 16.8 9.2v5.6L12 17.5l-4.8-2.7V9.2L12 6.5Z"
          stroke={color}
          strokeWidth="1.8"
          strokeLinejoin="round"
        />
      )}
      {brand === "google" && (
        <path
          d="M12 6.2 13.7 10.3 17.8 12 13.7 13.7 12 17.8 10.3 13.7 6.2 12 10.3 10.3 12 6.2Z"
          fill={color}
        />
      )}
      {brand === "opencode" && (
        <path
          d="M9.5 8.5 6.5 12l3 3.5M14.5 8.5l3 3.5-3 3.5"
          stroke={color}
          strokeWidth="1.9"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      )}
      {brand === "ollama" && (
        <path
          d="M8.5 16.5v-4.2a3.5 3.5 0 0 1 7 0v4.2M9.5 9.2 8.5 6.8M14.5 9.2l1-2.4M10.5 13h.01M13.5 13h.01"
          stroke={color}
          strokeWidth="1.8"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      )}
      {brand === "bedrock" && (
        <path
          d="M12 6.5 17 9.5v5L12 17.5 7 14.5v-5L12 6.5ZM12 12v5.5M12 12l5-2.5M12 12 7 9.5"
          stroke={color}
          strokeWidth="1.6"
          strokeLinejoin="round"
        />
      )}
      {brand === "openrouter" && (
        <path
          d="M7 12h4.5M11.5 12l4-3.5M11.5 12l4 3.5M16.5 8.5h.01M16.5 15.5h.01"
          stroke={color}
          strokeWidth="1.9"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      )}
      {brand === "generic" && (
        <circle cx="12" cy="12" r="3.5" stroke={color} strokeWidth="1.8" />
      )}
    </svg>
  );
}

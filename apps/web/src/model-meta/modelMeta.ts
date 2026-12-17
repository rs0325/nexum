/**
 * モデル表示名・推論レベル（Effort）・コンテキスト上限トークン数の共通純粋解決モジュール。
 * セッションヘッダ・サイドバー・右ペインサブエージェント・Workflow Canvas・使用量モーダルで一貫利用する。
 */

interface KnownModelSpec {
  /** 正規化済みモデル ID（小文字・プロバイダ接頭辞除去済み）に対する前方/完全一致パターン。 */
  pattern: RegExp;
  displayName: string;
  contextWindowTokens: number;
}

/** 既知モデル ID の末尾に許容するスナップショット日付・`latest`・コンテキスト長サフィックスのみを厳密一致させる。 */
const MODEL_SUFFIX_PATTERN =
  "(?:-(?:\\d{8}|\\d{4}-\\d{2}-\\d{2}|latest|1m|2m)|\\[(?:1m|2m)\\]|\\((?:1m|2m)\\)|:(?:1m|2m))*$";

function exactModel(base: string): RegExp {
  return new RegExp(`^${base}${MODEL_SUFFIX_PATTERN}`);
}

const HAS_1M_TAG = /(?:^|[\s[\-_:(])1m(?:\]|\)|-|\s|$)/i;
const HAS_2M_TAG = /(?:^|[\s[\-_:(])2m(?:\]|\)|-|\s|$)/i;

const KNOWN_MODELS: readonly KnownModelSpec[] = [
  // Anthropic Claude 4.x / 3.x
  { pattern: exactModel("claude-opus-4[.-]6"), displayName: "Claude Opus 4.6", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-sonnet-4[.-]6"), displayName: "Claude Sonnet 4.6", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-opus-4[.-]5"), displayName: "Claude Opus 4.5", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-sonnet-4[.-]5"), displayName: "Claude Sonnet 4.5", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-haiku-4[.-]5"), displayName: "Claude Haiku 4.5", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-opus-4[.-]1"), displayName: "Claude Opus 4.1", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-opus-4"), displayName: "Claude Opus 4", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-sonnet-4"), displayName: "Claude Sonnet 4", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-3[.-]7-sonnet"), displayName: "Claude 3.7 Sonnet", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-3[.-]5-sonnet"), displayName: "Claude 3.5 Sonnet", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-3[.-]5-haiku"), displayName: "Claude 3.5 Haiku", contextWindowTokens: 200_000 },
  { pattern: exactModel("claude-3-opus"), displayName: "Claude 3 Opus", contextWindowTokens: 200_000 },

  // OpenAI GPT-5 / GPT-4 / o-series
  { pattern: exactModel("gpt-5\\.4"), displayName: "GPT-5.4", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5\\.3-codex"), displayName: "GPT-5.3 Codex", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5\\.2"), displayName: "GPT-5.2", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5\\.1-codex"), displayName: "GPT-5.1 Codex", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5\\.1"), displayName: "GPT-5.1", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5-codex"), displayName: "GPT-5 Codex", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5-mini"), displayName: "GPT-5 mini", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5-nano"), displayName: "GPT-5 nano", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-5"), displayName: "GPT-5", contextWindowTokens: 400_000 },
  { pattern: exactModel("gpt-4\\.1-mini"), displayName: "GPT-4.1 mini", contextWindowTokens: 1_047_576 },
  { pattern: exactModel("gpt-4\\.1-nano"), displayName: "GPT-4.1 nano", contextWindowTokens: 1_047_576 },
  { pattern: exactModel("gpt-4\\.1"), displayName: "GPT-4.1", contextWindowTokens: 1_047_576 },
  { pattern: exactModel("gpt-4o-mini"), displayName: "GPT-4o mini", contextWindowTokens: 128_000 },
  { pattern: exactModel("gpt-4o"), displayName: "GPT-4o", contextWindowTokens: 128_000 },
  { pattern: exactModel("o4-mini"), displayName: "o4-mini", contextWindowTokens: 200_000 },
  { pattern: exactModel("o3-pro"), displayName: "o3-pro", contextWindowTokens: 200_000 },
  { pattern: exactModel("o3-mini"), displayName: "o3-mini", contextWindowTokens: 200_000 },
  { pattern: exactModel("o3"), displayName: "o3", contextWindowTokens: 200_000 },
  { pattern: exactModel("o1-pro"), displayName: "o1-pro", contextWindowTokens: 200_000 },
  { pattern: exactModel("o1-mini"), displayName: "o1-mini", contextWindowTokens: 128_000 },
  { pattern: exactModel("o1"), displayName: "o1", contextWindowTokens: 200_000 },

  // Google Gemini
  { pattern: exactModel("gemini-2\\.5-pro"), displayName: "Gemini 2.5 Pro", contextWindowTokens: 1_048_576 },
  { pattern: exactModel("gemini-2\\.5-flash-lite"), displayName: "Gemini 2.5 Flash-Lite", contextWindowTokens: 1_048_576 },
  { pattern: exactModel("gemini-2\\.5-flash"), displayName: "Gemini 2.5 Flash", contextWindowTokens: 1_048_576 },
  { pattern: exactModel("gemini-2\\.0-flash"), displayName: "Gemini 2.0 Flash", contextWindowTokens: 1_048_576 },
  { pattern: exactModel("gemini-1\\.5-pro"), displayName: "Gemini 1.5 Pro", contextWindowTokens: 2_097_152 },
  { pattern: exactModel("gemini-1\\.5-flash"), displayName: "Gemini 1.5 Flash", contextWindowTokens: 1_048_576 },

  // Local / Open-weight presets
  { pattern: exactModel("qwen2\\.5-coder:14b"), displayName: "Qwen 2.5 Coder 14B", contextWindowTokens: 32_768 },
];

const DRIVER_DISPLAY_NAMES: Readonly<Record<string, string>> = {
  "claude-cli": "Claude Code CLI",
  "claude-code": "Claude Code CLI",
  claude: "Claude Code CLI",
  "acp:codex": "Codex (ACP)",
  codex: "Codex",
  "acp:agy": "AGY (ACP)",
  antigravity: "Antigravity",
  "acp:gemini": "Gemini CLI (ACP)",
  gemini: "Gemini CLI",
  "acp:opencode": "OpenCode (ACP)",
  opencode: "OpenCode",
  "nexum-harness": "Nexum Harness",
  mock: "Mock",
};

const EFFORT_LABELS: Readonly<Record<"low" | "medium" | "high" | "extra", string>> = {
  low: "Low",
  medium: "Medium",
  high: "High",
  extra: "Extra",
};

/**
 * 推論レベル（Effort）文字列を UI ピッカー標準値（`"default" | "low" | "medium" | "high" | "extra"`）へ正規化する。
 * 外部ツール由来の `xhigh` / `max` / `ultra` / `ultrathink` / `minimal` 等も統一表現へ写像する。
 */
export function normalizeReasoningLevel(
  effort: string | null | undefined,
): "default" | "low" | "medium" | "high" | "extra" {
  if (!effort) return "default";
  const normalized = effort.trim().toLowerCase();
  switch (normalized) {
    case "low":
    case "minimal":
    case "min":
      return "low";
    case "medium":
    case "med":
    case "normal":
    case "balanced":
      return "medium";
    case "high":
      return "high";
    case "extra":
    case "xhigh":
    case "extra_high":
    case "extra-high":
    case "max":
    case "ultra":
    case "ultrathink":
      return "extra";
    default:
      return "default";
  }
}

/**
 * `provider::model` や OpenRouter/Bedrock 接頭辞（`anthropic/`, `openai/`, `anthropic.` 等）を取り除き、
 * 照合用のベースモデル ID を抽出する。
 */
function extractModelCoreId(rawModel: string): string {
  let core = rawModel.trim();
  const doubleColon = core.indexOf("::");
  if (doubleColon >= 0) {
    core = core.slice(doubleColon + 2).trim();
  }
  const slash = core.lastIndexOf("/");
  if (slash >= 0) {
    core = core.slice(slash + 1).trim();
  }
  // Bedrock 形式: `anthropic.claude-sonnet-4-5-v1:0` や `us.anthropic.claude-...`
  const bedrockPrefix = /^(?:(?:us|eu|ap)\.)?(?:anthropic|amazon|meta|mistral|cohere)\./i;
  if (bedrockPrefix.test(core)) {
    core = core.replace(bedrockPrefix, "");
    core = core.replace(/-v\d+(?::\d+)?$/i, "");
  }
  return core;
}

/**
 * 推論レベル（Effort）文字列を統一表示ラベル（`Low` / `Medium` / `High` / `Extra`）へ整形する。
 * 既定レベル（空・未知値を含む）は `null`、`includeDefault` 指定時は `Default` を返す。
 */
export function formatReasoningEffort(effort: string | null | undefined, includeDefault: true): string;
export function formatReasoningEffort(effort: string | null | undefined, includeDefault?: boolean): string | null;
export function formatReasoningEffort(effort: string | null | undefined, includeDefault = false): string | null {
  const level = normalizeReasoningLevel(effort);
  if (level === "default") return includeDefault ? "Default" : null;
  return EFFORT_LABELS[level];
}

/** ドライバー ID を人間可読な表示名へ整形する。 */
export function formatDriverFallbackName(driverId: string | null | undefined): string {
  if (!driverId) return "";
  const trimmed = driverId.trim();
  if (!trimmed) return "";
  const exact = DRIVER_DISPLAY_NAMES[trimmed.toLowerCase()];
  if (exact) return exact;
  return trimmed;
}

/** モデル ID を人間可読な表示名へ整形する。未知モデルはプロバイダ接頭辞を除いた元 ID を返す。 */
export function formatModelDisplayName(
  model: string | null | undefined,
  driverId?: string | null,
  presetDisplayName?: string | null,
): string {
  const trimmedPreset = presetDisplayName?.trim();
  if (trimmedPreset) {
    return trimmedPreset;
  }

  const trimmedModel = model?.trim();
  if (!trimmedModel) {
    return formatDriverFallbackName(driverId);
  }

  const core = extractModelCoreId(trimmedModel);
  if (!core) {
    return formatDriverFallbackName(driverId);
  }

  const lower = core.toLowerCase();
  for (const spec of KNOWN_MODELS) {
    if (spec.pattern.test(lower)) {
      if (lower.startsWith("claude-") && HAS_1M_TAG.test(lower)) {
        return `${spec.displayName} (1M)`;
      }
      return spec.displayName;
    }
  }

  return core;
}

/**
 * セッションのモデル表示名と推論レベル（Effort）を `Claude Opus 4.6 · High` 形式で整形する。
 * モデル未指定時は `driverId` からフォールバック名を生成する。
 */
export function formatSessionModelEffort(
  model: string | null | undefined,
  effort?: string | null,
  driverId?: string | null,
  presetDisplayName?: string | null,
): string {
  const modelLabel = formatModelDisplayName(model, driverId, presetDisplayName);
  const effortLabel = formatReasoningEffort(effort);
  if (modelLabel && effortLabel) {
    return `${modelLabel} · ${effortLabel}`;
  }
  return modelLabel || effortLabel || "";
}

/**
 * モデル ID（および任意のプロバイダプリセット上限）からコンテキストウィンドウ上限トークン数を解決する。
 * 未知モデルの場合は `null` を返す（偽の上限値やゼロ除算を避ける）。
 */
export function resolveContextWindowTokens(
  model: string | null | undefined,
  driverId?: string | null,
  presetContextWindow?: number | null,
): number | null {
  if (
    typeof presetContextWindow === "number" &&
    Number.isFinite(presetContextWindow) &&
    presetContextWindow >= 1
  ) {
    return Math.floor(presetContextWindow);
  }

  const trimmedModel = model?.trim();
  if (!trimmedModel) {
    // モデル明示がない場合でもドライバー既定ファミリーが確実でない限り未知扱いとする
    void driverId;
    return null;
  }

  const core = extractModelCoreId(trimmedModel).toLowerCase();
  if (!core) return null;

  // 明示的な 1M / 2M コンテキストサフィックス（例: claude-sonnet-4-5[1m], claude-sonnet-4-5(1m), gemini-2.5-pro-2m）
  const has1mTag = HAS_1M_TAG.test(core);
  const has2mTag = HAS_2M_TAG.test(core);

  for (const spec of KNOWN_MODELS) {
    if (spec.pattern.test(core)) {
      if (core.startsWith("claude-") && has1mTag) {
        return 1_000_000;
      }
      if (core.startsWith("gemini-") && has2mTag) {
        return 2_097_152;
      }
      return spec.contextWindowTokens;
    }
  }

  // ファミリー単位の安全フォールバック（主要シリーズの新マイナー版等）
  if (core.startsWith("claude-")) {
    return has1mTag ? 1_000_000 : 200_000;
  }
  if (/^gpt-5(?:\.|-|$)/.test(core)) {
    return 400_000;
  }
  if (/^gpt-4\.1(?:-|$)/.test(core)) {
    return 1_047_576;
  }
  if (/^o[134](?:-|$)/.test(core)) {
    return 200_000;
  }
  if (/^gemini-[23](?:\.|-|$)/.test(core)) {
    return has2mTag ? 2_097_152 : 1_048_576;
  }

  return null;
}

/**
 * コンテキスト使用率（0..100 の整数または小数1桁なし丸め値）を安全に算出する。
 * `limitTokens` が `null` / `0` 以下 / `NaN` / `Infinity`、または `inputTokens` が非有限値の場合は `null` を返す。
 */
export function computeContextUsagePercent(
  inputTokens: number | null | undefined,
  limitTokens: number | null | undefined,
): number | null {
  if (
    typeof inputTokens !== "number" ||
    typeof limitTokens !== "number" ||
    !Number.isFinite(inputTokens) ||
    !Number.isFinite(limitTokens) ||
    limitTokens <= 0
  ) {
    return null;
  }
  if (inputTokens <= 0) {
    return 0;
  }
  const raw = (inputTokens / limitTokens) * 100;
  if (!Number.isFinite(raw)) {
    return null;
  }
  return Math.min(100, Math.max(0, Math.round(raw * 10) / 10));
}

/** トークン数を `84.2k` / `200k` / `1M` のような短い表示へ整形する。 */
export function formatCompactTokenCount(tokens: number): string {
  if (!Number.isFinite(tokens) || tokens <= 0) return "0";
  if (tokens >= 1_000_000) {
    const m = tokens / 1_000_000;
    return `${Number.isInteger(m) ? m : Number(m.toFixed(1))}M`;
  }
  if (tokens >= 1_000) {
    const k = tokens / 1_000;
    return `${k >= 100 || Number.isInteger(k) ? Math.round(k) : Number(k.toFixed(1))}k`;
  }
  return `${Math.round(tokens)}`;
}

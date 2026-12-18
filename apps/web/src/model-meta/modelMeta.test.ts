import type { ProviderConnectionView } from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import {
  computeContextUsagePercent,
  formatCompactTokenCount,
  formatDriverFallbackName,
  formatModelDisplayName,
  formatReasoningEffort,
  formatSessionModelEffort,
  normalizeReasoningLevel,
  resolveContextWindowTokens,
  resolveEffectiveSessionModelEffort,
} from "./modelMeta";

describe("modelMeta", () => {
  describe("formatReasoningEffort", () => {
    it("主要レベルを正規化する", () => {
      expect(formatReasoningEffort("low")).toBe("Low");
      expect(formatReasoningEffort("MEDIUM")).toBe("Medium");
      expect(formatReasoningEffort(" high ")).toBe("High");
      expect(formatReasoningEffort("extra")).toBe("Extra");
      expect(formatReasoningEffort("xhigh")).toBe("Extra");
      expect(formatReasoningEffort("max")).toBe("Extra");
    });

    it("空や未知レベルは null を返す", () => {
      expect(formatReasoningEffort(null)).toBeNull();
      expect(formatReasoningEffort(undefined)).toBeNull();
      expect(formatReasoningEffort("")).toBeNull();
      expect(formatReasoningEffort("   ")).toBeNull();
      expect(formatReasoningEffort("custom")).toBeNull();
    });

    it("includeDefault 指定時は既定レベルを Default と表示する", () => {
      expect(formatReasoningEffort(undefined, true)).toBe("Default");
      expect(formatReasoningEffort("default", true)).toBe("Default");
      expect(formatReasoningEffort("DEFAULT", true)).toBe("Default");
      expect(formatReasoningEffort("   ", true)).toBe("Default");
      expect(formatReasoningEffort("custom", true)).toBe("Default");
      expect(formatReasoningEffort("xhigh", true)).toBe("Extra");
      expect(formatReasoningEffort("high", true)).toBe("High");
    });
  });

  describe("normalizeReasoningLevel", () => {
    it("外部ツール由来のエイリアスをピッカー標準値へ正規化する", () => {
      expect(normalizeReasoningLevel("minimal")).toBe("low");
      expect(normalizeReasoningLevel("min")).toBe("low");
      expect(normalizeReasoningLevel("low")).toBe("low");
      expect(normalizeReasoningLevel("med")).toBe("medium");
      expect(normalizeReasoningLevel("balanced")).toBe("medium");
      expect(normalizeReasoningLevel("normal")).toBe("medium");
      expect(normalizeReasoningLevel("HIGH")).toBe("high");
      expect(normalizeReasoningLevel("xhigh")).toBe("extra");
      expect(normalizeReasoningLevel("extra_high")).toBe("extra");
      expect(normalizeReasoningLevel("extra-high")).toBe("extra");
      expect(normalizeReasoningLevel("max")).toBe("extra");
      expect(normalizeReasoningLevel("ultra")).toBe("extra");
      expect(normalizeReasoningLevel("ultrathink")).toBe("extra");
    });

    it("未指定・既定値・未知値は default を返す", () => {
      expect(normalizeReasoningLevel(null)).toBe("default");
      expect(normalizeReasoningLevel(undefined)).toBe("default");
      expect(normalizeReasoningLevel("")).toBe("default");
      expect(normalizeReasoningLevel("default")).toBe("default");
      expect(normalizeReasoningLevel("auto")).toBe("default");
      expect(normalizeReasoningLevel("none")).toBe("default");
      expect(normalizeReasoningLevel("unknown")).toBe("default");
    });
  });

  describe("formatModelDisplayName / formatSessionModelEffort", () => {
    it("Claude / OpenAI / Gemini の主要モデルと Effort を直感的に整形する", () => {
      expect(formatSessionModelEffort("claude-opus-4-6", "high")).toBe("Claude Opus 4.6 · High");
      expect(formatSessionModelEffort("claude-sonnet-4-5-20250929", "medium")).toBe(
        "Claude Sonnet 4.5 · Medium",
      );
      expect(formatSessionModelEffort("gpt-5.4", "medium")).toBe("GPT-5.4 · Medium");
      expect(formatSessionModelEffort("gemini-2.5-pro", "low")).toBe("Gemini 2.5 Pro · Low");
      expect(formatSessionModelEffort("o3", "extra")).toBe("o3 · Extra");
    });

    it("provider::model・OpenRouter・Bedrock 形式の接頭辞を剥がして整形する", () => {
      expect(formatSessionModelEffort("openai::gpt-4.1-mini", "low")).toBe("GPT-4.1 mini · Low");
      expect(formatSessionModelEffort("openrouter::anthropic/claude-sonnet-4.5", "high")).toBe(
        "Claude Sonnet 4.5 · High",
      );
      expect(
        formatSessionModelEffort("bedrock::anthropic.claude-sonnet-4-5-v1:0", "medium"),
      ).toBe("Claude Sonnet 4.5 · Medium");
      expect(formatModelDisplayName("claude-sonnet-4-5[1m]")).toBe("Claude Sonnet 4.5 (1M)");
      expect(formatModelDisplayName("claude-sonnet-4-5(1m)")).toBe("Claude Sonnet 4.5 (1M)");
      expect(formatModelDisplayName("claude-opus-4-6-1m-20260101")).toBe("Claude Opus 4.6 (1M)");
    });

    it("Effort 未指定時はモデル名のみ、モデル未指定時はドライバー表示名へフォールバックする", () => {
      expect(formatSessionModelEffort("gpt-5.4", null)).toBe("GPT-5.4");
      expect(formatSessionModelEffort(null, "high", "claude-cli")).toBe("Claude Code CLI · High");
      expect(formatSessionModelEffort(null, "high", "claude-code")).toBe("Claude Code CLI · High");
      expect(formatSessionModelEffort(undefined, undefined, "acp:codex")).toBe("Codex (ACP)");
      expect(formatSessionModelEffort("", "", "acp:agy")).toBe("AGY (ACP)");
      expect(formatSessionModelEffort(null, null, null)).toBe("");
      expect(formatDriverFallbackName("claude-cli")).toBe("Claude Code CLI");
      expect(formatDriverFallbackName("nexum-harness")).toBe("Nexum Harness");
      expect(formatDriverFallbackName("custom-driver")).toBe("custom-driver");
    });

    it("未知マイナー版・派生バリアントを別の既知モデル名へ誤吸収せず命名規則から整形する", () => {
      expect(formatModelDisplayName("gpt-5.5")).toBe("GPT-5.5");
      expect(formatModelDisplayName("gpt-5.4-mini")).toBe("GPT-5.4 mini");
      expect(formatModelDisplayName("gpt-5.2-codex")).toBe("GPT-5.2 Codex");
      expect(formatModelDisplayName("claude-opus-4-7")).toBe("Claude Opus 4.7");
      expect(formatModelDisplayName("claude-sonnet-4-7")).toBe("Claude Sonnet 4.7");
      expect(formatModelDisplayName("o3-deep-research")).toBe("o3-deep-research");
    });

    it("新しい Claude / GPT / Gemini 系列をファミリー命名規則で整形する", () => {
      expect(formatModelDisplayName("claude-opus-5-5")).toBe("Claude Opus 5.5");
      expect(formatModelDisplayName("claude-fable-5.2-latest")).toBe("Claude Fable 5.2");
      expect(formatModelDisplayName("claude-sonnet-5-5[1m]")).toBe("Claude Sonnet 5.5 (1M)");
      expect(formatModelDisplayName("claude-haiku-5-5-2m")).toBe("Claude Haiku 5.5 (2M)");
      expect(formatModelDisplayName("claude-opus-5-20270101")).toBe("Claude Opus 5");
      expect(formatModelDisplayName("claude-opus-5-5:1m")).toBe("Claude Opus 5.5 (1M)");
      expect(formatModelDisplayName("gpt-6-luna")).toBe("GPT-6 Luna");
      expect(formatModelDisplayName("gpt-6.3-astra")).toBe("GPT-6.3 Astra");
      expect(formatModelDisplayName("openai::gpt-6.1-nano-2026-05-01")).toBe("GPT-6.1 nano");
      expect(formatModelDisplayName("gemini-3.0-pro")).toBe("Gemini 3.0 Pro");
      expect(formatModelDisplayName("gemini-3-flash-preview")).toBe("Gemini 3 Flash Preview");
    });

    it("未知モデルは元 ID をそのまま表示し、プリセット表示名があれば優先する", () => {
      expect(formatSessionModelEffort("custom-org/my-llm-v2", "low")).toBe("my-llm-v2 · Low");
      expect(
        formatSessionModelEffort("custom-model", "high", "nexum-harness", "Custom Preset"),
      ).toBe("Custom Preset · High");
    });
  });

  describe("resolveContextWindowTokens", () => {
    it("Claude / GPT-5 / GPT-4.1 / o3 / o4 / Gemini のコンテキスト上限を返す", () => {
      expect(resolveContextWindowTokens("claude-opus-4-6")).toBe(200_000);
      expect(resolveContextWindowTokens("claude-sonnet-4-5[1m]")).toBe(1_000_000);
      expect(resolveContextWindowTokens("claude-sonnet-4-5(1m)")).toBe(1_000_000);
      expect(resolveContextWindowTokens("claude-opus-4-6-1m")).toBe(1_000_000);
      expect(resolveContextWindowTokens("claude-opus-4-6-1m-20260101")).toBe(1_000_000);
      expect(resolveContextWindowTokens("gpt-5.4")).toBe(400_000);
      expect(resolveContextWindowTokens("gpt-5-mini")).toBe(400_000);
      expect(resolveContextWindowTokens("gpt-4.1")).toBe(1_047_576);
      expect(resolveContextWindowTokens("o3")).toBe(200_000);
      expect(resolveContextWindowTokens("o4-mini")).toBe(200_000);
      expect(resolveContextWindowTokens("gemini-2.5-pro")).toBe(1_048_576);
      expect(resolveContextWindowTokens("gemini-1.5-pro")).toBe(2_097_152);
      expect(resolveContextWindowTokens("gemini-2.5-pro-2m")).toBe(2_097_152);
      expect(resolveContextWindowTokens("ollama::qwen2.5-coder:14b")).toBe(32_768);
    });

    it("プリセット上限が正の有限数ならそれを優先する", () => {
      expect(resolveContextWindowTokens("unknown-model", "nexum-harness", 128_000)).toBe(128_000);
      expect(resolveContextWindowTokens("gpt-5.4", "openai", 512_000)).toBe(512_000);
    });

    it("未知モデルや空入力では null を返す", () => {
      expect(resolveContextWindowTokens("unknown-custom-model")).toBeNull();
      expect(resolveContextWindowTokens("")).toBeNull();
      expect(resolveContextWindowTokens(null, "claude-code")).toBeNull();
      expect(resolveContextWindowTokens("unknown-model", null, 0)).toBeNull();
      expect(resolveContextWindowTokens("unknown-model", null, 0.5)).toBeNull();
      expect(resolveContextWindowTokens("unknown-model", null, Number.NaN)).toBeNull();
    });
  });

  describe("computeContextUsagePercent", () => {
    it("0..100 の範囲で安全に使用率を算出・クランプする", () => {
      expect(computeContextUsagePercent(0, 200_000)).toBe(0);
      expect(computeContextUsagePercent(-500, 200_000)).toBe(0);
      expect(computeContextUsagePercent(84_200, 200_000)).toBe(42.1);
      expect(computeContextUsagePercent(200_000, 200_000)).toBe(100);
      expect(computeContextUsagePercent(350_000, 200_000)).toBe(100);
    });

    it("limit が null / 0 / 負数 / NaN や input が非有限値なら null を返す", () => {
      expect(computeContextUsagePercent(10_000, null)).toBeNull();
      expect(computeContextUsagePercent(10_000, undefined)).toBeNull();
      expect(computeContextUsagePercent(10_000, 0)).toBeNull();
      expect(computeContextUsagePercent(10_000, -100)).toBeNull();
      expect(computeContextUsagePercent(10_000, Number.NaN)).toBeNull();
      expect(computeContextUsagePercent(10_000, Number.POSITIVE_INFINITY)).toBeNull();
      expect(computeContextUsagePercent(Number.NaN, 200_000)).toBeNull();
      expect(computeContextUsagePercent(null, 200_000)).toBeNull();
    });
  });

  describe("resolveEffectiveSessionModelEffort", () => {
    const provider = (overrides: Partial<ProviderConnectionView>): ProviderConnectionView => ({
      provider_id: "claude-cli",
      driver_id: "claude-cli",
      kind: "plan_cli",
      auth_layer: "plan_cli",
      default_display_name: "Claude Code CLI",
      display_name: "Claude Code CLI",
      enabled: true,
      usable: true,
      installed: true,
      update_supported: false,
      usage_access_enabled: true,
      has_api_key: false,
      auth_status: { status: "authenticated" },
      available_models: [
        {
          model_id: "claude-opus-5-5",
          display_name: "Claude Opus 5.5",
          provider_id: "claude-cli",
          driver_id: "claude-cli",
          supports_reasoning: true,
          context_window_tokens: 1_000_000,
          is_default: true,
          source: "live_probe",
        },
      ],
      checked_at_ms: 0,
      ...overrides,
    });
    const base = { driverId: "claude-cli", driverDefaultFallbackLabel: "Claude Code CLI（既定）" };

    it("未指定時は CLI 既定モデルと既定推論レベルを具体名で返す", () => {
      const resolved = resolveEffectiveSessionModelEffort({
        ...base,
        providerConnections: [provider({ default_model_id: "claude-opus-5-5", default_reasoning_effort: "medium" })],
      });
      expect(resolved).toEqual({
        modelDisplayName: "Claude Opus 5.5",
        effectiveModelId: "claude-opus-5-5",
        providerId: "claude-cli",
        contextWindowTokens: 1_000_000,
        isDefaultModel: true,
        effortLabel: "Medium",
        isDefaultEffort: true,
        defaultEffortLabel: "Medium",
      });
    });

    it("明示指定はプロバイダー既定より優先し、カタログ外モデルは命名規則で整形する", () => {
      const resolved = resolveEffectiveSessionModelEffort({
        ...base,
        modelOverride: " claude-sonnet-5-5 ",
        reasoningEffort: "xhigh",
        providerConnections: [provider({ default_reasoning_effort: "medium" })],
      });
      expect(resolved.modelDisplayName).toBe("Claude Sonnet 5.5");
      expect(resolved.effectiveModelId).toBe("claude-sonnet-5-5");
      expect(resolved.isDefaultModel).toBe(false);
      expect(resolved.effortLabel).toBe("Extra");
      expect(resolved.isDefaultEffort).toBe(false);
      expect(resolved.defaultEffortLabel).toBe("Medium");
    });

    it("表示名が ID のままのカタログ項目は命名規則で整形する", () => {
      const resolved = resolveEffectiveSessionModelEffort({
        ...base,
        providerConnections: [
          provider({
            default_model_id: "claude-fable-5-2",
            available_models: [
              {
                model_id: "claude-fable-5-2",
                display_name: "claude-fable-5-2",
                provider_id: "claude-cli",
                driver_id: "claude-cli",
                supports_reasoning: true,
                is_default: true,
                source: "live_probe",
              },
            ],
          }),
        ],
      });
      expect(resolved.modelDisplayName).toBe("Claude Fable 5.2");
    });

    it("プロバイダー情報が無ければドライバー既定ラベルと Default へフォールバックする", () => {
      const resolved = resolveEffectiveSessionModelEffort({ ...base, providerConnections: [] });
      expect(resolved.modelDisplayName).toBe("Claude Code CLI（既定）");
      expect(resolved.effectiveModelId).toBeNull();
      expect(resolved.effortLabel).toBe("Default");
      expect(resolved.isDefaultEffort).toBe(true);
    });

    it("内蔵ハーネスは provider::model のプロバイダー、未指定時は利用可能な API プロバイダーを参照する", () => {
      const openai = provider({
        provider_id: "openai",
        driver_id: "nexum-harness",
        kind: "api_key",
        default_model_id: "gpt-5.4",
        available_models: [],
      });
      const anthropic = provider({
        provider_id: "anthropic",
        driver_id: "nexum-harness",
        kind: "api_key",
        available_models: [],
        default_model_id: "claude-opus-4-6",
      });
      const explicit = resolveEffectiveSessionModelEffort({
        driverId: "nexum-harness",
        modelOverride: "anthropic::claude-sonnet-4-6",
        providerConnections: [openai, anthropic],
        driverDefaultFallbackLabel: "Harness",
      });
      expect(explicit.providerId).toBe("anthropic");
      expect(explicit.effectiveModelId).toBe("claude-sonnet-4-6");
      expect(explicit.modelDisplayName).toBe("Claude Sonnet 4.6");
      const fallback = resolveEffectiveSessionModelEffort({
        driverId: "nexum-harness",
        providerConnections: [provider({}), openai, anthropic],
        driverDefaultFallbackLabel: "Harness",
      });
      expect(fallback.providerId).toBe("openai");
      expect(fallback.modelDisplayName).toBe("GPT-5.4");
    });
  });

  describe("formatCompactTokenCount", () => {
    it("トークン数を簡潔に表記する", () => {
      expect(formatCompactTokenCount(0)).toBe("0");
      expect(formatCompactTokenCount(850)).toBe("850");
      expect(formatCompactTokenCount(84_200)).toBe("84.2k");
      expect(formatCompactTokenCount(200_000)).toBe("200k");
      expect(formatCompactTokenCount(1_000_000)).toBe("1M");
      expect(formatCompactTokenCount(1_500_000)).toBe("1.5M");
    });
  });
});

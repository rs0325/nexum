import type { ProviderConnectionView, ProviderModelsSource } from "@nexum/rpc-types";

export type ProviderStatusTone = "ok" | "warn" | "off" | "error";

/** 有効化・導入・認証状態から表示色と `providerSettings.status.*` の文言キーを決める。 */
export function providerStatus(provider: ProviderConnectionView): { tone: ProviderStatusTone; key: string } {
  if (!provider.enabled) return { tone: "off", key: "disabled" };
  switch (provider.auth_status.status) {
    case "authenticated":
      return { tone: "ok", key: "authenticated" };
    case "unauthenticated":
      return { tone: "warn", key: "unauthenticated" };
    case "not_installed":
      return { tone: "off", key: "notInstalled" };
    case "disabled":
      return { tone: "off", key: "disabled" };
    case "error":
      return { tone: "error", key: "error" };
  }
}

/** モデル一覧の取得元に対応する `providerSettings.modelsSource*` の文言キーを返す。 */
export function modelsSourceKey(source: ProviderModelsSource): string {
  switch (source) {
    case "live":
      return "providerSettings.modelsSourceLive";
    case "hybrid":
      return "providerSettings.modelsSourceHybrid";
    case "preset":
      return "providerSettings.modelsSourcePreset";
  }
}

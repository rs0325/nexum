import type { ProviderConnectionView } from "@nexum/rpc-types";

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

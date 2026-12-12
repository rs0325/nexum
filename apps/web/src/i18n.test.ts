import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it } from "vitest";
import i18n, { LANGUAGE_STORAGE_KEY } from "./i18n";
import en from "./locales/en/common.json";
import ja from "./locales/ja/common.json";

function keyPaths(value: object, prefix = ""): string[] {
  return Object.entries(value).flatMap(([key, child]) =>
    typeof child === "object" && child !== null ? keyPaths(child, `${prefix}${key}.`) : [`${prefix}${key}`],
  );
}

describe("i18n", () => {
  afterEach(async () => {
    await i18n.changeLanguage("ja");
  });

  it("ja と en の翻訳キーが完全に一致する", () => {
    expect(keyPaths(en).sort()).toEqual(keyPaths(ja).sort());
  });

  it("既定言語は ja", () => {
    expect(i18n.resolvedLanguage).toBe("ja");
    expect(document.documentElement.lang).toBe("ja");
  });

  it("切替で html の lang と brand.cliName 由来の localStorage キーを同期する", async () => {
    expect(LANGUAGE_STORAGE_KEY).toBe(`${brand.cliName}.language`);
    await i18n.changeLanguage("en");
    expect(i18n.t("status.connected")).toBe("Connected");
    expect(document.documentElement.lang).toBe("en");
    expect(localStorage.getItem(LANGUAGE_STORAGE_KEY)).toBe("en");
  });
});

import { afterEach, expect, it, vi } from "vitest";
import i18n from "./i18n";

const attempts = vi.hoisted(() => ({ count: 0 }));
vi.mock("./locales/en/common.json", () => {
  attempts.count++;
  if (attempts.count === 1) throw new Error("chunk load failed");
  return { default: { status: { connected: "Connected" } } };
});

afterEach(async () => {
  await i18n.changeLanguage("ja");
});

it("英語チャンクの読込に失敗しても再試行して翻訳を反映する", async () => {
  await i18n.changeLanguage("en");
  expect(attempts.count).toBe(2);
  expect(i18n.t("status.connected")).toBe("Connected");
});

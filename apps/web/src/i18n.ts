import brand from "virtual:nexum-brand";
import i18next, { type BackendModule } from "i18next";
import { initReactI18next } from "react-i18next";
import ja from "./locales/ja/common.json";

export const LANGUAGES = ["ja", "en"] as const;
export type Language = (typeof LANGUAGES)[number];

export const LANGUAGE_STORAGE_KEY = `${brand.cliName}.language`;

function storedLanguage(): Language {
  const stored = localStorage.getItem(LANGUAGE_STORAGE_KEY);
  return LANGUAGES.find((lang) => lang === stored) ?? "ja";
}

/**
 * 既定・フォールバック言語の `ja` 以外は、初期バンドルを抑えるため選択時に遅延チャンクから読み込む。
 * 読込失敗は `callback(err, true)` で再試行可能として返し、i18next の再試行と次回の言語切替で読み直させる。
 */
const lazyLocales: BackendModule = {
  type: "backend",
  init() {},
  read(language, _namespace, callback) {
    if (language !== "en") {
      callback(null, {});
      return;
    }
    import("./locales/en/common.json").then(
      (module) => callback(null, module.default),
      (err: Error) => callback(err, true),
    );
  },
};

i18next.on("languageChanged", (lng) => {
  document.documentElement.lang = lng;
  localStorage.setItem(LANGUAGE_STORAGE_KEY, lng);
});

/** 保存済み言語の翻訳が揃った時点で解決する。初回描画はこれを待つ。 */
export const i18nReady = i18next
  .use(lazyLocales)
  .use(initReactI18next)
  .init({
    resources: { ja: { common: ja } },
    partialBundledLanguages: true,
    lng: storedLanguage(),
    fallbackLng: "ja",
    ns: ["common"],
    defaultNS: "common",
    initAsync: false,
    interpolation: { escapeValue: false },
  });

export default i18next;

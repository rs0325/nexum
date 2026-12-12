import brand from "virtual:nexum-brand";
import i18next from "i18next";
import { initReactI18next } from "react-i18next";
import en from "./locales/en/common.json";
import ja from "./locales/ja/common.json";

export const LANGUAGES = ["ja", "en"] as const;
export type Language = (typeof LANGUAGES)[number];

export const LANGUAGE_STORAGE_KEY = `${brand.cliName}.language`;

function storedLanguage(): Language {
  const stored = localStorage.getItem(LANGUAGE_STORAGE_KEY);
  return LANGUAGES.find((lang) => lang === stored) ?? "ja";
}

i18next.on("languageChanged", (lng) => {
  document.documentElement.lang = lng;
  localStorage.setItem(LANGUAGE_STORAGE_KEY, lng);
});

void i18next.use(initReactI18next).init({
  resources: { ja: { common: ja }, en: { common: en } },
  lng: storedLanguage(),
  fallbackLng: "ja",
  ns: ["common"],
  defaultNS: "common",
  initAsync: false,
  interpolation: { escapeValue: false },
});

export default i18next;

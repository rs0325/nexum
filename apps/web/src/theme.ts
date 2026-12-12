import brand from "virtual:nexum-brand";

export type Theme = "dark" | "light";

export const THEME_STORAGE_KEY = `${brand.cliName}.theme`;

export function storedTheme(): Theme {
  return localStorage.getItem(THEME_STORAGE_KEY) === "light" ? "light" : "dark";
}

/** `branding/theme.css` の `[data-theme]` トークンを切り替え、選択を保存する。 */
export function applyTheme(theme: Theme): void {
  document.documentElement.dataset.theme = theme;
  localStorage.setItem(THEME_STORAGE_KEY, theme);
}

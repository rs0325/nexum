export type Theme = "dark" | "light";

const STORAGE_KEY = "nexum.theme";

export function storedTheme(): Theme {
  return localStorage.getItem(STORAGE_KEY) === "light" ? "light" : "dark";
}

/** `branding/theme.css` の `[data-theme]` トークンを切り替え、選択を保存する。 */
export function applyTheme(theme: Theme): void {
  document.documentElement.dataset.theme = theme;
  localStorage.setItem(STORAGE_KEY, theme);
}

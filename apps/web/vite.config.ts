import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import react from "@vitejs/plugin-react";
import type { Plugin } from "vite";
import { defineConfig } from "vitest/config";

const brandTomlPath = fileURLToPath(new URL("../../branding/brand.toml", import.meta.url));
const versionPath = fileURLToPath(new URL("../../VERSION", import.meta.url));
const virtualId = "virtual:nexum-brand";
const resolvedVirtualId = `\0${virtualId}`;

/** `branding/brand.toml` のトップレベルにある `key = "文字列"` / `key = 数値` だけを読み取る。 */
function parseBrandToml(source: string): Record<string, string | number> {
  const entries: Record<string, string | number> = {};
  for (const line of source.split(/\r?\n/)) {
    const match = /^\s*([A-Za-z0-9_]+)\s*=\s*(?:"([^"]*)"|(-?\d+))\s*(?:#.*)?$/.exec(line);
    if (match) entries[match[1]] = match[2] ?? Number(match[3]);
  }
  return entries;
}

function loadBrand() {
  const toml = parseBrandToml(readFileSync(brandTomlPath, "utf8"));
  return {
    appName: String(toml.app_name),
    daemonName: String(toml.daemon_name),
    cliName: String(toml.cli_name),
    repoUrl: String(toml.repo_url),
    defaultDaemonPort: Number(toml.default_daemon_port),
    version: readFileSync(versionPath, "utf8").trim(),
  };
}

/** ブランド定義と SimVer を `virtual:nexum-brand` と `index.html` の `<title>` へ差し込む。 */
function nexumBrand(): Plugin {
  return {
    name: "nexum-brand",
    resolveId(id) {
      return id === virtualId ? resolvedVirtualId : undefined;
    },
    load(id) {
      if (id !== resolvedVirtualId) return undefined;
      this.addWatchFile(brandTomlPath);
      this.addWatchFile(versionPath);
      return `export default ${JSON.stringify(loadBrand())};`;
    },
    transformIndexHtml(html) {
      return html.replace("__NEXUM_APP_NAME__", loadBrand().appName);
    },
  };
}

export default defineConfig({
  plugins: [react(), nexumBrand()],
  test: {
    environment: "jsdom",
  },
});

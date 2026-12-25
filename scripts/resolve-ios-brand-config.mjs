#!/usr/bin/env node
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseFlatTomlStrings, resolveTauriBrandConfig } from "./resolve-tauri-brand-config.mjs";

export function resolveIosBrandConfig(root) {
  const base = resolveTauriBrandConfig(root);
  const fields = parseFlatTomlStrings(readFileSync(path.join(root, "branding/brand.toml"), "utf8"));
  const identifier = fields.get("ios_bundle_identifier") ?? `${base.identifier}.ios`;
  if (!/^[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+$/.test(identifier)) {
    throw new Error("iOS のバンドル識別子が不正です");
  }
  // xcconfig のコメント・変数展開や改行を設定値に混入させない。
  if (/[\r\n$]|\/\//.test(base.productName)) {
    throw new Error("アプリ名に xcconfig で使用できない文字が含まれています");
  }
  return `NEXUM_APP_NAME = ${base.productName}\nNEXUM_IOS_BUNDLE_ID = ${identifier}\nMARKETING_VERSION = ${base.version}\nCURRENT_PROJECT_VERSION = 1\n`;
}

function main() {
  let root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  let check = false;
  const args = process.argv.slice(2);
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === "--check") check = true;
    else if (args[i] === "--root" && args[i + 1]) root = path.resolve(args[++i]);
    else if (args[i].startsWith("--root=") && args[i].length > 7) root = path.resolve(args[i].slice(7));
    else throw new Error(`不正な引数です: ${args[i]}`);
  }
  const output = path.join(root, "apps/ios/Config/Brand.xcconfig");
  const content = resolveIosBrandConfig(root);
  if (check) {
    if (readFileSync(output, "utf8") !== content) throw new Error("iOS ブランド設定が最新ではありません");
  } else {
    mkdirSync(path.dirname(output), { recursive: true });
    writeFileSync(output, content);
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { main(); } catch (error) { console.error(`iOS ブランド設定エラー: ${error.message}`); process.exitCode = 1; }
}

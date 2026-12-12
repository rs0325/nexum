// dist/index.html が初期ロードする JS/CSS の gzip 合計を計測し、上限超過で非ゼロ終了する。
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const LIMIT_BYTES = 150 * 1024;
const distDir = fileURLToPath(new URL("../dist/", import.meta.url));
const html = readFileSync(`${distDir}index.html`, "utf8");

const assetPattern = /<(?:script|link)\b[^>]*?\b(?:src|href)="\/?(assets\/[^"]+\.(?:js|css))"/g;
const assets = [...new Set([...html.matchAll(assetPattern)].map((match) => match[1]))];
if (assets.length === 0) {
  console.error("dist/index.html から初期ロードアセットを検出できませんでした。");
  process.exit(1);
}

let total = 0;
for (const asset of assets) {
  const size = gzipSync(readFileSync(`${distDir}${asset}`), { level: 9 }).length;
  total += size;
  console.log(`${asset.padEnd(40)} ${(size / 1024).toFixed(2).padStart(8)} KB (gzip)`);
}

const summary = `合計 ${(total / 1024).toFixed(2)} KB (${total} bytes) / 上限 ${LIMIT_BYTES / 1024} KB`;
if (total >= LIMIT_BYTES) {
  console.error(`初期バンドルが上限を超えています: ${summary}`);
  process.exit(1);
}
console.log(summary);

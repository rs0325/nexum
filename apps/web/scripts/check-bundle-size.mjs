// dist/index.html が初期ロードする JS/CSS の gzip 合計を計測し、上限超過・遅延ロード対象の混入・
// 遅延チャンクの欠落（検出用の固有文字列がどの資産にも見つからない）で非ゼロ終了する。
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const LIMIT_BYTES = 150 * 1024;
// 遅延チャンクにだけ含まれるべきライブラリ・画面。ファイル名と本文の固有文字列で混入を検出する。
const LAZY_LIBRARIES = [
  { name: "dockview", fileName: /dockview/i, signature: "dv-tabs-and-actions-container" },
  { name: "xterm", fileName: /xterm/i, signature: "xterm-helper-textarea" },
  { name: "xyflow", fileName: /xyflow|react-flow/i, signature: "react-flow__attribution" },
  { name: "harness-studio", fileName: /HarnessStudio/i, signature: "data-harness-studio-root" },
  { name: "lease-monitor", fileName: /LeaseMonitorPanel/i, signature: "data-lease-monitor-panel-root" },
  { name: "sftp-explorer", fileName: /SftpExplorerPanel/i, signature: "data-sftp-explorer-panel-root" },
  { name: "db-inspector", fileName: /DbInspectorPanel/i, signature: "data-db-inspector-panel-root" },
  { name: "remote-auth-gate", fileName: /RemoteAuthGate/i, signature: "data-remote-auth-gate-root" },
  { name: "remote-settings", fileName: /RemoteSettingsModal/i, signature: "data-remote-settings-root" },
  { name: "session-import", fileName: /SessionImportModal/i, signature: "data-session-import-root" },
  { name: "remote-auth", fileName: /remote-auth/i, signature: "webauthn/register/start" },
];
const distDir = fileURLToPath(new URL("../dist/", import.meta.url));
const html = readFileSync(`${distDir}index.html`, "utf8");

// <script src> / <link rel="stylesheet"> / <link rel="modulepreload"> をすべて初期ロード対象として扱う。
const assetPattern = /<(?:script|link)\b[^>]*?\b(?:src|href)="\/?(assets\/[^"]+\.(?:js|css))"/g;
const assets = [...new Set([...html.matchAll(assetPattern)].map((match) => match[1]))];
if (assets.length === 0) {
  console.error("dist/index.html から初期ロードアセットを検出できませんでした。");
  process.exit(1);
}

let total = 0;
const leaks = [];
for (const asset of assets) {
  const source = readFileSync(`${distDir}${asset}`);
  const size = gzipSync(source, { level: 9 }).length;
  total += size;
  console.log(`${asset.padEnd(40)} ${(size / 1024).toFixed(2).padStart(8)} KB (gzip)`);
  const text = source.toString("utf8");
  for (const lib of LAZY_LIBRARIES) {
    if (lib.fileName.test(asset) || text.includes(lib.signature)) leaks.push(`${lib.name} → ${asset}`);
  }
}

// 固有文字列がどの遅延チャンクにも無ければ、ライブラリ更新で検出が素通りになっている。
const lazyAssets = readdirSync(`${distDir}assets`).filter(
  (name) => /\.(?:js|css)$/.test(name) && !assets.includes(`assets/${name}`),
);
const lazyTexts = lazyAssets.map((name) => readFileSync(`${distDir}assets/${name}`, "utf8"));
const undetectable = LAZY_LIBRARIES.filter((lib) => !lazyTexts.some((text) => text.includes(lib.signature)));
if (undetectable.length > 0) {
  console.error(`遅延チャンクから検出用の固有文字列が見つかりません: ${undetectable.map((lib) => lib.name).join(", ")}`);
  process.exit(1);
}

const summary = `合計 ${(total / 1024).toFixed(2)} KB (${total} bytes) / 上限 ${LIMIT_BYTES / 1024} KB`;
if (leaks.length > 0) {
  console.error(`遅延ロード対象が初期ロードアセットに混入しています: ${leaks.join(", ")}`);
  process.exit(1);
}
if (total >= LIMIT_BYTES) {
  console.error(`初期バンドルが上限を超えています: ${summary}`);
  process.exit(1);
}
console.log(`遅延ロード対象（${LAZY_LIBRARIES.map((lib) => lib.name).join(", ")}）の混入なし`);
console.log(summary);

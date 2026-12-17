// dist/index.html が初期ロードする JS/CSS の gzip 合計を計測し、上限超過・遅延ロード対象の混入・
// 遅延チャンクの欠落（検出用の固有文字列がどの資産にも見つからない）で非ゼロ終了する。
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

export const DEFAULT_LIMIT_BYTES = 150 * 1024;

// 遅延チャンクにだけ含まれるべきライブラリ・画面。ファイル名と本文の固有文字列で混入を検出する。
export const LAZY_LIBRARIES = [
  { name: "workspace-split-dock", fileName: /WorkspaceDockView/i, signature: "data-workspace-split-root" },
  { name: "xterm", fileName: /xterm/i, signature: "xterm-helper-textarea" },
  { name: "xyflow", fileName: /xyflow|react-flow/i, signature: "react-flow__attribution" },
  { name: "harness-studio", fileName: /HarnessStudio/i, signature: "data-harness-studio-root" },
  { name: "lease-monitor", fileName: /LeaseMonitorPanel/i, signature: "data-lease-monitor-panel-root" },
  { name: "sftp-explorer", fileName: /SftpExplorerPanel/i, signature: "data-sftp-explorer-panel-root" },
  { name: "db-inspector", fileName: /DbInspectorPanel/i, signature: "data-db-inspector-panel-root" },
  { name: "remote-auth-gate", fileName: /RemoteAuthGate/i, signature: "data-remote-auth-gate-root" },
  { name: "remote-settings", fileName: /RemoteSettingsModal/i, signature: "data-remote-settings-root" },
  { name: "session-import", fileName: /SessionImportModal/i, signature: "data-session-import-root" },
  { name: "about-notices", fileName: /AboutNoticesModal/i, signature: "data-about-notices-root" },
  { name: "update-modal", fileName: /UpdateModal/i, signature: "data-update-modal-root" },
  { name: "resource-monitor", fileName: /ResourceMonitorModal/i, signature: "data-resource-monitor-root" },
  { name: "remote-auth", fileName: /remote-auth/i, signature: "webauthn/register/start" },
  { name: "glossary-modal", fileName: /GlossaryModal/i, signature: "data-glossary-modal-root" },
  { name: "glossary-popover", fileName: /GlossaryPopover/i, signature: "data-glossary-popover-root" },
  { name: "glossary-builtin", fileName: /builtin-dictionary/i, signature: "__NEXUM_BUILTIN_GLOSSARY_V1__" },
  { name: "path-browser", fileName: /LocalPathBrowserModal/i, signature: "data-path-browser-modal-root" },
  { name: "mermaid", fileName: /mermaid/i, signature: "mermaidAPI" },
  { name: "right-inspector", fileName: /RightInspectorPane/i, signature: "data-right-inspector-root" },
  { name: "settings-modal", fileName: /SettingsModal/i, signature: "data-settings-modal-root" },
  { name: "provider-settings", fileName: /ProviderSettingsPanel/i, signature: "data-provider-settings-root" },
  { name: "peer-group-settings", fileName: /PeerGroupSettingsPanel/i, signature: "data-peer-group-settings-root" },
  { name: "workspace-rebind-modal", fileName: /WorkspaceRebindModal/i, signature: "data-workspace-rebind-modal-root" },
  { name: "close-confirm-modal", fileName: /CloseConfirmModal/i, signature: "data-close-confirm-modal-root" },
  { name: "project-manage-modal", fileName: /ProjectManageModal/i, signature: "data-project-manage-modal-root" },
  { name: "session-create-modal", fileName: /SessionCreateModal/i, signature: "data-session-create-modal-root" },
  { name: "sidebar", fileName: /Sidebar/i, signature: "data-sidebar-root" },
  { name: "keybindings-panel", fileName: /KeybindingsSettingsPanel/i, signature: "data-keybindings-panel-root" },
  { name: "usage-modal", fileName: /UsageModal/i, signature: "data-usage-modal-root" },
  { name: "github-modal", fileName: /GithubModal/i, signature: "data-github-modal-root" },
  { name: "remote-tools-modal", fileName: /RemoteToolsModal/i, signature: "data-remote-tools-modal-root" },
  { name: "file-viewer-modal", fileName: /FileViewerModal/i, signature: "data-file-viewer-modal-root" },
  { name: "integrated-browser-modal", fileName: /IntegratedBrowserModal/i, signature: "data-integrated-browser-modal-root" },
  { name: "prism-syntax", fileName: /prismEngine/i, signature: "nx-prism-syntax-engine" },
];

const DEFAULT_DIST_DIR = fileURLToPath(new URL("../dist", import.meta.url));
// <script src> / <link rel="stylesheet"> / <link rel="modulepreload"> をすべて初期ロード対象として扱う。
const INITIAL_ASSET_PATTERN = /<(?:script|link)\b[^>]*?\b(?:src|href)="\/?(assets\/[^"]+\.(?:js|css))"/g;

/**
 * CLI 引数を解析する。`--dist-dir <path>` / `--dist-dir=<path>` を受け取る。
 */
export function parseArgs(argv, defaultDistDir = DEFAULT_DIST_DIR) {
  let distDir = defaultDistDir;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--dist-dir") {
      const value = argv[i + 1];
      if (!value || value.startsWith("-")) {
        throw new Error("--dist-dir オプションにはディレクトリパスを指定してください。");
      }
      distDir = path.resolve(value);
      i += 1;
    } else if (arg.startsWith("--dist-dir=")) {
      const value = arg.slice("--dist-dir=".length);
      if (!value) {
        throw new Error("--dist-dir オプションにはディレクトリパスを指定してください。");
      }
      distDir = path.resolve(value);
    } else if (arg === "-h" || arg === "--help") {
      return { help: true, distDir };
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }

  return { help: false, distDir };
}

/**
 * ビルド済み dist ディレクトリの初期バンドルサイズと遅延ロード分離を検証する。
 */
export function checkBundleSize({
  distDir = DEFAULT_DIST_DIR,
  maxGzipBytes = DEFAULT_LIMIT_BYTES,
  lazyLibraries = LAZY_LIBRARIES,
} = {}) {
  const resolvedDistDir = path.resolve(distDir);
  const errors = [];
  const assets = [];
  const leaks = [];
  let totalBytes = 0;
  let undetectable = [];

  if (!existsSync(resolvedDistDir) || !statSync(resolvedDistDir).isDirectory()) {
    errors.push(`dist ディレクトリが存在しません: ${resolvedDistDir}`);
    return {
      ok: false,
      distDir: resolvedDistDir,
      totalBytes,
      maxGzipBytes,
      assets,
      leaks,
      undetectable,
      errors,
    };
  }

  const indexHtmlPath = path.join(resolvedDistDir, "index.html");
  if (!existsSync(indexHtmlPath)) {
    errors.push(`index.html が見つかりません: ${indexHtmlPath}`);
    return {
      ok: false,
      distDir: resolvedDistDir,
      totalBytes,
      maxGzipBytes,
      assets,
      leaks,
      undetectable,
      errors,
    };
  }

  const html = readFileSync(indexHtmlPath, "utf8");
  const initialAssetRelPaths = [
    ...new Set([...html.matchAll(INITIAL_ASSET_PATTERN)].map((match) => match[1])),
  ];

  if (initialAssetRelPaths.length === 0) {
    errors.push("dist/index.html から初期ロードアセットを検出できませんでした。");
    return {
      ok: false,
      distDir: resolvedDistDir,
      totalBytes,
      maxGzipBytes,
      assets,
      leaks,
      undetectable,
      errors,
    };
  }

  for (const relPath of initialAssetRelPaths) {
    const assetPath = path.join(resolvedDistDir, relPath);
    if (!existsSync(assetPath)) {
      errors.push(`初期ロードアセットが見つかりません: ${relPath}`);
      continue;
    }
    const source = readFileSync(assetPath);
    const gzipBytes = gzipSync(source, { level: 9 }).length;
    totalBytes += gzipBytes;
    assets.push({ path: relPath, gzipBytes });

    const text = source.toString("utf8");
    for (const lib of lazyLibraries) {
      if (lib.fileName.test(relPath) || text.includes(lib.signature)) {
        leaks.push(`${lib.name} → ${relPath}`);
      }
    }
  }

  // 固有文字列がどの遅延チャンクにも無ければ、ライブラリ更新で検出が素通りになっている。
  const assetsDir = path.join(resolvedDistDir, "assets");
  if (!existsSync(assetsDir) || !statSync(assetsDir).isDirectory()) {
    errors.push(`assets ディレクトリが見つかりません: ${assetsDir}`);
  } else {
    const lazyAssetNames = readdirSync(assetsDir).filter(
      (name) => /\.(?:js|css)$/.test(name) && !initialAssetRelPaths.includes(`assets/${name}`),
    );
    const lazyTexts = lazyAssetNames.map((name) => readFileSync(path.join(assetsDir, name), "utf8"));
    undetectable = lazyLibraries
      .filter((lib) => !lazyTexts.some((text) => text.includes(lib.signature)))
      .map((lib) => lib.name);
    if (undetectable.length > 0) {
      errors.push(`遅延チャンクから検出用の固有文字列が見つかりません: ${undetectable.join(", ")}`);
    }
  }

  if (leaks.length > 0) {
    errors.push(`遅延ロード対象が初期ロードアセットに混入しています: ${leaks.join(", ")}`);
  }

  if (totalBytes >= maxGzipBytes) {
    const summary = `合計 ${(totalBytes / 1024).toFixed(2)} KB (${totalBytes} bytes) / 上限 ${maxGzipBytes / 1024} KB`;
    errors.push(`初期バンドルが上限を超えています: ${summary}`);
  }

  return {
    ok: errors.length === 0,
    distDir: resolvedDistDir,
    totalBytes,
    maxGzipBytes,
    assets,
    leaks,
    undetectable,
    errors,
  };
}

function main() {
  let parsed;
  try {
    parsed = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(err.message);
    process.exit(1);
  }

  if (parsed.help) {
    console.log("Usage: node apps/web/scripts/check-bundle-size.mjs [--dist-dir <path>]");
    process.exit(0);
  }

  const result = checkBundleSize({ distDir: parsed.distDir });
  for (const asset of result.assets) {
    console.log(`${asset.path.padEnd(40)} ${(asset.gzipBytes / 1024).toFixed(2).padStart(8)} KB (gzip)`);
  }

  if (!result.ok) {
    for (const err of result.errors) {
      console.error(err);
    }
    process.exit(1);
  }

  const summary = `合計 ${(result.totalBytes / 1024).toFixed(2)} KB (${result.totalBytes} bytes) / 上限 ${result.maxGzipBytes / 1024} KB`;
  console.log(`遅延ロード対象（${LAZY_LIBRARIES.map((lib) => lib.name).join(", ")}）の混入なし`);
  console.log(summary);
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  main();
}

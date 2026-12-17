import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

import {
  checkBundleSize,
  DEFAULT_LIMIT_BYTES,
  LAZY_LIBRARIES,
  parseArgs,
} from "./check-bundle-size.mjs";

const SCRIPT_PATH = fileURLToPath(new URL("./check-bundle-size.mjs", import.meta.url));

function createMockDist({
  initialJs = "console.log('initial app');",
  initialCss = "body { color: #fff; }",
  initialJsName = "index-abc123.js",
  initialCssName = "index-abc123.css",
  modulepreloadAssets = [],
  extraLazyChunkContent = null,
} = {}) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "nexum-bundle-test-"));
  const assetsDir = path.join(dir, "assets");
  mkdirSync(assetsDir, { recursive: true });

  const preloadLinks = modulepreloadAssets
    .map((asset) => `    <link rel="modulepreload" href="/assets/${asset.name}" />`)
    .join("\n");

  writeFileSync(
    path.join(dir, "index.html"),
    `<!doctype html>
<html>
  <head>
    <link rel="stylesheet" href="/assets/${initialCssName}" />
${preloadLinks ? `${preloadLinks}\n` : ""}    <script type="module" src="/assets/${initialJsName}"></script>
  </head>
  <body><div id="root"></div></body>
</html>
`,
    "utf8",
  );

  writeFileSync(path.join(assetsDir, initialJsName), initialJs);
  writeFileSync(path.join(assetsDir, initialCssName), initialCss);

  for (const asset of modulepreloadAssets) {
    writeFileSync(path.join(assetsDir, asset.name), asset.content);
  }

  // すべての遅延ロード対象署名を遅延チャンク側へ配置する。
  const lazyBody =
    extraLazyChunkContent ??
    LAZY_LIBRARIES.map((lib) => `/* ${lib.name} */ "${lib.signature}";`).join("\n");
  writeFileSync(path.join(assetsDir, "lazy-all-xyz789.js"), lazyBody, "utf8");

  return dir;
}

/** `samples` の遅延チャンクが登録済みで、ファイル名による初期チャンク混入と遅延チャンク欠落を検出できることを確かめる。 */
function assertRegisteredLazyChunks(samples) {
  const names = samples.map((sample) => sample.label);
  for (const name of names) {
    assert.ok(
      LAZY_LIBRARIES.some((lib) => lib.name === name),
      `LAZY_LIBRARIES に ${name} が登録されているべき`,
    );
  }

  for (const sample of samples) {
    const dir = createMockDist({ initialJsName: sample.fileName, initialJs: "console.log('no signature');" });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes(`${sample.label} → assets/${sample.fileName}`),
        `ファイル名による ${sample.label} の混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }

  const withoutSamples = LAZY_LIBRARIES.filter((lib) => !names.includes(lib.name))
    .map((lib) => `/* ${lib.name} */ "${lib.signature}";`)
    .join("\n");
  const dir = createMockDist({ extraLazyChunkContent: withoutSamples });
  try {
    const result = checkBundleSize({ distDir: dir });
    assert.equal(result.ok, false);
    assert.deepEqual(result.undetectable, names);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe("check-bundle-size", () => {
  it("正常系: 制限内・遅延ライブラリ非混入のモック dist で PASS する", () => {
    const dir = createMockDist();
    try {
      const result = checkBundleSize({ distDir: dir, maxGzipBytes: DEFAULT_LIMIT_BYTES });
      assert.equal(result.ok, true);
      assert.equal(result.leaks.length, 0);
      assert.equal(result.undetectable.length, 0);
      assert.ok(result.totalBytes > 0 && result.totalBytes < DEFAULT_LIMIT_BYTES);

      const cli = spawnSync(process.execPath, [SCRIPT_PATH, "--dist-dir", dir], {
        encoding: "utf8",
      });
      assert.equal(cli.status, 0, cli.stderr);
      assert.match(cli.stdout, /混入なし/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("異常系 1: 初期バンドル gzip 上限超過で FAIL する", () => {
    // ランダムバイトは gzip 圧縮が効かないため確実に 150 KB を超過する。
    const incompressible = randomBytes(170 * 1024).toString("base64");
    const dir = createMockDist({ initialJs: `export const blob = "${incompressible}";` });
    try {
      const result = checkBundleSize({ distDir: dir, maxGzipBytes: DEFAULT_LIMIT_BYTES });
      assert.equal(result.ok, false);
      assert.ok(result.totalBytes >= DEFAULT_LIMIT_BYTES);
      assert.ok(result.errors.some((e) => e.includes("上限を超えています")));

      const cli = spawnSync(process.execPath, [SCRIPT_PATH, `--dist-dir=${dir}`], {
        encoding: "utf8",
      });
      assert.notEqual(cli.status, 0);
      assert.match(cli.stderr, /上限を超えています/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("異常系 2: 遅延対象ライブラリ署名が初期チャンクに混入していたら FAIL する", () => {
    const leakedSignatures = [
      { label: "workspace-split-dock", content: "const x = 'data-workspace-split-root';" },
      { label: "xterm", content: "const x = 'xterm-helper-textarea';" },
      { label: "xyflow", content: "const x = 'react-flow__attribution';" },
      { label: "remote-auth-gate", content: "const x = 'data-remote-auth-gate-root';" },
      { label: "about-notices", content: "const x = 'data-about-notices-root';" },
      { label: "update-modal", content: "const x = 'data-update-modal-root';" },
      { label: "resource-monitor", content: "const x = 'data-resource-monitor-root';" },
    ];

    for (const sample of leakedSignatures) {
      const dir = createMockDist({ initialJs: sample.content });
      try {
        const result = checkBundleSize({ distDir: dir });
        assert.equal(result.ok, false, `${sample.label} の混入が検出されるべき`);
        assert.ok(
          result.leaks.some((leak) => leak.startsWith(`${sample.label} →`)),
          `leaks に ${sample.label} が含まれるべき: ${JSON.stringify(result.leaks)}`,
        );
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
  });

  it("異常系 3: --dist-dir 値欠落および存在しないディレクトリで FAIL する", () => {
    assert.throws(() => parseArgs(["--dist-dir"]), /ディレクトリパス/);
    assert.throws(() => parseArgs(["--dist-dir="]), /ディレクトリパス/);

    const missingValueCli = spawnSync(process.execPath, [SCRIPT_PATH, "--dist-dir"], {
      encoding: "utf8",
    });
    assert.notEqual(missingValueCli.status, 0);
    assert.match(missingValueCli.stderr, /ディレクトリパス/);

    const nonExistentDir = path.join(os.tmpdir(), `nexum-missing-dist-${Date.now()}`);
    const result = checkBundleSize({ distDir: nonExistentDir });
    assert.equal(result.ok, false);
    assert.ok(result.errors.some((e) => e.includes("存在しません")));

    const missingDirCli = spawnSync(process.execPath, [SCRIPT_PATH, "--dist-dir", nonExistentDir], {
      encoding: "utf8",
    });
    assert.notEqual(missingDirCli.status, 0);
  });

  it("modulepreload 計上・混入検出: <link rel=\"modulepreload\"> も初期アセットとして計上し遅延ライブラリ混入を検出する", () => {
    const cleanDir = createMockDist({
      modulepreloadAssets: [{ name: "vendor-preload-001.js", content: "export const v = 1;" }],
    });
    try {
      const result = checkBundleSize({ distDir: cleanDir });
      assert.equal(result.ok, true);
      assert.ok(
        result.assets.some((asset) => asset.path === "assets/vendor-preload-001.js"),
        `modulepreload アセットが計上されるべき: ${JSON.stringify(result.assets)}`,
      );
    } finally {
      rmSync(cleanDir, { recursive: true, force: true });
    }

    const leakedDir = createMockDist({
      modulepreloadAssets: [
        { name: "preload-leak-002.js", content: "const leaked = 'xterm-helper-textarea';" },
      ],
    });
    try {
      const result = checkBundleSize({ distDir: leakedDir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("xterm → assets/preload-leak-002.js"),
        `modulepreload からの xterm 混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(leakedDir, { recursive: true, force: true });
    }
  });

  it("異常系 4: 遅延チャンクから検出用署名文字列が欠落した場合（undetectable 非空）で FAIL する", () => {
    const partialLazy = LAZY_LIBRARIES.filter((lib) => lib.name !== "workspace-split-dock")
      .map((lib) => `/* ${lib.name} */ "${lib.signature}";`)
      .join("\n");
    const dir = createMockDist({ extraLazyChunkContent: partialLazy });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.deepEqual(result.undetectable, ["workspace-split-dock"]);
      assert.ok(result.errors.some((e) => e.includes("検出用の固有文字列が見つかりません")));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("v1.1 遅延モーダル: update-modal と resource-monitor を登録し、ファイル名混入と遅延チャンク欠落を検出する", () => {
    assertRegisteredLazyChunks([
      { label: "update-modal", fileName: "UpdateModal-a1b2c3.js" },
      { label: "resource-monitor", fileName: "ResourceMonitorModal-d4e5f6.js" },
    ]);
  });

  it("v1.2 略語アシスト: 辞書モーダル・ポップオーバー・内蔵辞書を登録し、署名・ファイル名混入と遅延チャンク欠落を検出する", () => {
    const samples = [
      { label: "glossary-modal", fileName: "GlossaryModal-a1b2c3.js", signature: "data-glossary-modal-root" },
      { label: "glossary-popover", fileName: "GlossaryPopover-d4e5f6.js", signature: "data-glossary-popover-root" },
      { label: "glossary-builtin", fileName: "builtin-dictionary-0a1b2c.js", signature: "__NEXUM_BUILTIN_GLOSSARY_V1__" },
    ];
    assertRegisteredLazyChunks(samples);

    for (const sample of samples) {
      const dir = createMockDist({ initialJs: `const x = "${sample.signature}";` });
      try {
        const result = checkBundleSize({ distDir: dir });
        assert.equal(result.ok, false);
        assert.ok(
          result.leaks.includes(`${sample.label} → assets/index-abc123.js`),
          `署名による ${sample.label} の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
        );
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
  });

  it("v1.3 パス参照: path-browser を登録し、署名・ファイル名による初期チャンク混入と遅延チャンク欠落を検出する", () => {
    assertRegisteredLazyChunks([{ label: "path-browser", fileName: "LocalPathBrowserModal-a1b2c3.js" }]);

    const dir = createMockDist({ initialJs: 'const x = "data-path-browser-modal-root";' });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("path-browser → assets/index-abc123.js"),
        `署名による path-browser の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("v1.5 シェル統合: Mermaid・右ペイン・統合設定・閉じ方・プロジェクト管理・セッション作成を登録し、計 24 項目で混入と欠落を検出する", () => {
    const samples = [
      { label: "mermaid", fileName: "mermaid.core-a1b2c3.js", signature: "mermaidAPI" },
      { label: "right-inspector", fileName: "RightInspectorPane-a1b2c3.js", signature: "data-right-inspector-root" },
      { label: "settings-modal", fileName: "SettingsModal-a1b2c3.js", signature: "data-settings-modal-root" },
      { label: "close-confirm-modal", fileName: "CloseConfirmModal-a1b2c3.js", signature: "data-close-confirm-modal-root" },
      { label: "project-manage-modal", fileName: "ProjectManageModal-a1b2c3.js", signature: "data-project-manage-modal-root" },
      { label: "session-create-modal", fileName: "SessionCreateModal-a1b2c3.js", signature: "data-session-create-modal-root" },
    ];
    assert.ok(LAZY_LIBRARIES.length >= 24);
    assertRegisteredLazyChunks(samples);

    for (const sample of samples) {
      const dir = createMockDist({ initialJs: `const x = "${sample.signature}";` });
      try {
        const result = checkBundleSize({ distDir: dir });
        assert.equal(result.ok, false);
        assert.ok(
          result.leaks.includes(`${sample.label} → assets/index-abc123.js`),
          `署名による ${sample.label} の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
        );
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
  });

  it("RC2 アプリシェル統合: サイドバー・キーバインド・使用量・GitHub・リモートツール・ファイルビューア・統合ブラウザーを登録し、計 31 項目で混入と欠落を検出する", () => {
    const samples = [
      { label: "sidebar", fileName: "Sidebar-a1b2c3.js", signature: "data-sidebar-root" },
      { label: "keybindings-panel", fileName: "KeybindingsSettingsPanel-a1b2c3.js", signature: "data-keybindings-panel-root" },
      { label: "usage-modal", fileName: "UsageModal-a1b2c3.js", signature: "data-usage-modal-root" },
      { label: "github-modal", fileName: "GithubModal-a1b2c3.js", signature: "data-github-modal-root" },
      { label: "remote-tools-modal", fileName: "RemoteToolsModal-a1b2c3.js", signature: "data-remote-tools-modal-root" },
      { label: "file-viewer-modal", fileName: "FileViewerModal-a1b2c3.js", signature: "data-file-viewer-modal-root" },
      {
        label: "integrated-browser-modal",
        fileName: "IntegratedBrowserModal-a1b2c3.js",
        signature: "data-integrated-browser-modal-root",
      },
    ];
    assert.ok(LAZY_LIBRARIES.length >= 31);
    assertRegisteredLazyChunks(samples);

    for (const sample of samples) {
      const dir = createMockDist({ initialJs: `const x = "${sample.signature}";` });
      try {
        const result = checkBundleSize({ distDir: dir });
        assert.equal(result.ok, false);
        assert.ok(
          result.leaks.includes(`${sample.label} → assets/index-abc123.js`),
          `署名による ${sample.label} の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
        );
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
  });

  it("RC3 シンタックスハイライト: prismEngine の遅延チャンクを登録し、計 32 項目以上で混入と欠落を検出する", () => {
    assert.ok(LAZY_LIBRARIES.length >= 32);
    assertRegisteredLazyChunks([
      { label: "prism-syntax", fileName: "prismEngine-a1b2c3.js", signature: "nx-prism-syntax-engine" },
    ]);

    const dir = createMockDist({ initialJs: 'throw new Error("nx-prism-syntax-engine: grammar");' });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("prism-syntax → assets/index-abc123.js"),
        `署名による prism-syntax の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("v1.6 プロバイダー設定: ProviderSettingsPanel の遅延チャンクを登録し、計 33 項目以上で混入と欠落を検出する", () => {
    assert.ok(LAZY_LIBRARIES.length >= 33);
    assertRegisteredLazyChunks([
      { label: "provider-settings", fileName: "ProviderSettingsPanel-a1b2c3.js", signature: "data-provider-settings-root" },
    ]);

    const dir = createMockDist({ initialJs: 'const x = "data-provider-settings-root";' });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("provider-settings → assets/index-abc123.js"),
        `署名による provider-settings の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("v1.6 PC グループ設定: PeerGroupSettingsPanel の遅延チャンクを登録し、計 34 項目以上で混入と欠落を検出する", () => {
    assert.ok(LAZY_LIBRARIES.length >= 34);
    assertRegisteredLazyChunks([
      { label: "peer-group-settings", fileName: "PeerGroupSettingsPanel-a1b2c3.js", signature: "data-peer-group-settings-root" },
    ]);

    const dir = createMockDist({ initialJs: 'const x = "data-peer-group-settings-root";' });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("peer-group-settings → assets/index-abc123.js"),
        `署名による peer-group-settings の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("v1.6 ワークスペース再指定: WorkspaceRebindModal の遅延チャンクを登録し、計 35 項目で混入と欠落を検出する", () => {
    assert.equal(LAZY_LIBRARIES.length, 35);
    assertRegisteredLazyChunks([
      {
        label: "workspace-rebind-modal",
        fileName: "WorkspaceRebindModal-a1b2c3.js",
        signature: "data-workspace-rebind-modal-root",
      },
    ]);

    const dir = createMockDist({ initialJs: 'const x = "data-workspace-rebind-modal-root";' });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("workspace-rebind-modal → assets/index-abc123.js"),
        `署名による workspace-rebind-modal の初期チャンク混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("異常系 5: ファイル名マッチによる遅延ライブラリ混入を検出し、不明引数 (--unknown) を拒否する", () => {
    const dir = createMockDist({
      initialJsName: "WorkspaceDockView-initial-999.js",
      initialJs: "console.log('harmless body without signature');",
    });
    try {
      const result = checkBundleSize({ distDir: dir });
      assert.equal(result.ok, false);
      assert.ok(
        result.leaks.includes("workspace-split-dock → assets/WorkspaceDockView-initial-999.js"),
        `ファイル名マッチによる混入が検出されるべき: ${JSON.stringify(result.leaks)}`,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }

    assert.throws(() => parseArgs(["--unknown"]), /不明な引数/);
    const unknownCli = spawnSync(process.execPath, [SCRIPT_PATH, "--unknown"], {
      encoding: "utf8",
    });
    assert.notEqual(unknownCli.status, 0);
    assert.match(unknownCli.stderr, /不明な引数/);
  });
});

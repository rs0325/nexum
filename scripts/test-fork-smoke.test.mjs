import assert from "node:assert/strict";
import { cpSync, mkdtempSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

import {
  ALLOWED_FORK_BOUNDARIES,
  assertForkBoundaryOnly,
  classifyChangedPaths,
  parseDiffNumstat,
  parsePorcelainZ,
  resolvePnpmRunner,
  verifyIosForkBrand,
} from "./test-fork-smoke.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const FIXTURE_ROOT = path.join(REPO_ROOT, "scripts", "fixtures", "fork-smoke");

function makePorcelainZ(entries) {
  return `${entries.map(([code, filePath]) => `${code} ${filePath}`).join("\0")}\0`;
}

function collectRelativeFiles(dir, baseDir = dir) {
  const results = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...collectRelativeFiles(full, baseDir));
    } else if (entry.isFile()) {
      results.push(path.relative(baseDir, full).replace(/\\/g, "/"));
    }
  }
  return results;
}

describe("test-fork-smoke boundary gate", () => {
  const validEntries = [
    [" M", "branding/brand.toml"],
    [" M", "branding/theme.css"],
    [" M", "presets/drivers/external-agents.toml"],
    [" M", "presets/providers/default.toml"],
    ["??", "presets/clouds/acme-cloud-preset.toml"],
    [" M", "crates/nexum-extensions/src/registry.rs"],
    ["??", "apps/web/src/extensions/acmeExtensions.tsx"],
    [" M", "apps/web/src/extensions/index.ts"],
  ];

  it("iOS のフォークブランドを再生成し旧ブランドのハードコードを拒否する", () => {
    const root = mkdtempSync(path.join(os.tmpdir(), "fork-ios-test-"));
    try {
      mkdirSync(path.join(root, "scripts"), { recursive: true });
      for (const file of ["resolve-ios-brand-config.mjs", "resolve-tauri-brand-config.mjs"]) {
        cpSync(path.join(REPO_ROOT, "scripts", file), path.join(root, "scripts", file));
      }
      cpSync(path.join(FIXTURE_ROOT, "branding"), path.join(root, "branding"), { recursive: true });
      cpSync(path.join(REPO_ROOT, "apps", "ios"), path.join(root, "apps", "ios"), { recursive: true });
      writeFileSync(path.join(root, "VERSION"), "1.2\n");
      assert.doesNotThrow(() => verifyIosForkBrand(root, "Nexum", "dev.nexum.desktop"));
      const config = readFileSync(path.join(root, "apps/ios/Config/Brand.xcconfig"), "utf8");
      assert.match(config, /NEXUM_APP_NAME = AcmeForge/);
      assert.match(config, /NEXUM_IOS_BUNDLE_ID = com\.example\.acmeforge\.ios/);
      writeFileSync(path.join(root, "apps/ios/NexumViewer/ContentView.swift"), 'let title = "Nexum Viewer"\n');
      assert.throws(() => verifyIosForkBrand(root, "Nexum", "dev.nexum.desktop"), /旧ブランド名/);
      writeFileSync(path.join(root, "apps/ios/NexumViewer/ContentView.swift"), 'let bundle = "dev.nexum.desktop"\n');
      assert.throws(() => verifyIosForkBrand(root, "Nexum", "dev.nexum.desktop"), /旧バンドル ID/);
      writeFileSync(path.join(root, "apps/ios/NexumViewer/ContentView.swift"), "import SwiftUI\n");
      writeFileSync(path.join(root, "apps/ios/Config/Other.xcconfig"), "PRODUCT_NAME = Nexum Viewer\n");
      assert.throws(() => verifyIosForkBrand(root, "Nexum", "dev.nexum.desktop"), /旧ブランド名/);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("正常系: 4 境界すべてに変更があり境界外が 0 件なら PASS する", () => {
    const porcelain = makePorcelainZ(validEntries);
    const numstat = [
      "7\t7\tbranding/brand.toml",
      "12\t2\tpresets/drivers/external-agents.toml",
      "50\t3\tcrates/nexum-extensions/src/registry.rs",
      "10\t1\tapps/web/src/extensions/index.ts",
    ].join("\n");

    const result = assertForkBoundaryOnly(porcelain, numstat);
    assert.equal(result.corePaths.length, 0);
    assert.equal(result.coreDiffLines, 0);
    assert.equal(result.boundaryHits.branding.length, 2);
    assert.equal(result.boundaryHits.presets.length, 3);
    assert.equal(result.boundaryHits.rustExtensions.length, 1);
    assert.equal(result.boundaryHits.webExtensions.length, 2);
  });

  it("異常系: コア層ファイルが 1 ファイルでも含まれると FAIL する", () => {
    const forbiddenSamples = [
      "crates/nexum-core/src/lib.rs",
      "crates/nexum-extensions/src/lib.rs",
      "crates/nexum-extensions/Cargo.toml",
      "apps/web/src/App.tsx",
    ];

    for (const forbidden of forbiddenSamples) {
      const porcelain = makePorcelainZ([...validEntries, [" M", forbidden]]);
      assert.throws(
        () => assertForkBoundaryOnly(porcelain, `1\t0\t${forbidden}\n`),
        /許可 4 境界外のファイル/,
        `${forbidden} の変更が拒否されるべき`,
      );
    }

    // porcelain 側になくても numstat に境界外の 1 行差分があれば FAIL する。
    const validPorcelain = makePorcelainZ(validEntries);
    assert.throws(
      () => assertForkBoundaryOnly(validPorcelain, "1\t0\tcrates/nexum-core/src/lib.rs\n"),
      /差分行数が 0 行ではありません/,
    );
  });

  it("異常系: 4 境界のうち 1 境界でも変更が欠けていると FAIL する", () => {
    for (const boundary of ALLOWED_FORK_BOUNDARIES) {
      const partial = validEntries.filter(([, filePath]) => !boundary.pattern.test(filePath));
      const porcelain = makePorcelainZ(partial);
      assert.throws(
        () => assertForkBoundaryOnly(porcelain, ""),
        /変更が不足しているフォーク境界/,
        `${boundary.id} 欠落時に失敗するべき`,
      );
    }
  });

  it("porcelain -z 境界ケース: R(コア→境界移動拒否)・C(コピー元スキップ)・D(削除拒否)・スペース含有パスを正しく処理する", () => {
    // R: コア層ファイルを境界ディレクトリへ移動した場合、リネーム元パスも検査対象に含め拒否する。
    const renameFromCore =
      `${makePorcelainZ(validEntries)}R  branding/moved.toml\0crates/nexum-core/src/lib.rs\0`;
    const parsedRename = parsePorcelainZ(renameFromCore);
    assert.ok(parsedRename.includes("branding/moved.toml"));
    assert.ok(parsedRename.includes("crates/nexum-core/src/lib.rs"));
    assert.throws(
      () => assertForkBoundaryOnly(renameFromCore, ""),
      /許可 4 境界外のファイル.*crates\/nexum-core\/src\/lib\.rs/,
    );

    // R: 境界内同士のリネームは許可される。
    const renameWithinBoundary =
      `${makePorcelainZ(validEntries)}R  branding/theme-new.css\0branding/theme.css\0`;
    assert.doesNotThrow(() => assertForkBoundaryOnly(renameWithinBoundary, ""));

    // C: コア層ファイルからのコピーは元ファイル未変更のため、コピー元パスのみスキップして許可する。
    const copyFromCore =
      `${makePorcelainZ(validEntries)}C  presets/clouds/copied.toml\0crates/nexum-core/src/lib.rs\0`;
    const parsedCopy = parsePorcelainZ(copyFromCore);
    assert.ok(parsedCopy.includes("presets/clouds/copied.toml"));
    assert.equal(parsedCopy.includes("crates/nexum-core/src/lib.rs"), false);
    assert.doesNotThrow(() => assertForkBoundaryOnly(copyFromCore, ""));

    // D: コア層ファイルの削除は拒否する。
    const deleteCore = makePorcelainZ([...validEntries, [" D", "crates/nexum-core/src/lib.rs"]]);
    assert.throws(
      () => assertForkBoundaryOnly(deleteCore, ""),
      /許可 4 境界外のファイル.*crates\/nexum-core\/src\/lib\.rs/,
    );

    // スペース含有パス: 境界内なら許可、境界外なら porcelain / numstat いずれでも拒否する。
    const spacedBoundary = makePorcelainZ([...validEntries, ["??", "presets/clouds/my custom preset.toml"]]);
    assert.doesNotThrow(() =>
      assertForkBoundaryOnly(spacedBoundary, "4\t0\tpresets/clouds/my custom preset.toml\n"),
    );

    const spacedCorePorcelain = makePorcelainZ([...validEntries, [" M", "crates/nexum-core/src/my file.rs"]]);
    assert.throws(
      () => assertForkBoundaryOnly(spacedCorePorcelain, ""),
      /許可 4 境界外のファイル.*crates\/nexum-core\/src\/my file\.rs/,
    );

    const spacedNumstat = parseDiffNumstat("3\t1\tcrates/nexum-core/src/my file.rs\n");
    assert.deepEqual(spacedNumstat, [
      { path: "crates/nexum-core/src/my file.rs", added: 3, deleted: 1 },
    ]);
    assert.throws(
      () => assertForkBoundaryOnly(makePorcelainZ(validEntries), "3\t1\tcrates/nexum-core/src/my file.rs\n"),
      /差分行数が 0 行ではありません/,
    );
  });

  it("pnpm ランナー解決: pnpm 優先・不在時は corepack pnpm(ダウンロード確認抑止) へフォールバックする", () => {
    const direct = resolvePnpmRunner((cmd) => cmd === "pnpm");
    assert.equal(direct.command, "pnpm");
    assert.deepEqual(direct.prefixArgs, []);
    assert.deepEqual(direct.env, {});

    let capturedEnv = null;
    const fallback = resolvePnpmRunner((cmd, _args, opts) => {
      if (cmd === "corepack") {
        capturedEnv = opts?.env ?? null;
        return true;
      }
      return false;
    });
    assert.equal(fallback.command, "corepack");
    assert.deepEqual(fallback.prefixArgs, ["pnpm"]);
    assert.equal(fallback.env.COREPACK_ENABLE_DOWNLOAD_PROMPT, "0");
    assert.equal(capturedEnv?.COREPACK_ENABLE_DOWNLOAD_PROMPT, "0");

    assert.throws(
      () => resolvePnpmRunner(() => false),
      /pnpm および corepack pnpm のどちらも利用できません/,
    );
  });

  it("フィクスチャ検証: scripts/fixtures/fork-smoke/ がすべて許可 4 境界内に収まり個人情報・絶対パスを含まない", () => {
    const relFiles = collectRelativeFiles(FIXTURE_ROOT);
    assert.ok(relFiles.length > 0, "フィクスチャが空です");

    const classified = classifyChangedPaths(relFiles);
    assert.deepEqual(classified.corePaths, [], `境界外フィクスチャが存在します: ${classified.corePaths.join(", ")}`);
    for (const boundary of ALLOWED_FORK_BOUNDARIES) {
      assert.ok(
        classified.boundaryHits[boundary.id].length > 0,
        `${boundary.label} のフィクスチャが存在しません`,
      );
    }

    const forbiddenContentPatterns = [
      /\b[A-Za-z]:\\/,
      /\/Users\/[A-Za-z0-9._-]+\//,
      /\/home\/[A-Za-z0-9._-]+\//,
    ];
    for (const rel of relFiles) {
      const text = readFileSync(path.join(FIXTURE_ROOT, rel), "utf8");
      for (const re of forbiddenContentPatterns) {
        assert.equal(re.test(text), false, `${rel} に禁止パターン ${re} が含まれています`);
      }
    }
  });
});

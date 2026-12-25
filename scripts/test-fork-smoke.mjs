#!/usr/bin/env node
// M6-3: フォーク境界 4 箇所スモークテスト
// 一時ディレクトリへ追跡済みファイルを複製し、AcmeForge フィクスチャを適用した上で、
// コア層差分 0 行・Web パイプライン＆バンドル検証・Tauri ブランド設定・Rust 全テスト・
// 実稼働 nexumd による 6 拡張＋/manifest.webmanifest 反映を E2E 実証する。
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseFlatTomlStrings } from "./resolve-tauri-brand-config.mjs";

export const ALLOWED_FORK_BOUNDARIES = [
  { id: "branding", label: "境界 #1 (branding/)", pattern: /^branding\// },
  { id: "presets", label: "境界 #2 (presets/)", pattern: /^presets\// },
  {
    id: "rustExtensions",
    label: "境界 #3 (crates/nexum-extensions/src/registry.rs)",
    pattern: /^crates\/nexum-extensions\/src\/registry\.rs$/,
  },
  { id: "webExtensions", label: "境界 #4 (apps/web/src/extensions/)", pattern: /^apps\/web\/src\/extensions\// },
];

function normalizeRepoPath(rawPath) {
  return rawPath.replace(/\\/g, "/").replace(/^\.\//, "");
}

/**
 * `git status --porcelain -uall -z` の出力から変更・追加パス一覧を抽出する。
 */
export function parsePorcelainZ(porcelainOutput) {
  if (!porcelainOutput) return [];
  const entries = porcelainOutput.split("\0").filter((entry) => entry.length > 0);
  const paths = [];
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i];
    if (entry.length < 4) continue;
    const status = entry.slice(0, 2);
    const filePath = normalizeRepoPath(entry.slice(3));
    paths.push(filePath);
    // リネーム（R）は直後に元パスが続くため消費し、コア層→境界移動を拒否できるよう paths に必ず含める。
    // コピー（C）の元パスは未変更のため消費してスキップする。
    if (status.includes("R")) {
      const origPath = entries[i + 1];
      if (origPath) {
        paths.push(normalizeRepoPath(origPath));
      }
      i += 1;
    } else if (status.includes("C")) {
      i += 1;
    }
  }
  return [...new Set(paths)];
}

/**
 * `git diff --numstat` の出力を解析する。
 */
export function parseDiffNumstat(diffNumstatOutput) {
  if (!diffNumstatOutput) return [];
  const rows = [];
  for (const rawLine of diffNumstatOutput.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    const parts = line.split("\t");
    if (parts.length < 3) continue;
    const added = parts[0] === "-" ? 1 : Number.parseInt(parts[0], 10) || 0;
    const deleted = parts[1] === "-" ? 1 : Number.parseInt(parts[1], 10) || 0;
    const filePath = normalizeRepoPath(parts.slice(2).join("\t"));
    rows.push({ path: filePath, added, deleted });
  }
  return rows;
}

/**
 * 変更パス一覧を許可 4 境界と境界外（コア層）へ分類する。
 */
export function classifyChangedPaths(porcelainOutput) {
  const allPaths = Array.isArray(porcelainOutput)
    ? porcelainOutput.map(normalizeRepoPath)
    : parsePorcelainZ(porcelainOutput);

  const boundaryHits = Object.fromEntries(ALLOWED_FORK_BOUNDARIES.map((b) => [b.id, []]));
  const corePaths = [];

  for (const filePath of allPaths) {
    const matched = ALLOWED_FORK_BOUNDARIES.find((b) => b.pattern.test(filePath));
    if (matched) {
      boundaryHits[matched.id].push(filePath);
    } else {
      corePaths.push(filePath);
    }
  }

  return { allPaths, boundaryHits, corePaths };
}

/**
 * 変更が許可 4 境界すべてに存在し、かつ境界外の変更ファイル数・変更行数が 0 であることを厳格検証する。
 */
export function assertForkBoundaryOnly(porcelainOutput, diffNumstatOutput = "") {
  const classification = classifyChangedPaths(porcelainOutput);
  const { boundaryHits, corePaths } = classification;

  if (corePaths.length > 0) {
    throw new Error(
      `許可 4 境界外のファイルが変更されています（${corePaths.length} 件）: ${corePaths.join(", ")}`,
    );
  }

  const missingBoundaries = ALLOWED_FORK_BOUNDARIES.filter((b) => boundaryHits[b.id].length === 0);
  if (missingBoundaries.length > 0) {
    throw new Error(
      `変更が不足しているフォーク境界があります: ${missingBoundaries.map((b) => b.label).join(", ")}`,
    );
  }

  const numstatRows = parseDiffNumstat(diffNumstatOutput);
  const coreDiffLines = numstatRows.reduce((acc, row) => {
    const allowed = ALLOWED_FORK_BOUNDARIES.some((b) => b.pattern.test(row.path));
    return allowed ? acc : acc + row.added + row.deleted;
  }, 0);

  if (coreDiffLines > 0) {
    throw new Error(`許可 4 境界外の差分行数が 0 行ではありません（${coreDiffLines} 行）。`);
  }

  return {
    ...classification,
    coreDiffLines,
  };
}

const INITIAL_ASSET_PATTERN = /<(?:script|link)\b[^>]*?\b(?:src|href)="\/?(assets\/[^"]+\.(?:js|css))"/g;

function quoteCmdArg(arg) {
  if (/^[A-Za-z0-9_./:=+-]+$/.test(arg)) {
    return arg;
  }
  return `"${arg.replace(/"/g, '""')}"`;
}

function buildSpawnSpec(command, args, { viaCmdOnWin32 = false } = {}) {
  if (viaCmdOnWin32 && process.platform === "win32") {
    const cmdLine = [command, ...args].map(quoteCmdArg).join(" ");
    return {
      command: process.env.ComSpec || "cmd.exe",
      args: ["/d", "/s", "/c", `"${cmdLine}"`],
      extraOptions: { windowsVerbatimArguments: true },
    };
  }
  return { command, args, extraOptions: {} };
}

function probeCommand(command, args, { env = process.env, viaCmdOnWin32 = false } = {}) {
  const spec = buildSpawnSpec(command, args, { viaCmdOnWin32 });
  const res = spawnSync(spec.command, spec.args, {
    env,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    ...spec.extraOptions,
  });
  return !res.error && res.status === 0;
}

/**
 * 利用可能な pnpm ランナーを自動解決する。
 * PATH 上の `pnpm` を優先し、存在しない場合のみ `corepack pnpm` へフォールバックする。
 */
export function resolvePnpmRunner(probe = probeCommand) {
  if (probe("pnpm", ["--version"], { viaCmdOnWin32: true })) {
    return {
      command: "pnpm",
      prefixArgs: [],
      env: {},
      viaCmdOnWin32: true,
      label: "pnpm",
    };
  }

  const corepackEnv = { COREPACK_ENABLE_DOWNLOAD_PROMPT: "0" };
  if (
    probe("corepack", ["pnpm", "--version"], {
      env: { ...process.env, ...corepackEnv },
      viaCmdOnWin32: true,
    })
  ) {
    return {
      command: "corepack",
      prefixArgs: ["pnpm"],
      env: corepackEnv,
      viaCmdOnWin32: true,
      label: "corepack pnpm",
    };
  }

  throw new Error(
    "pnpm および corepack pnpm のどちらも利用できません。PATH または corepack 設定を確認してください。",
  );
}

function runChecked(
  command,
  args,
  { cwd, env = process.env, viaCmdOnWin32 = false, capture = false } = {},
) {
  const spec = buildSpawnSpec(command, args, { viaCmdOnWin32 });
  const res = spawnSync(spec.command, spec.args, {
    cwd,
    env,
    encoding: "utf8",
    stdio: capture ? ["ignore", "pipe", "pipe"] : "inherit",
    maxBuffer: 32 * 1024 * 1024,
    ...spec.extraOptions,
  });
  if (res.error) {
    throw new Error(`コマンド起動失敗 (${command} ${args.join(" ")}): ${res.error.message}`);
  }
  if (res.status !== 0) {
    const detail = capture ? `\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}` : "";
    throw new Error(`コマンド失敗 (exit=${res.status}): ${command} ${args.join(" ")}${detail}`);
  }
  return res;
}

function runPnpm(runner, args, { cwd }) {
  return runChecked(runner.command, [...runner.prefixArgs, ...args], {
    cwd,
    env: { ...process.env, ...runner.env },
    viaCmdOnWin32: runner.viaCmdOnWin32,
  });
}

function copyTrackedFiles(repoRoot, destDir) {
  const res = runChecked("git", ["ls-files", "-z"], { cwd: repoRoot, capture: true });
  const files = res.stdout.split("\0").filter((f) => f.length > 0);
  for (const relPath of files) {
    const src = path.join(repoRoot, relPath);
    if (!existsSync(src)) continue;
    const st = statSync(src);
    if (!st.isFile()) continue;
    const dst = path.join(destDir, relPath);
    mkdirSync(path.dirname(dst), { recursive: true });
    copyFileSync(src, dst);
  }
  return files.length;
}

function copyOverlayRecursive(srcDir, destDir) {
  let count = 0;
  for (const entry of readdirSync(srcDir, { withFileTypes: true })) {
    const srcPath = path.join(srcDir, entry.name);
    const dstPath = path.join(destDir, entry.name);
    if (entry.isDirectory()) {
      mkdirSync(dstPath, { recursive: true });
      count += copyOverlayRecursive(srcPath, dstPath);
    } else if (entry.isFile()) {
      mkdirSync(path.dirname(dstPath), { recursive: true });
      copyFileSync(srcPath, dstPath);
      count += 1;
    }
  }
  return count;
}

export function verifyIosForkBrand(root, originalName, originalIdentifier) {
  const script = path.join(root, "scripts", "resolve-ios-brand-config.mjs");
  runChecked(process.execPath, [script, "--root", root], { cwd: root });
  const config = readFileSync(path.join(root, "apps", "ios", "Config", "Brand.xcconfig"), "utf8");
  const simver = readFileSync(path.join(root, "VERSION"), "utf8").trim();
  const version = simver.split(".").length === 2 ? `${simver}.0` : simver;
  assert.equal(config, `NEXUM_APP_NAME = AcmeForge\nNEXUM_IOS_BUNDLE_ID = com.example.acmeforge.ios\nMARKETING_VERSION = ${version}\nCURRENT_PROJECT_VERSION = 1\n`);
  runChecked(process.execPath, [script, "--root", root, "--check"], { cwd: root });

  const escaped = originalName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const namePattern = new RegExp(`(^|[^A-Za-z0-9_])${escaped}($|[^A-Za-z0-9_])`);
  function scan(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) scan(full);
      else if (entry.isFile()) {
        if (full === path.join(root, "apps", "ios", "Config", "Brand.xcconfig")) continue;
        const content = readFileSync(full, "utf8");
        const literals = [...content.matchAll(/"([^"\r\n]*)"|<string>([^<]*)<\/string>/g)]
          .map((match) => match[1] ?? match[2]);
        literals.push(...[...content.matchAll(/(?:NEXUM_APP_NAME|PRODUCT_NAME|PRODUCT_BUNDLE_IDENTIFIER)\s*=\s*([^;\r\n]+)/g)].map((match) => match[1]));
        assert.ok(!literals.some((literal) => namePattern.test(literal)), `iOS ファイルに旧ブランド名が残っています: ${path.relative(root, full)}`);
        assert.ok(!content.includes(originalIdentifier), `iOS ファイルに旧バンドル ID が残っています: ${path.relative(root, full)}`);
      }
    }
  }
  scan(path.join(root, "apps", "ios"));
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function waitWithTimeout(promise, timeoutMs) {
  let timer = null;
  const timeoutPromise = new Promise((resolve) => {
    timer = setTimeout(resolve, timeoutMs);
    timer.unref?.();
  });
  return Promise.race([promise, timeoutPromise]).finally(() => {
    if (timer !== null) {
      clearTimeout(timer);
    }
  });
}

function isProcessExited(proc) {
  return !proc || proc.exitCode !== null || proc.signalCode !== null;
}

async function removeDirWithRetry(targetDir, attempts = 8) {
  for (let i = 0; i < attempts; i += 1) {
    try {
      rmSync(targetDir, { recursive: true, force: true });
      return;
    } catch (err) {
      if (i === attempts - 1) {
        console.warn(`一時ディレクトリの削除に失敗しました (${targetDir}): ${err.message}`);
        return;
      }
      await sleep(250 * (i + 1));
    }
  }
}

async function waitForDaemonReady(daemonProc, dataDir, timeoutMs = 20000) {
  const runtimePath = path.join(dataDir, "daemon.json");
  const tokenPath = path.join(dataDir, "daemon.token");
  const deadline = Date.now() + timeoutMs;

  while (Date.now() < deadline) {
    if (isProcessExited(daemonProc)) {
      throw new Error(
        `nexumd が起動前に終了しました (exit=${daemonProc.exitCode}, signal=${daemonProc.signalCode})`,
      );
    }
    if (existsSync(runtimePath) && existsSync(tokenPath)) {
      try {
        const runtime = JSON.parse(readFileSync(runtimePath, "utf8"));
        const token = readFileSync(tokenPath, "utf8").trim();
        if (runtime.http_url && token) {
          return { runtime, token };
        }
      } catch {
        // 書き込み途中なら次周期で再読込する。
      }
    }
    await sleep(100);
  }
  throw new Error(`nexumd の起動待機がタイムアウトしました (${timeoutMs} ms)`);
}

async function rpcCall(httpUrl, token, method, params = undefined) {
  const body = {
    jsonrpc: "2.0",
    id: `smoke-${method}`,
    method,
    ...(params !== undefined ? { params } : {}),
  };
  const resp = await fetch(`${httpUrl}/api/rpc`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${token}`,
    },
    body: JSON.stringify(body),
  });
  assert.equal(resp.status, 200, `RPC ${method} HTTP ステータス異常: ${resp.status}`);
  const json = await resp.json();
  if (json.error) {
    throw new Error(`RPC ${method} エラー: ${JSON.stringify(json.error)}`);
  }
  return json.result;
}

async function terminateDaemon(daemonProc, httpUrl, token) {
  if (isProcessExited(daemonProc)) return;
  if (httpUrl && token) {
    try {
      await rpcCall(httpUrl, token, "system.shutdown");
    } catch {
      // シャットダウン RPC 失敗時は強制終了へフォールバックする。
    }
  }
  const waitExit = new Promise((resolve) => {
    if (isProcessExited(daemonProc)) {
      resolve();
      return;
    }
    daemonProc.once("exit", () => resolve());
  });
  await waitWithTimeout(waitExit, 3000);
  if (!isProcessExited(daemonProc)) {
    try {
      daemonProc.kill("SIGTERM");
    } catch {
      // 既に終了済みの場合は無視する。
    }
    await waitWithTimeout(waitExit, 2000);
  }
  if (!isProcessExited(daemonProc)) {
    try {
      daemonProc.kill("SIGKILL");
    } catch {
      // 既に終了済みの場合は無視する。
    }
    await waitWithTimeout(waitExit, 1000);
  }
  if (!isProcessExited(daemonProc) && process.platform === "win32" && daemonProc.pid) {
    try {
      spawnSync("taskkill", ["/PID", String(daemonProc.pid), "/T", "/F"], { stdio: "ignore" });
    } catch {
      // taskkill 失敗時もクリーンアップを継続する。
    }
    await waitWithTimeout(waitExit, 1000);
  }
}

export async function runForkSmokeTest({ repoRoot } = {}) {
  const startedAt = Date.now();
  const rootDir = repoRoot ?? path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  const fixtureDir = path.join(rootDir, "scripts", "fixtures", "fork-smoke");
  assert.ok(existsSync(fixtureDir), `フィクスチャディレクトリが存在しません: ${fixtureDir}`);

  const tmpDir = path.join(
    os.tmpdir(),
    `nexum-fork-smoke-${process.pid}-${randomBytes(4).toString("hex")}`,
  );
  mkdirSync(tmpDir, { recursive: true });

  let daemonProc = null;
  let daemonHttpUrl = null;
  let daemonToken = null;
  let cleanupPromise = null;

  const cleanup = () => {
    if (!cleanupPromise) {
      cleanupPromise = (async () => {
        await terminateDaemon(daemonProc, daemonHttpUrl, daemonToken);
        await removeDirWithRetry(tmpDir);
      })();
    }
    return cleanupPromise;
  };

  const onSignal = (signal) => {
    console.error(`\n[fork-smoke] ${signal} を受信したためクリーンアップして終了します。`);
    cleanup().finally(() => process.exit(1));
  };
  process.once("SIGINT", onSignal);
  process.once("SIGTERM", onSignal);

  try {
    console.log(`[Step 1/5] 一時リポジトリ作成: ${tmpDir}`);
    const copiedCount = copyTrackedFiles(rootDir, tmpDir);
    const originalBrand = parseFlatTomlStrings(readFileSync(path.join(tmpDir, "branding", "brand.toml"), "utf8"));
    runChecked("git", ["init", "-q"], { cwd: tmpDir });
    runChecked("git", ["config", "user.name", "Fork Smoke"], { cwd: tmpDir });
    runChecked("git", ["config", "user.email", "fork-smoke@example.com"], { cwd: tmpDir });
    runChecked("git", ["config", "core.autocrlf", "false"], { cwd: tmpDir });
    runChecked("git", ["add", "-A"], { cwd: tmpDir });
    runChecked(
      "git",
      ["-c", "commit.gpgsign=false", "commit", "--no-verify", "-qm", "upstream-base"],
      { cwd: tmpDir },
    );
    console.log(`  追跡済み ${copiedCount} ファイルを複製し基準コミットを作成しました。`);

    console.log("[Step 2/5] AcmeForge 4 境界フィクスチャを適用");
    const overlayCount = copyOverlayRecursive(fixtureDir, tmpDir);
    console.log(`  フィクスチャ ${overlayCount} ファイルを適用しました。`);

    console.log("[Step 3/5] コア層差分 0 行・4 境界限定ゲート検証");
    const porcelainRes = runChecked("git", ["status", "--porcelain", "-uall", "-z"], {
      cwd: tmpDir,
      capture: true,
    });
    const numstatRes = runChecked(
      "git",
      ["-c", "core.quotePath=false", "diff", "HEAD", "--numstat", "--no-renames"],
      {
        cwd: tmpDir,
        capture: true,
      },
    );
    const gate = assertForkBoundaryOnly(porcelainRes.stdout, numstatRes.stdout);
    console.log(
      `  PASS: コア層差分 0 件 / 0 行 (境界別ファイル数: branding=${gate.boundaryHits.branding.length}, presets=${gate.boundaryHits.presets.length}, rustExt=${gate.boundaryHits.rustExtensions.length}, webExt=${gate.boundaryHits.webExtensions.length})`,
    );

    console.log("[Step 4/5] Web パイプライン・バンドル・Tauri ブランド設定検証");
    const pnpmRunner = resolvePnpmRunner();
    console.log(`  pnpm ランナー: ${pnpmRunner.label}`);
    runPnpm(pnpmRunner, ["install", "--frozen-lockfile", "--prefer-offline"], { cwd: tmpDir });
    runPnpm(pnpmRunner, ["--dir", "apps/web", "typecheck"], { cwd: tmpDir });
    runPnpm(pnpmRunner, ["--dir", "apps/web", "test"], { cwd: tmpDir });
    runPnpm(pnpmRunner, ["--dir", "apps/web", "build"], { cwd: tmpDir });

    const distDir = path.join(tmpDir, "apps", "web", "dist");
    runChecked(
      process.execPath,
      [path.join(tmpDir, "apps", "web", "scripts", "check-bundle-size.mjs"), "--dist-dir", distDir],
      { cwd: tmpDir },
    );

    const indexHtml = readFileSync(path.join(distDir, "index.html"), "utf8");
    const titleMatch = /<title>([^<]*)<\/title>/i.exec(indexHtml);
    assert.ok(
      titleMatch && titleMatch[1].includes("AcmeForge"),
      `dist/index.html の <title> に AcmeForge が含まれていません: ${titleMatch?.[0]}`,
    );

    const assetsDir = path.join(distDir, "assets");
    const assetFiles = readdirSync(assetsDir);
    const cssText = assetFiles
      .filter((name) => name.endsWith(".css"))
      .map((name) => readFileSync(path.join(assetsDir, name), "utf8"))
      .join("\n");
    assert.ok(cssText.includes("#ff6b35"), "生成 CSS に AcmeForge アクセント色 #ff6b35 が含まれていません。");

    const initialAssetRelPaths = [
      ...new Set([...indexHtml.matchAll(INITIAL_ASSET_PATTERN)].map((match) => match[1])),
    ];
    const initialJsRelPaths = initialAssetRelPaths.filter((rel) => rel.endsWith(".js"));
    assert.ok(initialJsRelPaths.length > 0, "dist/index.html から初期ロード JS を検出できませんでした。");

    const initialJsText = initialJsRelPaths
      .map((rel) => readFileSync(path.join(distDir, rel), "utf8"))
      .join("\n");
    assert.equal(
      initialJsText.includes("ext:acme-panel"),
      false,
      "初期ロード JS に遅延拡張 ext:acme-panel が混入しています。",
    );
    assert.equal(
      initialJsText.includes("ext:acme-node"),
      false,
      "初期ロード JS に遅延拡張 ext:acme-node が混入しています。",
    );

    const lazyJsFiles = assetFiles.filter(
      (name) => name.endsWith(".js") && !initialAssetRelPaths.includes(`assets/${name}`),
    );
    const lazyJsText = lazyJsFiles
      .map((name) => readFileSync(path.join(assetsDir, name), "utf8"))
      .join("\n");
    assert.ok(
      lazyJsText.includes("ext:acme-panel"),
      "遅延 JS チャンクに ext:acme-panel が含まれていません。",
    );
    assert.ok(
      lazyJsText.includes("ext:acme-node"),
      "遅延 JS チャンクに ext:acme-node が含まれていません。",
    );

    const tauriBrandRes = runChecked(
      process.execPath,
      [path.join(tmpDir, "scripts", "resolve-tauri-brand-config.mjs"), "--root", tmpDir],
      { cwd: tmpDir, capture: true },
    );
    const tauriBrand = JSON.parse(tauriBrandRes.stdout);
    assert.equal(tauriBrand.productName, "AcmeForge");
    assert.equal(tauriBrand.identifier, "com.example.acmeforge");
    verifyIosForkBrand(tmpDir, originalBrand.get("app_name"), originalBrand.get("bundle_identifier"));
    console.log("  PASS: Web typecheck/test/build/bundle-size + AcmeForge HTML/CSS/JS + Tauri/iOS ブランド設定");

    console.log("[Step 5/5] Rust 全テスト & nexumd 実プロセス E2E 検証");
    const targetDir =
      process.env.NEXUM_FORK_SMOKE_TARGET_DIR ||
      process.env.CARGO_TARGET_DIR ||
      path.join(tmpDir, "target");
    const cargoEnv = { ...process.env, CARGO_TARGET_DIR: targetDir };

    runChecked("cargo", ["test", "--workspace"], { cwd: tmpDir, env: cargoEnv });
    runChecked("cargo", ["build", "-p", "nexumd", "--bin", "nexumd"], {
      cwd: tmpDir,
      env: cargoEnv,
    });

    const nexumdBin = path.join(
      targetDir,
      "debug",
      process.platform === "win32" ? "nexumd.exe" : "nexumd",
    );
    assert.ok(existsSync(nexumdBin), `nexumd バイナリが見つかりません: ${nexumdBin}`);

    const helpRes = runChecked(nexumdBin, ["--help"], { cwd: tmpDir, capture: true });
    assert.ok(
      helpRes.stdout.includes("acmeforged (AcmeForge)"),
      `nexumd --help 出力に 'acmeforged (AcmeForge)' が含まれていません: ${helpRes.stdout}`,
    );

    const daemonDataDir = path.join(tmpDir, ".smoke-daemon-data");
    const importFixtureDir = path.join(tmpDir, ".smoke-import-fixture");
    mkdirSync(daemonDataDir, { recursive: true });
    mkdirSync(importFixtureDir, { recursive: true });
    writeFileSync(
      path.join(importFixtureDir, "acme_smoke.json"),
      JSON.stringify({
        acme_importer: "ext:acme-importer",
        id: "smoke-001",
        title: "Acme Custom Session (ext:acme-importer)",
        messages: [
          { role: "user", content: "Acme smoke check" },
          { role: "assistant", content: "Acme importer active" },
        ],
      }),
      "utf8",
    );

    const shadowDir = path.join(daemonDataDir, "runtime", "smoke");
    mkdirSync(shadowDir, { recursive: true });
    const shadowBin = path.join(shadowDir, path.basename(nexumdBin));
    copyFileSync(nexumdBin, shadowBin);
    const daemonEnv = { ...process.env };
    delete daemonEnv.NEXUM_WEB_DIST_DIR;
    daemonProc = spawn(
      shadowBin,
      [
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--data-dir",
        daemonDataDir,
      ],
      { cwd: shadowDir, env: daemonEnv, stdio: ["ignore", "ignore", "pipe"] },
    );

    let daemonStderr = "";
    daemonProc.stderr.on("data", (chunk) => {
      daemonStderr += chunk.toString("utf8");
    });

    const { runtime, token } = await waitForDaemonReady(daemonProc, daemonDataDir);
    daemonHttpUrl = runtime.http_url;
    daemonToken = token;

    const healthResp = await fetch(`${daemonHttpUrl}/health`);
    assert.equal(healthResp.status, 200, `/health ステータス異常: ${healthResp.status}`);
    const healthJson = await healthResp.json();
    assert.equal(healthJson.status, "ok");

    const page = await fetch(daemonHttpUrl);
    assert.equal(page.status, 200);
    assert.match(page.headers.get("content-security-policy") ?? "", /script-src 'self'/);
    const html = await page.text();
    assert.match(html, /<title>AcmeForge<\/title>/);
    assert.equal(html, indexHtml);
    assert.equal(await (await fetch(`${daemonHttpUrl}/nested/page`)).text(), html);
    const icon = await fetch(`${daemonHttpUrl}/icon.svg`);
    assert.equal(icon.status, 200);
    assert.equal(icon.headers.get("content-type"), "image/svg+xml");
    for (const [, rel] of html.matchAll(INITIAL_ASSET_PATTERN)) {
      const asset = await fetch(new URL(rel, daemonHttpUrl));
      assert.equal(asset.status, 200);
      assert.equal(asset.headers.get("cache-control"), "public, max-age=31536000, immutable");
      assert.match(asset.headers.get("content-type") ?? "", rel.endsWith(".js") ? /javascript/ : /text\/css/);
      assert.deepEqual(Buffer.from(await asset.arrayBuffer()), readFileSync(path.join(distDir, rel)));
    }
    const worker = await fetch(`${daemonHttpUrl}/sw.js`);
    assert.equal(worker.status, 200);
    assert.equal(worker.headers.get("service-worker-allowed"), "/");
    assert.match(worker.headers.get("content-type") ?? "", /javascript/);
    assert.ok((await worker.text()).length > 0);

    const manifestResp = await fetch(`${daemonHttpUrl}/manifest.webmanifest`);
    assert.equal(
      manifestResp.status,
      200,
      `/manifest.webmanifest ステータス異常: ${manifestResp.status}`,
    );
    const manifestJson = await manifestResp.json();
    assert.equal(manifestJson.name, "AcmeForge");
    assert.equal(manifestJson.short_name, "AcmeForge");

    const driverList = await rpcCall(daemonHttpUrl, daemonToken, "driver.list");
    const driverIds = (driverList.drivers ?? []).map((d) => d.driver_id);
    assert.ok(driverIds.includes("acp:acme-agent"), `acp:acme-agent 未登録: ${driverIds.join(", ")}`);
    assert.ok(driverIds.includes("ext:acme-driver"), `ext:acme-driver 未登録: ${driverIds.join(", ")}`);

    const providerList = await rpcCall(daemonHttpUrl, daemonToken, "secret.list_provider_keys");
    const providerIds = (providerList.providers ?? []).map((p) => p.provider_id);
    assert.ok(providerIds.includes("acme-llm"), `acme-llm 未登録: ${providerIds.join(", ")}`);

    const cloudList = await rpcCall(daemonHttpUrl, daemonToken, "remote.preset.list");
    const cloudPresets = cloudList.presets ?? [];
    const acmeBastion = cloudPresets.find((p) => p.preset_id === "acme-bastion");
    assert.ok(
      acmeBastion,
      `acme-bastion 未登録: ${cloudPresets.map((p) => p.preset_id).join(", ")}`,
    );
    assert.equal(acmeBastion.display_name, "Acme Bastion Cloud");
    assert.equal(
      acmeBastion.description,
      "AcmeForge 向けのカスタムクラウド踏み台接続テンプレートです。",
    );
    assert.ok(
      cloudPresets.some((p) => p.preset_id === "ext:acme-cloud"),
      `ext:acme-cloud 未登録: ${cloudPresets.map((p) => p.preset_id).join(", ")}`,
    );

    const importDiscover = await rpcCall(daemonHttpUrl, daemonToken, "import.discover", {
      custom_path: importFixtureDir,
    });
    const importerKeys = (importDiscover.candidates ?? []).map((c) => c.source_session_key);
    assert.ok(
      importerKeys.some((key) => key.startsWith("ext:acme-importer:")),
      `ext:acme-importer 未検出: ${JSON.stringify(importerKeys)} (stderr=${daemonStderr})`,
    );

    const elapsedSec = ((Date.now() - startedAt) / 1000).toFixed(1);
    console.log(
      `  PASS: nexumd 実プロセス E2E（/health, /manifest.webmanifest=AcmeForge, 全 6 拡張: acp:acme-agent, acme-llm, acme-bastion, ext:acme-driver, ext:acme-cloud, ext:acme-importer）`,
    );
    console.log(`\n[fork-smoke] 全検証 PASS (${elapsedSec}s)`);
  } finally {
    process.removeListener("SIGINT", onSignal);
    process.removeListener("SIGTERM", onSignal);
    await cleanup();
  }
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  runForkSmokeTest().catch((err) => {
    console.error(`[fork-smoke] FAIL: ${err.message}`);
    process.exit(1);
  });
}

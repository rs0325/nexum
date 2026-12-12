#!/usr/bin/env node
// M0 / M6 起動時間・アイドル時 RSS ベンチマーク（Windows / macOS / Linux 対応）。
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

export const THRESHOLDS = {
  daemonRssMb: 30,
  webBundleKb: 150,
  coldStartMs: 800,
  coldStartTargetMs: 500,
  warmReopenMs: 200,
};

const RM_OPTIONS = { recursive: true, force: true, maxRetries: 5, retryDelay: 100 };

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, "..");

const activeChildren = new Set();
const activeTempDirs = new Set();
let signalCleanupInProgress = false;

function cleanupOnSignal(signal) {
  if (signalCleanupInProgress) return;
  signalCleanupInProgress = true;
  for (const child of activeChildren) {
    if (child?.pid) {
      forceKillPid(child.pid);
    }
  }
  activeChildren.clear();
  for (const dir of activeTempDirs) {
    try {
      rmSync(dir, RM_OPTIONS);
    } catch {
      // シグナル終了時の削除失敗は無視。
    }
  }
  activeTempDirs.clear();
  process.exit(signal === "SIGINT" ? 130 : 143);
}

function requireArgValue(argv, index, flag) {
  if (index >= argv.length || !argv[index] || argv[index].startsWith("-")) {
    throw new Error(`${flag} オプションには値を指定してください。`);
  }
  return argv[index];
}

function parseStrictNonNegativeInt(raw, flag, minValue) {
  if (typeof raw !== "string" || !/^\d+$/.test(raw.trim())) {
    throw new Error(`${flag} は ${minValue} 以上の整数を指定してください（指定値: ${raw}）`);
  }
  const value = Number.parseInt(raw.trim(), 10);
  if (!Number.isSafeInteger(value) || value < minValue) {
    throw new Error(`${flag} は ${minValue} 以上の整数を指定してください（指定値: ${raw}）`);
  }
  return value;
}

export function formatBenchUsage() {
  return "Usage: node scripts/bench-startup.mjs [--mode daemon-only|full] [--runs <N>] [--warmup <N>] [--json-out <path>] [--assert-thresholds]";
}

export function parseBenchArgs(argv) {
  let mode = "full";
  let runs = 5;
  let warmup = 1;
  let jsonOut = null;
  let assertThresholds = false;
  let help = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--mode") {
      mode = requireArgValue(argv, i + 1, "--mode");
      i += 1;
    } else if (arg.startsWith("--mode=")) {
      const val = arg.slice("--mode=".length);
      if (!val) throw new Error("--mode オプションには値を指定してください。");
      mode = val;
    } else if (arg === "--runs") {
      const val = requireArgValue(argv, i + 1, "--runs");
      i += 1;
      runs = parseStrictNonNegativeInt(val, "--runs", 1);
    } else if (arg.startsWith("--runs=")) {
      const val = arg.slice("--runs=".length);
      if (!val) throw new Error("--runs オプションには値を指定してください。");
      runs = parseStrictNonNegativeInt(val, "--runs", 1);
    } else if (arg === "--warmup") {
      const val = argv[i + 1];
      if (val === undefined || val === "") {
        throw new Error("--warmup オプションには値を指定してください。");
      }
      i += 1;
      warmup = parseStrictNonNegativeInt(val, "--warmup", 0);
    } else if (arg.startsWith("--warmup=")) {
      const val = arg.slice("--warmup=".length);
      if (!val) throw new Error("--warmup オプションには値を指定してください。");
      warmup = parseStrictNonNegativeInt(val, "--warmup", 0);
    } else if (arg === "--json-out") {
      const val = requireArgValue(argv, i + 1, "--json-out");
      i += 1;
      jsonOut = path.resolve(val);
    } else if (arg.startsWith("--json-out=")) {
      const val = arg.slice("--json-out=".length);
      if (!val) throw new Error("--json-out オプションには値を指定してください。");
      jsonOut = path.resolve(val);
    } else if (arg === "--assert-thresholds") {
      assertThresholds = true;
    } else if (arg === "-h" || arg === "--help") {
      help = true;
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }

  if (help) {
    return { help: true, mode, runs, warmup, jsonOut, assertThresholds };
  }

  if (mode !== "daemon-only" && mode !== "full") {
    throw new Error(`--mode は daemon-only または full を指定してください（指定値: ${mode}）`);
  }

  return { help: false, mode, runs, warmup, jsonOut, assertThresholds };
}

function exeSuffix() {
  return process.platform === "win32" ? ".exe" : "";
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export function summarizeRuns(values) {
  if (!Array.isArray(values) || values.length === 0) {
    throw new Error("summarizeRuns には 1 件以上の数値配列を指定してください。");
  }
  const sorted = [...values].sort((a, b) => a - b);
  const min = sorted[0];
  const max = sorted[sorted.length - 1];
  const mid = Math.floor(sorted.length / 2);
  const median =
    sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
  return { values: [...values], min, median, max };
}

/**
 * ウォームアップ試行と本計測試行を分離して集計する純粋関数。
 * しきい値判定（median < threshold）には本計測（measured）のみを使用する。
 */
export function aggregateBenchRuns({ warmupRuns = [], measuredRuns, threshold = null }) {
  const summary = summarizeRuns(measuredRuns);
  return {
    ...summary,
    warmupRuns: [...warmupRuns],
    ...(threshold !== null ? { threshold, pass: summary.median < threshold } : {}),
  };
}

function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function collectPathVariants(rawDir) {
  if (typeof rawDir !== "string" || rawDir.trim().length === 0) {
    return [];
  }
  const normalized = rawDir.replace(/[\\/]+$/, "");
  // ルートディレクトリ単体 ("/" や "C:") は誤置換を防ぐため除外する。
  if (normalized.length === 0 || /^[A-Za-z]:$/.test(normalized)) {
    return [];
  }
  return [
    ...new Set([
      normalized,
      normalized.replace(/\\/g, "/"),
      normalized.replace(/\//g, "\\"),
    ]),
  ];
}

const PATH_START_BOUNDARY = "(?<![A-Za-z0-9_./\\\\-])";
const PATH_TAIL_CHARS = "[^\\s\"'`<>|;,)]*";

/**
 * 文字列に含まれるローカル絶対パス（Windows / macOS / Linux・リポジトリルート・ホーム・一時ディレクトリ等）を
 * 匿名化プレースホルダへ置換し、個人環境パスがレポートへ残留しないようにする。
 */
export function sanitizePathString(input, rootDir = repoRoot, options = {}) {
  if (typeof input !== "string" || input.length === 0) {
    return input;
  }

  const homeDir = options?.homeDir ?? os.homedir();
  const tmpDir = options?.tmpDir ?? os.tmpdir();
  let out = input;

  for (const variant of collectPathVariants(rootDir)) {
    const re = new RegExp(`${PATH_START_BOUNDARY}${escapeRegExp(variant)}`, "gi");
    out = out.replace(re, "<repo>");
  }

  // Windows 拡張パス（\\?\C:\..., \\?\UNC\..., \\.\...）
  out = out.replace(/\\\\[?.]\\[^\s"'`<>|;,)]*/g, "<redacted-path>");
  // Windows 絶対パス（ドライブレター + バックスラッシュまたはスラッシュ）
  out = out.replace(/(?<![A-Za-z0-9_./\\-])[A-Za-z]:\\[^\s"'`<>|;,)]*/g, "<redacted-path>");
  out = out.replace(/(?<![A-Za-z0-9_./\\-])[A-Za-z]:\/[^\s"'`<>|;,)]*/g, "<redacted-path>");
  // Windows UNC パス
  out = out.replace(/(?<![A-Za-z0-9_./\\-])\\\\[A-Za-z0-9._-]+\\[^\s"'`<>|;,)]*/g, "<redacted-path>");

  // macOS / Linux の長い既知プレフィックスを /tmp より先に適用する（最長一致優先）。
  out = out.replace(
    /(?<![A-Za-z0-9_./\\-])\/(?:private\/var\/folders|private\/var|private\/tmp|var\/folders|var\/tmp|Users|home|root)\/[^\s"'`<>|;,)]*/g,
    "<redacted-path>",
  );

  // 実行環境の homeDir / tmpDir を長い順に明示置換する（先頭境界を要求し部分一致を防ぐ）。
  const runtimeDirs = [
    ...collectPathVariants(tmpDir),
    ...collectPathVariants(homeDir),
  ].sort((a, b) => b.length - a.length);
  for (const variant of runtimeDirs) {
    const re = new RegExp(
      `${PATH_START_BOUNDARY}${escapeRegExp(variant)}(?=$|[\\\\/\\s"'\`<>|;,):])${PATH_TAIL_CHARS}`,
      "gi",
    );
    out = out.replace(re, "<redacted-path>");
  }

  // /tmp 配下の絶対パス（上記より短いプレフィックスのため後段で適用）。
  out = out.replace(
    /(?<![A-Za-z0-9_./\\-])\/tmp\/[^\s"'`<>|;,)]*/g,
    "<redacted-path>",
  );

  return out;
}

/**
 * ベンチマーク出力レポート全体を再帰的に走査し、すべての文字列値から個人環境パスを除去する。
 */
export function sanitizeBenchReport(value, rootDir = repoRoot, options = {}) {
  if (typeof value === "string") {
    return sanitizePathString(value, rootDir, options);
  }
  if (Array.isArray(value)) {
    return value.map((item) => sanitizeBenchReport(item, rootDir, options));
  }
  if (value && typeof value === "object") {
    const sanitized = {};
    for (const [key, val] of Object.entries(value)) {
      sanitized[key] = sanitizeBenchReport(val, rootDir, options);
    }
    return sanitized;
  }
  return value;
}

function formatMb(bytes) {
  return bytes / (1024 * 1024);
}

function readDefaultDaemonPort() {
  const brandPath = path.join(repoRoot, "branding", "brand.toml");
  if (!existsSync(brandPath)) return null;
  const content = readFileSync(brandPath, "utf8");
  const match = /^\s*default_daemon_port\s*=\s*(\d+)\s*$/m.exec(content);
  if (!match) return null;
  const port = Number.parseInt(match[1], 10);
  return Number.isInteger(port) && port > 0 && port <= 65535 ? port : null;
}

function isTcpPortOccupied(port, host = "127.0.0.1", timeoutMs = 300) {
  return new Promise((resolve) => {
    const socket = net.createConnection({ host, port });
    let settled = false;
    const finish = (occupied) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      resolve(occupied);
    };
    socket.setTimeout(timeoutMs);
    socket.once("connect", () => finish(true));
    socket.once("timeout", () => finish(false));
    socket.once("error", () => finish(false));
  });
}

function measureWebBundle() {
  const distDir = path.join(repoRoot, "apps", "web", "dist");
  const indexPath = path.join(distDir, "index.html");
  if (!existsSync(indexPath)) {
    throw new Error(
      "apps/web/dist/index.html が見つかりません。先に `pnpm --dir apps/web build` を実行してください。",
    );
  }
  const html = readFileSync(indexPath, "utf8");
  const assetPattern = /<(?:script|link)\b[^>]*?\b(?:src|href)="\/?(assets\/[^"]+\.(?:js|css))"/g;
  const assets = [...new Set([...html.matchAll(assetPattern)].map((m) => m[1]))];
  if (assets.length === 0) {
    throw new Error(
      "apps/web/dist/index.html に JS/CSS アセットが見つかりません（プレースホルダ HTML の可能性があります）。先に `pnpm --dir apps/web build` を実行してください。",
    );
  }
  const breakdown = [];
  let totalGzipBytes = 0;
  for (const asset of assets) {
    const filePath = path.join(distDir, asset);
    const raw = readFileSync(filePath);
    const gzipBytes = gzipSync(raw, { level: 9 }).length;
    totalGzipBytes += gzipBytes;
    breakdown.push({ asset, rawBytes: raw.length, gzipBytes });
  }
  return {
    indexExists: true,
    assetCount: assets.length,
    totalGzipBytes,
    totalGzipKb: Number((totalGzipBytes / 1024).toFixed(2)),
    thresholdKb: THRESHOLDS.webBundleKb,
    pass: totalGzipBytes < THRESHOLDS.webBundleKb * 1024,
    breakdown,
  };
}

function isPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function forceKillPid(pid) {
  if (!isPidAlive(pid)) return;
  try {
    if (process.platform === "win32") {
      spawnSync("taskkill", ["/PID", String(pid), "/T", "/F"], { stdio: "ignore" });
    } else {
      process.kill(pid, "SIGKILL");
    }
  } catch {
    // 既に終了済みなら無視。
  }
}

function getProcessMemory(pid) {
  if (process.platform === "win32") {
    const psCmd = `$p = Get-Process -Id ${pid} -ErrorAction Stop; "$($p.WorkingSet64),$($p.PrivateMemorySize64)"`;
    const res = spawnSync("powershell", ["-NoProfile", "-Command", psCmd], {
      encoding: "utf8",
    });
    if (res.error) {
      throw new Error(`Get-Process spawn failed for PID ${pid}: ${res.error.message}`);
    }
    if (res.status !== 0) {
      throw new Error(`Get-Process failed for PID ${pid}: ${(res.stderr ?? "").trim()}`);
    }
    const [wsStr, privStr] = (res.stdout ?? "").trim().split(",");
    const workingSetBytes = Number.parseInt(wsStr, 10);
    const privateBytes = Number.parseInt(privStr, 10);
    if (!Number.isFinite(workingSetBytes) || !Number.isFinite(privateBytes)) {
      throw new Error(`Unexpected memory output for PID ${pid}: ${(res.stdout ?? "").trim()}`);
    }
    return { rssBytes: workingSetBytes, privateBytes };
  }

  const res = spawnSync("ps", ["-o", "rss=", "-p", String(pid)], { encoding: "utf8" });
  if (res.error) {
    throw new Error(`ps spawn failed for PID ${pid}: ${res.error.message}`);
  }
  if (res.status !== 0) {
    throw new Error(`ps failed for PID ${pid}: ${(res.stderr ?? "").trim()}`);
  }
  const rssKb = Number.parseInt((res.stdout ?? "").trim(), 10);
  if (!Number.isFinite(rssKb)) {
    throw new Error(`Unexpected ps rss output for PID ${pid}: ${(res.stdout ?? "").trim()}`);
  }
  return { rssBytes: rssKb * 1024, privateBytes: null };
}

async function waitForDaemonReady(dataDir, child = null, timeoutMs = 10_000) {
  const daemonJsonPath = path.join(dataDir, "daemon.json");
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child && (child.exitCode !== null || child.signalCode !== null)) {
      throw new Error(
        `nexumd exited early before becoming ready (code=${child.exitCode}, signal=${child.signalCode})`,
      );
    }
    if (existsSync(daemonJsonPath)) {
      try {
        const info = JSON.parse(readFileSync(daemonJsonPath, "utf8"));
        const res = await fetch(`${info.http_url}/health`, {
          signal: AbortSignal.timeout(1000),
        });
        if (res.ok) {
          return info;
        }
      } catch {
        // 起動直後はリトライ。
      }
    }
    await sleep(30);
  }
  throw new Error(`timed out waiting for daemon.json and /health in ${dataDir}`);
}

async function shutdownDaemonRpc(info) {
  const token = readFileSync(info.token_path, "utf8").trim();
  const res = await fetch(`${info.http_url}/api/rpc`, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "system.shutdown",
    }),
    signal: AbortSignal.timeout(3000),
  });
  if (!res.ok) {
    throw new Error(`system.shutdown returned HTTP ${res.status}`);
  }
}

function waitForExit(child, timeoutMs = 5000) {
  return new Promise((resolve) => {
    if (child.exitCode !== null) {
      resolve(true);
      return;
    }
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        resolve(false);
      }
    }, timeoutMs);
    child.once("exit", () => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve(true);
      }
    });
  });
}

async function waitForPidExit(pid, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!isPidAlive(pid)) {
      return true;
    }
    await sleep(50);
  }
  return !isPidAlive(pid);
}

async function cleanupLingeringDaemonFromDir(dataDir) {
  const daemonJsonPath = path.join(dataDir, "daemon.json");
  if (!existsSync(daemonJsonPath)) return;
  let info;
  try {
    info = JSON.parse(readFileSync(daemonJsonPath, "utf8"));
  } catch {
    // 壊れた JSON 等は無視。
    return;
  }
  if (!info?.pid || !isPidAlive(info.pid)) return;
  try {
    await shutdownDaemonRpc(info);
  } catch {
    // RPC 失敗時は強制終了へフォールバック。
  }
  const exitedGracefully = await waitForPidExit(info.pid, 3000);
  if (!exitedGracefully) {
    forceKillPid(info.pid);
    const exitedForced = await waitForPidExit(info.pid, 2000);
    if (!exitedForced) {
      throw new Error(`nexumd PID ${info.pid} remained alive after cleanup in ${dataDir}`);
    }
  }
}

async function runSingleDaemonSample(nexumdBin, label) {
  const dataDir = mkdtempSync(path.join(os.tmpdir(), "nexum-bench-daemon-"));
  activeTempDirs.add(dataDir);
  const startedAt = Date.now();
  const child = spawn(nexumdBin, ["--data-dir", dataDir, "--port", "0"], {
    stdio: ["ignore", "ignore", "pipe"],
    windowsHide: true,
  });
  activeChildren.add(child);
  let stderr = "";
  child.stderr?.on("data", (chunk) => {
    stderr += chunk.toString("utf8");
  });

  try {
    const info = await waitForDaemonReady(dataDir, child);
    const readyMs = Date.now() - startedAt;
    await sleep(500);

    const mem = getProcessMemory(child.pid);
    const rssMb = Number(formatMb(mem.rssBytes).toFixed(2));
    const privateMb =
      mem.privateBytes !== null ? Number(formatMb(mem.privateBytes).toFixed(2)) : null;

    const privLabel = privateMb !== null ? `, private=${privateMb.toFixed(2)} MB` : "";
    console.log(`[${label}] ready=${readyMs} ms, rss=${rssMb.toFixed(2)} MB${privLabel}`);

    await shutdownDaemonRpc(info);
    const exited = await waitForExit(child, 5000);
    if (!exited) {
      forceKillPid(child.pid);
      await waitForExit(child, 2000);
    }
    if (isPidAlive(child.pid)) {
      throw new Error(`nexumd PID ${child.pid} remained alive after shutdown`);
    }

    return { rssMb, privateMb, readyMs };
  } catch (err) {
    forceKillPid(child.pid);
    await waitForExit(child, 2000);
    throw new Error(`${label} failed: ${err.message}${stderr ? ` (${stderr.trim()})` : ""}`);
  } finally {
    activeChildren.delete(child);
    try {
      await cleanupLingeringDaemonFromDir(dataDir);
    } finally {
      rmSync(dataDir, RM_OPTIONS);
      activeTempDirs.delete(dataDir);
    }
  }
}

async function runDaemonMemoryBench(nexumdBin, runs, warmup = 1) {
  const warmupRuns = [];
  for (let w = 1; w <= warmup; w += 1) {
    const sample = await runSingleDaemonSample(nexumdBin, `daemon warmup #${w}/${warmup}`);
    warmupRuns.push(sample);
  }

  const rssMbList = [];
  const privateMbList = [];
  const readyMsList = [];

  for (let i = 1; i <= runs; i += 1) {
    const sample = await runSingleDaemonSample(nexumdBin, `daemon #${i}/${runs}`);
    rssMbList.push(sample.rssMb);
    if (sample.privateMb !== null) privateMbList.push(sample.privateMb);
    readyMsList.push(sample.readyMs);
  }

  const rssAgg = aggregateBenchRuns({
    warmupRuns: warmupRuns.map((s) => s.rssMb),
    measuredRuns: rssMbList,
    threshold: THRESHOLDS.daemonRssMb,
  });
  const privateAgg =
    privateMbList.length > 0
      ? aggregateBenchRuns({
          warmupRuns: warmupRuns.map((s) => s.privateMb).filter((v) => v !== null),
          measuredRuns: privateMbList,
        })
      : null;
  const readyAgg = aggregateBenchRuns({
    warmupRuns: warmupRuns.map((s) => s.readyMs),
    measuredRuns: readyMsList,
  });

  return {
    warmupRuns,
    rssMb: rssAgg,
    privateMb: privateAgg,
    readyMs: readyAgg,
    thresholdMb: THRESHOLDS.daemonRssMb,
    pass: rssAgg.pass,
  };
}

async function runSingleDesktopSample(desktopBin, label) {
  const dataDir = mkdtempSync(path.join(os.tmpdir(), "nexum-bench-desktop-"));
  activeTempDirs.add(dataDir);
  let child = null;
  try {
    const report = await new Promise((resolve, reject) => {
      child = spawn(desktopBin, ["--bench-startup", "--data-dir", dataDir], {
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: false,
      });
      activeChildren.add(child);

      let stdout = "";
      let stderr = "";
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        forceKillPid(child.pid);
        reject(new Error(`nexum-desktop timed out after 30s (stderr=${stderr.trim()})`));
      }, 30_000);

      child.stdout.on("data", (chunk) => {
        stdout += chunk.toString("utf8");
      });
      child.stderr.on("data", (chunk) => {
        stderr += chunk.toString("utf8");
      });
      child.on("error", (err) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        reject(err);
      });
      child.on("close", (code) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (code !== 0) {
          reject(
            new Error(`nexum-desktop exited with code ${code}: stdout=${stdout.trim()} stderr=${stderr.trim()}`),
          );
          return;
        }
        const lines = stdout
          .split(/\r?\n/)
          .map((l) => l.trim())
          .filter(Boolean);
        const jsonLine = [...lines].reverse().find((l) => l.startsWith("{") && l.endsWith("}"));
        if (!jsonLine) {
          reject(
            new Error(`no JSON benchmark line found in stdout: ${JSON.stringify(stdout)} stderr=${JSON.stringify(stderr)}`),
          );
          return;
        }
        try {
          const parsed = JSON.parse(jsonLine);
          resolve(parsed);
        } catch (err) {
          reject(new Error(`invalid JSON line '${jsonLine}': ${err.message}`));
        }
      });
    });

    if (report.daemon_spawned !== true) {
      throw new Error(
        `${label}: expected daemon_spawned === true, got ${JSON.stringify(report.daemon_spawned)}`,
      );
    }
    if (report.webview_released !== true) {
      throw new Error(
        `${label}: expected webview_released === true, got ${JSON.stringify(report.webview_released)}`,
      );
    }
    for (const field of ["cold_start_ms", "warm_reopen_ms", "stage2_release_ms"]) {
      const value = report[field];
      if (typeof value !== "number" || !Number.isFinite(value) || value < 0) {
        throw new Error(
          `${label}: expected non-negative finite number for ${field}, got ${JSON.stringify(value)}`,
        );
      }
    }

    console.log(
      `[${label}] cold=${report.cold_start_ms} ms, warm=${report.warm_reopen_ms} ms, stage2_release=${report.stage2_release_ms} ms, daemon_spawned=${report.daemon_spawned}, webview_released=${report.webview_released}`,
    );
    await sleep(300);
    return {
      coldStartMs: report.cold_start_ms,
      warmReopenMs: report.warm_reopen_ms,
      stage2ReleaseMs: report.stage2_release_ms,
      daemonSpawned: true,
      webviewReleased: true,
    };
  } finally {
    if (child) {
      activeChildren.delete(child);
    }
    try {
      await cleanupLingeringDaemonFromDir(dataDir);
    } finally {
      rmSync(dataDir, RM_OPTIONS);
      activeTempDirs.delete(dataDir);
    }
  }
}

async function runDesktopStartupBench(desktopBin, runs, warmup = 1) {
  const warmupRuns = [];
  for (let w = 1; w <= warmup; w += 1) {
    const sample = await runSingleDesktopSample(desktopBin, `desktop warmup #${w}/${warmup}`);
    warmupRuns.push(sample);
  }

  const coldList = [];
  const warmList = [];
  const stage2ReleaseList = [];
  const spawnedList = [];
  const releasedList = [];

  for (let i = 1; i <= runs; i += 1) {
    const sample = await runSingleDesktopSample(desktopBin, `desktop #${i}/${runs}`);
    coldList.push(sample.coldStartMs);
    warmList.push(sample.warmReopenMs);
    stage2ReleaseList.push(sample.stage2ReleaseMs);
    spawnedList.push(sample.daemonSpawned);
    releasedList.push(sample.webviewReleased);
  }

  const coldAgg = aggregateBenchRuns({
    warmupRuns: warmupRuns.map((s) => s.coldStartMs),
    measuredRuns: coldList,
    threshold: THRESHOLDS.coldStartMs,
  });
  const warmAgg = aggregateBenchRuns({
    warmupRuns: warmupRuns.map((s) => s.warmReopenMs),
    measuredRuns: warmList,
    threshold: THRESHOLDS.warmReopenMs,
  });
  const stage2ReleaseAgg = aggregateBenchRuns({
    warmupRuns: warmupRuns.map((s) => s.stage2ReleaseMs),
    measuredRuns: stage2ReleaseList,
  });

  return {
    warmupRuns,
    coldStartMs: coldAgg,
    coldThresholdMs: THRESHOLDS.coldStartMs,
    coldTargetMs: THRESHOLDS.coldStartTargetMs,
    coldPass: coldAgg.pass,
    warmReopenMs: warmAgg,
    warmThresholdMs: THRESHOLDS.warmReopenMs,
    warmPass: warmAgg.pass,
    stage2ReleaseMs: stage2ReleaseAgg,
    daemonSpawned: spawnedList,
    webviewReleased: releasedList,
  };
}

function formatStatsLine(label, stats, unit, thresholdText, pass) {
  const status = pass ? "PASS" : "FAIL";
  const vals = stats.values.map((v) => (unit === "MB" ? v.toFixed(2) : String(v))).join(", ");
  const min = unit === "MB" ? stats.min.toFixed(2) : String(stats.min);
  const med = unit === "MB" ? stats.median.toFixed(2) : String(stats.median);
  const max = unit === "MB" ? stats.max.toFixed(2) : String(stats.max);
  return `${label}: min=${min} ${unit} / median=${med} ${unit} / max=${max} ${unit} (基準 ${thresholdText}) [${status}] | runs=[${vals}]`;
}

async function main() {
  const parsed = parseBenchArgs(process.argv.slice(2));
  if (parsed.help) {
    console.log(formatBenchUsage());
    process.exit(0);
  }

  const { mode, runs, warmup, jsonOut, assertThresholds } = parsed;
  const suffix = exeSuffix();
  const releaseDir = path.join(repoRoot, "target", "release");
  const nexumdBin = path.join(releaseDir, `nexumd${suffix}`);
  const desktopBin = path.join(releaseDir, `nexum-desktop${suffix}`);

  if (!existsSync(nexumdBin)) {
    throw new Error(
      `Release バイナリが見つかりません: target/release/nexumd${suffix}\n先に \`cargo build --release -p nexumd -p nexum-desktop\` を実行してください。`,
    );
  }
  if (mode === "full" && !existsSync(desktopBin)) {
    throw new Error(
      `Release バイナリが見つかりません: target/release/nexum-desktop${suffix}\n先に \`cargo build --release -p nexumd -p nexum-desktop\` を実行してください。`,
    );
  }

  const defaultPort = readDefaultDaemonPort();
  if (defaultPort !== null && (await isTcpPortOccupied(defaultPort))) {
    const msg = `既定デーモンポート ${defaultPort} (branding/brand.toml) が既に使用中です。既存の nexumd プロセスを確認してください。`;
    if (mode === "full") {
      throw new Error(msg);
    }
    console.warn(`警告: ${msg}`);
  }

  const webBundle = measureWebBundle();
  const binarySizes = {
    nexumdBytes: statSync(nexumdBin).size,
    nexumDesktopBytes: existsSync(desktopBin) ? statSync(desktopBin).size : null,
  };

  console.log("=== M0 / M6 起動時間・メモリ実測ベンチマーク ===");
  console.log(`mode=${mode}, runs=${runs}, warmup=${warmup}, platform=${process.platform}/${process.arch}`);
  console.log(`nexumd Release size: ${formatMb(binarySizes.nexumdBytes).toFixed(2)} MB (${binarySizes.nexumdBytes} bytes)`);
  if (binarySizes.nexumDesktopBytes !== null) {
    console.log(
      `nexum-desktop Release size: ${formatMb(binarySizes.nexumDesktopBytes).toFixed(2)} MB (${binarySizes.nexumDesktopBytes} bytes)`,
    );
  }
  console.log(
    `Web initial bundle gzip: ${webBundle.totalGzipKb.toFixed(2)} KB (${webBundle.totalGzipBytes} bytes, ${webBundle.assetCount} assets)`,
  );
  console.log("");

  const daemon = await runDaemonMemoryBench(nexumdBin, runs, warmup);
  const desktop = mode === "full" ? await runDesktopStartupBench(desktopBin, runs, warmup) : null;

  console.log("");
  console.log("=== 集計サマリ ===");
  console.log(
    formatStatsLine(
      "nexumd idle RSS",
      daemon.rssMb,
      "MB",
      `< ${THRESHOLDS.daemonRssMb} MB`,
      daemon.pass,
    ),
  );
  if (daemon.privateMb) {
    console.log(
      `nexumd idle Private: min=${daemon.privateMb.min.toFixed(2)} MB / median=${daemon.privateMb.median.toFixed(2)} MB / max=${daemon.privateMb.max.toFixed(2)} MB | runs=[${daemon.privateMb.values.map((v) => v.toFixed(2)).join(", ")}]`,
    );
  }
  if (desktop) {
    console.log(
      formatStatsLine(
        "Desktop cold start",
        desktop.coldStartMs,
        "ms",
        `< ${THRESHOLDS.coldStartMs} ms (目標 ${THRESHOLDS.coldStartTargetMs} ms)`,
        desktop.coldPass,
      ),
    );
    console.log(
      formatStatsLine(
        "Tray warm reopen",
        desktop.warmReopenMs,
        "ms",
        `< ${THRESHOLDS.warmReopenMs} ms`,
        desktop.warmPass,
      ),
    );
    console.log(
      `Stage 2 WebView release: min=${desktop.stage2ReleaseMs.min} ms / median=${desktop.stage2ReleaseMs.median} ms / max=${desktop.stage2ReleaseMs.max} ms (参考値, 全 Run 解放確認済) | runs=[${desktop.stage2ReleaseMs.values.join(", ")}]`,
    );
  }

  const rawOutput = {
    recordedAt: new Date().toISOString(),
    mode,
    runs,
    warmup,
    environment: {
      platform: process.platform,
      osType: os.type(),
      osRelease: os.release(),
      arch: process.arch,
      cpuCount: os.cpus().length,
      totalMemoryGb: Number((os.totalmem() / (1024 ** 3)).toFixed(1)),
      nodeVersion: process.version,
    },
    binarySizes,
    webBundle,
    daemon,
    desktop,
  };
  const output = sanitizeBenchReport(rawOutput, repoRoot);

  if (jsonOut) {
    mkdirSync(path.dirname(jsonOut), { recursive: true });
    writeFileSync(jsonOut, `${JSON.stringify(output, null, 2)}\n`, "utf8");
    console.log(`JSON 結果を出力しました: ${sanitizePathString(jsonOut, repoRoot)}`);
  }

  if (assertThresholds) {
    const failed = [];
    if (!webBundle.pass) {
      failed.push(`Web initial bundle gzip (${webBundle.totalGzipKb.toFixed(2)} KB >= ${THRESHOLDS.webBundleKb} KB)`);
    }
    if (!daemon.pass) {
      failed.push(`nexumd idle RSS (${daemon.rssMb.median.toFixed(2)} MB >= ${THRESHOLDS.daemonRssMb} MB)`);
    }
    if (desktop && !desktop.coldPass) {
      failed.push(`Desktop cold start (${desktop.coldStartMs.median} ms >= ${THRESHOLDS.coldStartMs} ms)`);
    }
    if (desktop && !desktop.warmPass) {
      failed.push(`Tray warm reopen (${desktop.warmReopenMs.median} ms >= ${THRESHOLDS.warmReopenMs} ms)`);
    }
    if (failed.length > 0) {
      throw new Error(`M0 基準未達: ${failed.join("; ")}`);
    }
  }
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  process.on("SIGINT", () => cleanupOnSignal("SIGINT"));
  process.on("SIGTERM", () => cleanupOnSignal("SIGTERM"));
  main().catch((err) => {
    console.error(`ベンチマークエラー: ${sanitizePathString(err.message, repoRoot)}`);
    process.exit(1);
  });
}

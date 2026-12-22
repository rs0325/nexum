#!/usr/bin/env node
// M6 リリースパッケージ生成・同梱自己監査・SHA256SUMS.txt 生成スクリプト。
// 純 Node.js 標準ライブラリのみを使用し、クロス OS で決定論的に動作する。
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { deflateRawSync } from "node:zlib";

const SIMVER_RE = /^\d+\.\d+(?:\.[1-9]\d*)?$/;

function toManifestVersion(simver) {
  return simver.split(".").length === 3 ? simver : `${simver}.0`;
}
const RFC3339_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/;
const STRICT_BASE64_RE = /^[A-Za-z0-9+/]+={0,2}$/;
const REQUIRED_ARCHIVE_NOTICES = ["LICENSE", "THIRD_PARTY_NOTICES.html"];
const DEFAULT_REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

export const RELEASE_TARGETS = Object.freeze({
  "x86_64-unknown-linux-gnu": Object.freeze({
    triple: "x86_64-unknown-linux-gnu",
    slug: "linux-x64",
    archive: "tar.gz",
    exeExt: "",
    updaterExt: ".deb",
    updaterPlatforms: Object.freeze(["linux-x86_64", "linux-x86_64-deb"]),
  }),
  "x86_64-pc-windows-msvc": Object.freeze({
    triple: "x86_64-pc-windows-msvc",
    slug: "windows-x64",
    archive: "zip",
    exeExt: ".exe",
    updaterExt: "-setup.exe",
    updaterPlatforms: Object.freeze(["windows-x86_64", "windows-x86_64-nsis"]),
  }),
  "aarch64-apple-darwin": Object.freeze({
    triple: "aarch64-apple-darwin",
    slug: "macos-arm64",
    archive: "tar.gz",
    exeExt: "",
    updaterExt: ".app.tar.gz",
    updaterPlatforms: Object.freeze(["darwin-aarch64", "darwin-aarch64-app"]),
  }),
  "x86_64-apple-darwin": Object.freeze({
    triple: "x86_64-apple-darwin",
    slug: "macos-x64",
    archive: "tar.gz",
    exeExt: "",
    updaterExt: ".app.tar.gz",
    updaterPlatforms: Object.freeze(["darwin-x86_64", "darwin-x86_64-app"]),
  }),
});

function stripTomlComment(line) {
  let inDouble = false;
  let inSingle = false;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (inDouble) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === "\"") {
        inDouble = false;
      }
    } else if (inSingle) {
      if (ch === "'") {
        inSingle = false;
      }
    } else if (ch === "\"") {
      inDouble = true;
    } else if (ch === "'") {
      inSingle = true;
    } else if (ch === "#") {
      return line.slice(0, i);
    }
  }
  return line;
}

function parseTomlStringValue(raw) {
  const trimmed = raw.trim();
  if (trimmed.startsWith("\"") && trimmed.endsWith("\"") && trimmed.length >= 2) {
    try {
      const parsed = JSON.parse(trimmed);
      return typeof parsed === "string" ? parsed : null;
    } catch {
      return null;
    }
  }
  if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
    const inner = trimmed.slice(1, -1);
    if (inner.includes("'")) {
      return null;
    }
    return inner;
  }
  return null;
}

function parseFlatTomlStrings(content) {
  const result = new Map();
  let inSection = false;
  for (const rawLine of content.split(/\r?\n/)) {
    const line = stripTomlComment(rawLine).trim();
    if (!line) continue;
    if (/^\[/.test(line)) {
      inSection = true;
      continue;
    }
    if (inSection) continue;
    const eqIndex = line.indexOf("=");
    if (eqIndex <= 0) continue;
    const key = line.slice(0, eqIndex).trim();
    const rawVal = line.slice(eqIndex + 1).trim();
    const parsed = parseTomlStringValue(rawVal);
    if (parsed !== null) {
      result.set(key, parsed);
    }
  }
  return result;
}

export function readBrandConfig(repoRoot, { required = false } = {}) {
  const brandPath = path.join(repoRoot, "branding", "brand.toml");
  if (!existsSync(brandPath)) {
    if (required) {
      throw new Error(`branding/brand.toml が見つかりません: ${brandPath}`);
    }
    return {
      appName: "Nexum",
      cliName: "nexum",
      bundleIdentifier: "dev.nexum.desktop",
      repoUrl: "",
    };
  }
  const fields = parseFlatTomlStrings(readFileSync(brandPath, "utf8"));
  const appName = (fields.get("app_name") ?? "").trim() || "Nexum";
  const cliName = (fields.get("cli_name") ?? "").trim() || "nexum";
  const bundleIdentifier = (fields.get("bundle_identifier") ?? "").trim() || "dev.nexum.desktop";
  const repoUrl = (fields.get("repo_url") ?? "").trim();
  return { appName, cliName, bundleIdentifier, repoUrl };
}

function updaterBundleName(cliName, version, targetInfo) {
  return `${cliName}-desktop-v${version}-${targetInfo.slug}${targetInfo.updaterExt}`;
}

function asciiCompare(a, b) {
  if (a < b) return -1;
  if (a > b) return 1;
  return 0;
}

export function resolveTarget(triple) {
  if (typeof triple !== "string" || !Object.prototype.hasOwnProperty.call(RELEASE_TARGETS, triple)) {
    const supported = Object.keys(RELEASE_TARGETS).join(", ");
    throw new Error(`未対応のターゲットです: ${String(triple)}（対応: ${supported}）`);
  }
  return RELEASE_TARGETS[triple];
}

export function readSimver(repoRoot) {
  const versionPath = path.join(repoRoot, "VERSION");
  if (!existsSync(versionPath)) {
    throw new Error(`VERSION ファイルが見つかりません: ${versionPath}`);
  }
  const raw = readFileSync(versionPath, "utf8").replace(/\r?\n$/, "");
  if (!SIMVER_RE.test(raw)) {
    throw new Error(
      `VERSION の形式が不正です: ${JSON.stringify(raw)}（期待形式: MAJOR.MINOR または MAJOR.MINOR.PATCH）`,
    );
  }
  return raw;
}

function requireFlagValue(argv, index, flag) {
  const value = argv[index];
  if (!value || value.startsWith("-")) {
    throw new Error(`${flag} オプションには値を指定してください。`);
  }
  return value;
}

export function parseArgs(argv, defaultRoot = DEFAULT_REPO_ROOT) {
  let mode = "package";
  let target = null;
  let outDir = null;
  let binDir = null;
  let bundleDir = null;
  let requireInstaller = false;
  let requireUpdaterSigs = false;
  let verifyMacosCodesign = false;
  let root = defaultRoot;
  let dir = null;
  let noticesSrc = null;
  let pubDate = null;
  let notes = null;
  let requireLatestJson = false;
  let help = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      help = true;
    } else if (arg === "--checksums-only") {
      mode = "checksums";
    } else if (arg === "--target") {
      target = requireFlagValue(argv, i + 1, "--target");
      i += 1;
    } else if (arg.startsWith("--target=")) {
      const val = arg.slice("--target=".length);
      if (!val) throw new Error("--target オプションには値を指定してください。");
      target = val;
    } else if (arg === "--out-dir") {
      outDir = path.resolve(requireFlagValue(argv, i + 1, "--out-dir"));
      i += 1;
    } else if (arg.startsWith("--out-dir=")) {
      const val = arg.slice("--out-dir=".length);
      if (!val) throw new Error("--out-dir オプションには値を指定してください。");
      outDir = path.resolve(val);
    } else if (arg === "--bin-dir") {
      binDir = path.resolve(requireFlagValue(argv, i + 1, "--bin-dir"));
      i += 1;
    } else if (arg.startsWith("--bin-dir=")) {
      const val = arg.slice("--bin-dir=".length);
      if (!val) throw new Error("--bin-dir オプションには値を指定してください。");
      binDir = path.resolve(val);
    } else if (arg === "--bundle-dir") {
      bundleDir = path.resolve(requireFlagValue(argv, i + 1, "--bundle-dir"));
      i += 1;
    } else if (arg.startsWith("--bundle-dir=")) {
      const val = arg.slice("--bundle-dir=".length);
      if (!val) throw new Error("--bundle-dir オプションには値を指定してください。");
      bundleDir = path.resolve(val);
    } else if (arg === "--require-installer") {
      requireInstaller = true;
    } else if (arg === "--require-updater-sigs") {
      requireUpdaterSigs = true;
    } else if (arg === "--verify-macos-codesign") {
      verifyMacosCodesign = true;
    } else if (arg === "--root") {
      root = path.resolve(requireFlagValue(argv, i + 1, "--root"));
      i += 1;
    } else if (arg.startsWith("--root=")) {
      const val = arg.slice("--root=".length);
      if (!val) throw new Error("--root オプションには値を指定してください。");
      root = path.resolve(val);
    } else if (arg === "--dir") {
      dir = path.resolve(requireFlagValue(argv, i + 1, "--dir"));
      i += 1;
    } else if (arg.startsWith("--dir=")) {
      const val = arg.slice("--dir=".length);
      if (!val) throw new Error("--dir オプションには値を指定してください。");
      dir = path.resolve(val);
    } else if (arg === "--notices-src") {
      noticesSrc = path.resolve(requireFlagValue(argv, i + 1, "--notices-src"));
      i += 1;
    } else if (arg.startsWith("--notices-src=")) {
      const val = arg.slice("--notices-src=".length);
      if (!val) throw new Error("--notices-src オプションには値を指定してください。");
      noticesSrc = path.resolve(val);
    } else if (arg === "--pub-date") {
      pubDate = requireFlagValue(argv, i + 1, "--pub-date");
      i += 1;
    } else if (arg.startsWith("--pub-date=")) {
      const val = arg.slice("--pub-date=".length);
      if (!val) throw new Error("--pub-date オプションには値を指定してください。");
      pubDate = val;
    } else if (arg === "--notes") {
      const val = argv[i + 1];
      if (val === undefined || val === "") {
        throw new Error("--notes オプションには値を指定してください。");
      }
      notes = val;
      i += 1;
    } else if (arg.startsWith("--notes=")) {
      const val = arg.slice("--notes=".length);
      if (!val) throw new Error("--notes オプションには値を指定してください。");
      notes = val;
    } else if (arg === "--require-latest-json") {
      requireLatestJson = true;
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }

  if (help) {
    return { help: true, mode };
  }

  if (mode === "checksums") {
    if (!dir) {
      throw new Error("--checksums-only モードでは --dir <distDir> の指定が必須です。");
    }
    if (
      target ||
      outDir ||
      binDir ||
      bundleDir ||
      requireInstaller ||
      requireUpdaterSigs ||
      verifyMacosCodesign
    ) {
      throw new Error(
        "--checksums-only モードでは --target / --out-dir / --bin-dir / --bundle-dir / --require-installer / --require-updater-sigs / --verify-macos-codesign は併用できません。",
      );
    }
    return { help: false, mode, dir, noticesSrc, root, pubDate, notes, requireLatestJson };
  }

  if (!target) {
    throw new Error("--target <triple> の指定が必須です。");
  }
  resolveTarget(target);
  if (!outDir) {
    throw new Error("--out-dir <dir> の指定が必須です。");
  }
  if (!binDir) {
    throw new Error("--bin-dir <dir> の指定が必須です。");
  }
  if (dir || noticesSrc || pubDate || notes || requireLatestJson) {
    throw new Error(
      "パッケージ生成モードでは --dir / --notices-src / --pub-date / --notes / --require-latest-json は使用できません。",
    );
  }

  return {
    help: false,
    mode,
    target,
    outDir,
    binDir,
    bundleDir,
    requireInstaller,
    requireUpdaterSigs,
    verifyMacosCodesign,
    root,
  };
}

// ---------------------------------------------------------------------------
// 純 Node.js ZIP 生成・Central Directory パーサ（クロス OS 決定論実装）
// ---------------------------------------------------------------------------

const CRC32_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i += 1) {
    let c = i;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32(buffer) {
  let crc = 0xffffffff;
  for (let i = 0; i < buffer.length; i += 1) {
    crc = CRC32_TABLE[(crc ^ buffer[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function collectFilesRecursive(baseDir, relPrefix) {
  const entries = readdirSync(baseDir, { withFileTypes: true });
  entries.sort((a, b) => asciiCompare(a.name, b.name));
  const files = [];
  for (const entry of entries) {
    const absPath = path.join(baseDir, entry.name);
    const relPath = relPrefix ? `${relPrefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) {
      files.push(...collectFilesRecursive(absPath, relPath));
    } else if (entry.isFile()) {
      files.push({ absPath, relPath });
    }
  }
  return files;
}

export function createZipArchive(archivePath, stageParent, stem) {
  const rootDir = path.join(stageParent, stem);
  const files = collectFilesRecursive(rootDir, stem);
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  // 固定 DOS 日時（2026-01-01 00:00:00）を使用して決定論的な ZIP を生成する。
  const dosTime = 0;
  const dosDate = ((2026 - 1980) << 9) | (1 << 5) | 1;

  for (const file of files) {
    const nameBuf = Buffer.from(file.relPath.replace(/\\/g, "/"), "utf8");
    const rawData = readFileSync(file.absPath);
    const fileMode = statSync(file.absPath).mode;
    const isExecutable =
      file.relPath.toLowerCase().endsWith(".exe") || (fileMode & 0o111) !== 0;
    const unixMode = isExecutable ? 0o100755 : 0o100644;
    const externalAttrs = ((unixMode << 16) | 0x20) >>> 0;
    const compressedData = deflateRawSync(rawData, { level: 9 });
    const checksum = crc32(rawData);

    const localHeader = Buffer.alloc(30);
    localHeader.writeUInt32LE(0x04034b50, 0); // Local file header signature
    localHeader.writeUInt16LE(20, 4); // Version needed to extract (2.0)
    localHeader.writeUInt16LE(0x0800, 6); // UTF-8 filename flag
    localHeader.writeUInt16LE(8, 8); // Compression method: deflate
    localHeader.writeUInt16LE(dosTime, 10);
    localHeader.writeUInt16LE(dosDate, 12);
    localHeader.writeUInt32LE(checksum, 14);
    localHeader.writeUInt32LE(compressedData.length, 18);
    localHeader.writeUInt32LE(rawData.length, 22);
    localHeader.writeUInt16LE(nameBuf.length, 26);
    localHeader.writeUInt16LE(0, 28); // Extra field length

    localParts.push(localHeader, nameBuf, compressedData);

    const centralHeader = Buffer.alloc(46);
    centralHeader.writeUInt32LE(0x02014b50, 0); // Central file header signature
    centralHeader.writeUInt16LE((3 << 8) | 20, 4); // Version made by (Unix, 2.0)
    centralHeader.writeUInt16LE(20, 6); // Version needed
    centralHeader.writeUInt16LE(0x0800, 8); // UTF-8 filename flag
    centralHeader.writeUInt16LE(8, 10); // Compression method: deflate
    centralHeader.writeUInt16LE(dosTime, 12);
    centralHeader.writeUInt16LE(dosDate, 14);
    centralHeader.writeUInt32LE(checksum, 16);
    centralHeader.writeUInt32LE(compressedData.length, 20);
    centralHeader.writeUInt32LE(rawData.length, 24);
    centralHeader.writeUInt16LE(nameBuf.length, 28);
    centralHeader.writeUInt16LE(0, 30); // Extra field length
    centralHeader.writeUInt16LE(0, 32); // File comment length
    centralHeader.writeUInt16LE(0, 34); // Disk number start
    centralHeader.writeUInt16LE(0, 36); // Internal file attributes
    centralHeader.writeUInt32LE(externalAttrs, 38); // External file attributes (Unix mode + DOS archive)
    centralHeader.writeUInt32LE(offset, 42); // Relative offset of local header

    centralParts.push(centralHeader, nameBuf);
    offset += localHeader.length + nameBuf.length + compressedData.length;
  }

  const centralDirBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0); // End of central dir signature
  eocd.writeUInt16LE(0, 4); // Number of this disk
  eocd.writeUInt16LE(0, 6); // Disk where central directory starts
  eocd.writeUInt16LE(files.length, 8); // Entries on this disk
  eocd.writeUInt16LE(files.length, 10); // Total entries
  eocd.writeUInt32LE(centralDirBuf.length, 12); // Size of central directory
  eocd.writeUInt32LE(offset, 16); // Offset of start of central directory
  eocd.writeUInt16LE(0, 20); // Comment length

  mkdirSync(path.dirname(archivePath), { recursive: true });
  writeFileSync(archivePath, Buffer.concat([...localParts, centralDirBuf, eocd]));
}

export function listZipEntries(archivePath) {
  const buf = readFileSync(archivePath);
  if (buf.length < 22) {
    throw new Error(`ZIP アーカイブが壊れています（サイズ不足）: ${archivePath}`);
  }

  const minEocdOffset = Math.max(0, buf.length - 22 - 65535);
  let eocdOffset = -1;
  for (let i = buf.length - 22; i >= minEocdOffset; i -= 1) {
    if (buf.readUInt32LE(i) === 0x06054b50) {
      const commentLen = buf.readUInt16LE(i + 20);
      if (i + 22 + commentLen === buf.length) {
        eocdOffset = i;
        break;
      }
    }
  }
  if (eocdOffset === -1) {
    throw new Error(`ZIP の End of Central Directory が見つかりません: ${archivePath}`);
  }

  const totalEntries = buf.readUInt16LE(eocdOffset + 10);
  const cdSize = buf.readUInt32LE(eocdOffset + 12);
  const cdOffset = buf.readUInt32LE(eocdOffset + 16);
  if (cdOffset + cdSize > eocdOffset) {
    throw new Error(`ZIP の Central Directory 範囲が不正です: ${archivePath}`);
  }

  const entries = [];
  let cursor = cdOffset;
  for (let i = 0; i < totalEntries; i += 1) {
    if (cursor + 46 > buf.length || buf.readUInt32LE(cursor) !== 0x02014b50) {
      throw new Error(`ZIP の Central Directory ヘッダが不正です: ${archivePath}`);
    }
    const nameLen = buf.readUInt16LE(cursor + 28);
    const extraLen = buf.readUInt16LE(cursor + 30);
    const commentLen = buf.readUInt16LE(cursor + 32);
    const nameStart = cursor + 46;
    const nameEnd = nameStart + nameLen;
    if (nameEnd > buf.length) {
      throw new Error(`ZIP エントリ名が範囲外です: ${archivePath}`);
    }
    entries.push(buf.subarray(nameStart, nameEnd).toString("utf8"));
    cursor = nameEnd + extraLen + commentLen;
  }

  return entries;
}

export function createTarGzArchive(archivePath, stageParent, stem) {
  mkdirSync(path.dirname(archivePath), { recursive: true });
  execFileSync("tar", ["-czf", archivePath, "-C", stageParent, stem], {
    stdio: ["ignore", "pipe", "pipe"],
    env: { ...process.env, COPYFILE_DISABLE: "1" },
  });
}

export function listTarGzEntries(archivePath) {
  const stdout = execFileSync("tar", ["-tzf", archivePath], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  return stdout
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

export function listArchiveEntries(archivePath) {
  if (archivePath.endsWith(".zip")) {
    return listZipEntries(archivePath);
  }
  if (archivePath.endsWith(".tar.gz")) {
    return listTarGzEntries(archivePath);
  }
  throw new Error(`未対応のアーカイブ拡張子です: ${archivePath}`);
}

/**
 * 生成済みアーカイブに LICENSE と THIRD_PARTY_NOTICES.html が同梱され、
 * かつ絶対パスや親ディレクトリ参照が含まれないことを自己監査する。
 */
export function auditArchive(archivePath, requiredFiles = REQUIRED_ARCHIVE_NOTICES) {
  const entries = listArchiveEntries(archivePath);
  if (entries.length === 0) {
    throw new Error(`アーカイブが空です: ${path.basename(archivePath)}`);
  }

  const normalizedEntries = entries.map((raw) => raw.replace(/\\/g, "/").replace(/^\.\//, ""));
  for (const entry of normalizedEntries) {
    if (entry.startsWith("/") || /^[A-Za-z]:/.test(entry)) {
      throw new Error(`アーカイブに絶対パスエントリが含まれています (${path.basename(archivePath)}): ${entry}`);
    }
    const segments = entry.split("/").filter(Boolean);
    if (segments.includes("..")) {
      throw new Error(`アーカイブに親ディレクトリ参照が含まれています (${path.basename(archivePath)}): ${entry}`);
    }
  }

  const missing = [];
  for (const reqFile of requiredFiles) {
    const found = normalizedEntries.some(
      (entry) => entry === reqFile || entry.endsWith(`/${reqFile}`),
    );
    if (!found) {
      missing.push(reqFile);
    }
  }

  if (missing.length > 0) {
    throw new Error(
      `アーカイブ自己監査失敗 (${path.basename(archivePath)}): 必須ファイルが欠落しています: ${missing.join(", ")}`,
    );
  }

  return { ok: true, entryCount: entries.length, entries: normalizedEntries };
}

function buildStagedArchive({ archiveType, outPath, stem, files }) {
  const tmpParent = mkdtempSync(path.join(os.tmpdir(), "nexum-pkg-stage-"));
  try {
    const stageDir = path.join(tmpParent, stem);
    mkdirSync(stageDir, { recursive: true });
    for (const file of files) {
      if (!existsSync(file.src)) {
        throw new Error(`同梱必須ファイルが見つかりません: ${file.label} (${file.src})`);
      }
      const dst = path.join(stageDir, file.destName);
      mkdirSync(path.dirname(dst), { recursive: true });
      copyFileSync(file.src, dst);
    }

    if (archiveType === "zip") {
      createZipArchive(outPath, tmpParent, stem);
    } else if (archiveType === "tar.gz") {
      createTarGzArchive(outPath, tmpParent, stem);
    } else {
      throw new Error(`未対応のアーカイブ形式です: ${archiveType}`);
    }
  } finally {
    rmSync(tmpParent, { recursive: true, force: true });
  }

  const audit = auditArchive(outPath);
  return { outPath, audit };
}

function walkFiles(dir) {
  if (!existsSync(dir)) return [];
  const results = [];
  const entries = readdirSync(dir, { withFileTypes: true });
  entries.sort((a, b) => asciiCompare(a.name, b.name));
  for (const entry of entries) {
    const abs = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...walkFiles(abs));
    } else if (entry.isFile()) {
      results.push(abs);
    }
  }
  return results;
}

export function classifyBundleFile(absPath, version, slug, cliName = "nexum") {
  const lower = path.basename(absPath).toLowerCase();
  const normalized = absPath.replace(/\\/g, "/").toLowerCase();
  const prefix = `${cliName}-desktop-v${version}-${slug}`;

  if (lower.endsWith(".app.tar.gz.sig")) {
    return {
      file: `${prefix}.app.tar.gz.sig`,
      kind: "updater-sig",
      pairedBundle: `${prefix}.app.tar.gz`,
    };
  }
  if (lower.endsWith(".deb.sig")) {
    return {
      file: `${prefix}.deb.sig`,
      kind: "updater-sig",
      pairedBundle: `${prefix}.deb`,
    };
  }
  if (lower.endsWith(".appimage.sig")) {
    return {
      file: `${prefix}.AppImage.sig`,
      kind: "updater-sig",
      pairedBundle: `${prefix}.AppImage`,
    };
  }
  if (lower.endsWith(".msi.sig")) {
    return {
      file: `${prefix}.msi.sig`,
      kind: "updater-sig",
      pairedBundle: `${prefix}.msi`,
    };
  }
  if (lower.endsWith(".exe.sig") && (normalized.includes("/nsis/") || lower.includes("setup"))) {
    return {
      file: `${prefix}-setup.exe.sig`,
      kind: "updater-sig",
      pairedBundle: `${prefix}-setup.exe`,
    };
  }

  if (lower.endsWith(".app.tar.gz")) {
    return { file: `${prefix}.app.tar.gz`, kind: "installer" };
  }
  if (lower.endsWith(".dmg")) {
    return { file: `${prefix}.dmg`, kind: "installer" };
  }
  if (lower.endsWith(".deb")) {
    return { file: `${prefix}.deb`, kind: "installer" };
  }
  if (lower.endsWith(".appimage")) {
    return { file: `${prefix}.AppImage`, kind: "installer" };
  }
  if (lower.endsWith(".msi")) {
    return { file: `${prefix}.msi`, kind: "installer" };
  }
  if (lower.endsWith(".exe") && (normalized.includes("/nsis/") || lower.includes("setup"))) {
    return { file: `${prefix}-setup.exe`, kind: "installer" };
  }
  return null;
}

function defaultRunCommand(command, args) {
  const res = spawnSync(command, args, {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  return {
    status: res.status ?? (res.error ? 1 : 0),
    stdout: res.stdout ?? "",
    stderr: res.stderr ?? "",
    error: res.error ?? null,
  };
}

function formatCommandFailure(res) {
  const parts = [];
  if (res.error) parts.push(res.error.message);
  if (typeof res.stderr === "string" && res.stderr.trim()) parts.push(res.stderr.trim());
  if (typeof res.stdout === "string" && res.stdout.trim()) parts.push(res.stdout.trim());
  return parts.join(" | ") || `exit=${res.status}`;
}

function findAppBundleInDir(dir, { allowNested = false } = {}) {
  if (!existsSync(dir) || !statSync(dir).isDirectory()) return null;
  const entries = readdirSync(dir, { withFileTypes: true });
  entries.sort((a, b) => asciiCompare(a.name, b.name));
  for (const entry of entries) {
    if (entry.isDirectory() && entry.name.endsWith(".app")) {
      return path.join(dir, entry.name);
    }
  }
  if (allowNested) {
    for (const entry of entries) {
      if (entry.isDirectory()) {
        const nested = findAppBundleInDir(path.join(dir, entry.name), { allowNested: false });
        if (nested) return nested;
      }
    }
  }
  return null;
}

/**
 * macOS .app バンドルのコード署名封緘状態（CodeResources・codesign verify・codesign -dv）を自己監査する。
 */
export function verifyMacosAppBundleCodesign(
  appPath,
  { expectedIdentifier, label = path.basename(appPath), runCommand = defaultRunCommand } = {},
) {
  if (!existsSync(appPath) || !statSync(appPath).isDirectory()) {
    throw new Error(`macOS 署名検証失敗 (${label}): .app バンドルが存在しません: ${appPath}`);
  }

  const codeResourcesPath = path.join(appPath, "Contents", "_CodeSignature", "CodeResources");
  if (!existsSync(codeResourcesPath) || !statSync(codeResourcesPath).isFile()) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): Contents/_CodeSignature/CodeResources が存在しません。`,
    );
  }

  const verifyRes = runCommand("codesign", [
    "--verify",
    "--deep",
    "--strict",
    "--verbose=2",
    appPath,
  ]);
  if (verifyRes.error || verifyRes.status !== 0) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): codesign --verify --deep --strict が失敗しました: ${formatCommandFailure(verifyRes)}`,
    );
  }

  const infoRes = runCommand("codesign", ["-dv", appPath]);
  if (infoRes.error || infoRes.status !== 0) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): codesign -dv が失敗しました: ${formatCommandFailure(infoRes)}`,
    );
  }

  const infoText = [infoRes.stdout, infoRes.stderr].filter(Boolean).join("\n");
  const idMatch = /^Identifier=(.+)$/m.exec(infoText);
  const actualIdentifier = idMatch ? idMatch[1].trim() : null;
  if (!actualIdentifier) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): codesign -dv 出力から Identifier を取得できません。`,
    );
  }
  if (expectedIdentifier && actualIdentifier !== expectedIdentifier) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): Identifier が一致しません (${actualIdentifier} != ${expectedIdentifier})`,
    );
  }
  if (/^Info\.plist=not bound$/m.test(infoText) || infoText.includes("Info.plist=not bound")) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): Info.plist が署名にバインドされていません (Info.plist=not bound)。`,
    );
  }
  if (/\blinker-signed\b/i.test(infoText)) {
    throw new Error(
      `macOS 署名検証失敗 (${label}): リンカ仮署名 (linker-signed) のみの状態です。バンドル署名が必要です。`,
    );
  }

  return { appPath, identifier: actualIdentifier };
}

/**
 * macOS リリース成果物（<bundleDir>/macos/<App>.app・収集済み .app.tar.gz・収集済み .dmg）の
 * コード署名封緘状態を一貫検証する。
 */
export function verifyMacosReleaseCodesign({
  target,
  bundleDir,
  outDir,
  collectedFiles = [],
  expectedIdentifier,
  runCommand = defaultRunCommand,
}) {
  const targetInfo = resolveTarget(target);
  if (!targetInfo.slug.startsWith("macos-")) {
    throw new Error(
      `--verify-macos-codesign は macOS ターゲット専用です（指定: ${targetInfo.triple}）。`,
    );
  }
  if (!bundleDir || !existsSync(bundleDir)) {
    throw new Error(
      `--verify-macos-codesign が指定されていますが、有効な --bundle-dir がありません: ${String(bundleDir)}`,
    );
  }

  // 1. <bundleDir>/macos/<App>.app
  const macosBundleDir = path.join(bundleDir, "macos");
  const appPath = findAppBundleInDir(macosBundleDir);
  if (!appPath) {
    throw new Error(
      `--verify-macos-codesign 検証失敗: ${macosBundleDir} に .app バンドルが見つかりません。`,
    );
  }
  verifyMacosAppBundleCodesign(appPath, {
    expectedIdentifier,
    label: path.basename(appPath),
    runCommand,
  });

  // 2. 収集済み .app.tar.gz を一時展開して検証
  const verifiedTarGz = [];
  const tarGzFiles = collectedFiles.filter((file) => file.endsWith(".app.tar.gz")).sort(asciiCompare);
  for (const file of tarGzFiles) {
    const tarGzPath = path.join(outDir, file);
    const tmpDir = mkdtempSync(path.join(os.tmpdir(), "nexum-codesign-tar-"));
    try {
      const extractRes = runCommand("tar", ["-xzf", tarGzPath, "-C", tmpDir]);
      if (extractRes.error || extractRes.status !== 0) {
        throw new Error(
          `macOS 署名検証失敗 (${file}): .app.tar.gz の展開に失敗しました: ${formatCommandFailure(extractRes)}`,
        );
      }
      const extractedApp = findAppBundleInDir(tmpDir, { allowNested: true });
      if (!extractedApp) {
        throw new Error(
          `macOS 署名検証失敗 (${file}): 展開したアーカイブ内に .app バンドルが見つかりません。`,
        );
      }
      verifyMacosAppBundleCodesign(extractedApp, {
        expectedIdentifier,
        label: `${file} -> ${path.basename(extractedApp)}`,
        runCommand,
      });
      verifiedTarGz.push(file);
    } finally {
      rmSync(tmpDir, { recursive: true, force: true });
    }
  }

  // 3. 収集済み .dmg を読み取り専用一時マウントして検証（終了時は確実にデタッチ）
  const verifiedDmg = [];
  const dmgFiles = collectedFiles.filter((file) => file.endsWith(".dmg")).sort(asciiCompare);
  for (const file of dmgFiles) {
    const dmgPath = path.join(outDir, file);
    const mountPoint = mkdtempSync(path.join(os.tmpdir(), "nexum-codesign-dmg-"));
    let attached = false;
    try {
      const attachRes = runCommand("hdiutil", [
        "attach",
        dmgPath,
        "-readonly",
        "-nobrowse",
        "-noverify",
        "-noautoopen",
        "-mountpoint",
        mountPoint,
      ]);
      if (attachRes.error || attachRes.status !== 0) {
        throw new Error(
          `macOS 署名検証失敗 (${file}): .dmg のマウントに失敗しました: ${formatCommandFailure(attachRes)}`,
        );
      }
      attached = true;
      const mountedApp = findAppBundleInDir(mountPoint);
      if (!mountedApp) {
        throw new Error(
          `macOS 署名検証失敗 (${file}): マウントした .dmg 内に .app バンドルが見つかりません。`,
        );
      }
      verifyMacosAppBundleCodesign(mountedApp, {
        expectedIdentifier,
        label: `${file} -> ${path.basename(mountedApp)}`,
        runCommand,
      });
      verifiedDmg.push(file);
    } finally {
      if (attached) {
        const detachRes = runCommand("hdiutil", ["detach", mountPoint]);
        if (detachRes.error || detachRes.status !== 0) {
          runCommand("hdiutil", ["detach", "-force", mountPoint]);
        }
      }
      rmSync(mountPoint, { recursive: true, force: true });
    }
  }

  return { appPath, verifiedTarGz, verifiedDmg };
}

/**
 * モード A: ターゲット別の配布アーカイブおよび Tauri バンドルを収集・生成・自己監査する。
 */
export function packageReleaseTarget({
  target,
  outDir,
  binDir,
  bundleDir = null,
  requireInstaller = false,
  requireUpdaterSigs = false,
  verifyMacosCodesign = false,
  runCommand = defaultRunCommand,
  root,
}) {
  const targetInfo = resolveTarget(target);
  const version = readSimver(root);
  const brand = readBrandConfig(root);
  mkdirSync(outDir, { recursive: true });

  const created = [];
  const nexumdName = `nexumd${targetInfo.exeExt}`;
  const nexumCliName = `nexum${targetInfo.exeExt}`;
  const desktopName = `nexum-desktop${targetInfo.exeExt}`;

  const nexumdPath = path.join(binDir, nexumdName);
  const nexumCliPath = path.join(binDir, nexumCliName);
  const desktopPath = path.join(binDir, desktopName);

  const licensePath = path.join(root, "LICENSE");
  const noticesPath = path.join(root, "THIRD_PARTY_NOTICES.html");
  const readmePath = path.join(root, "README.md");
  const readmeEnPath = path.join(root, "README.en.md");

  // 1. スタンドアロン デーモン（+ 存在すれば CLI）アーカイブ
  const standaloneStem = `${brand.cliName}-v${version}-${targetInfo.slug}`;
  const standaloneArchive = path.join(outDir, `${standaloneStem}.${targetInfo.archive}`);
  const standaloneFiles = [
    { src: nexumdPath, destName: nexumdName, label: nexumdName },
    { src: licensePath, destName: "LICENSE", label: "LICENSE" },
    { src: noticesPath, destName: "THIRD_PARTY_NOTICES.html", label: "THIRD_PARTY_NOTICES.html" },
    { src: readmePath, destName: "README.md", label: "README.md" },
    { src: readmeEnPath, destName: "README.en.md", label: "README.en.md" },
  ];
  if (existsSync(nexumCliPath)) {
    standaloneFiles.splice(1, 0, {
      src: nexumCliPath,
      destName: nexumCliName,
      label: nexumCliName,
    });
  }

  const standaloneResult = buildStagedArchive({
    archiveType: targetInfo.archive,
    outPath: standaloneArchive,
    stem: standaloneStem,
    files: standaloneFiles,
  });
  created.push({
    kind: "standalone",
    file: path.basename(standaloneResult.outPath),
    entryCount: standaloneResult.audit.entryCount,
  });

  // 2. デスクトップポータブルアーカイブ（nexum-desktop バイナリ存在時）
  if (existsSync(desktopPath)) {
    const portableStem =
      targetInfo.slug === "linux-x64"
        ? `${brand.cliName}-desktop-v${version}-linux-x64`
        : `${brand.cliName}-desktop-v${version}-${targetInfo.slug}-portable`;
    const portableArchive = path.join(outDir, `${portableStem}.${targetInfo.archive}`);
    const portableFiles = [
      { src: desktopPath, destName: desktopName, label: desktopName },
      { src: nexumdPath, destName: nexumdName, label: nexumdName },
      { src: licensePath, destName: "LICENSE", label: "LICENSE" },
      { src: noticesPath, destName: "THIRD_PARTY_NOTICES.html", label: "THIRD_PARTY_NOTICES.html" },
    ];
    if (existsSync(nexumCliPath)) {
      portableFiles.splice(2, 0, {
        src: nexumCliPath,
        destName: nexumCliName,
        label: nexumCliName,
      });
    }

    const portableResult = buildStagedArchive({
      archiveType: targetInfo.archive,
      outPath: portableArchive,
      stem: portableStem,
      files: portableFiles,
    });
    created.push({
      kind: "desktop-portable",
      file: path.basename(portableResult.outPath),
      entryCount: portableResult.audit.entryCount,
    });
  }

  // 3. Tauri インストーラ / バンドル・アップデータ署名 (.sig) 収集（--bundle-dir 指定時）
  let installerCount = 0;
  const seenDest = new Set();
  const collectedSigs = [];
  const expectedSemver = toManifestVersion(version);
  if (bundleDir && existsSync(bundleDir)) {
    const bundleFiles = walkFiles(bundleDir);
    for (const absPath of bundleFiles) {
      const classified = classifyBundleFile(absPath, version, targetInfo.slug, brand.cliName);
      if (!classified || seenDest.has(classified.file)) continue;
      if (classified.kind === "updater-sig") {
        // 対応する本体バンドルが同一ディレクトリに存在することを確認し、ペアリングを保証する。
        const expectedSrcBundle = absPath.slice(0, -".sig".length);
        if (!existsSync(expectedSrcBundle)) {
          throw new Error(
            `アップデータ署名に対応する本体バンドルが見つかりません: ${path.basename(absPath)}`,
          );
        }
        // Mode B (checksums) を待たず収集時点で Minisign フォーマット・バージョンを早期監査する。
        const sigRaw = readFileSync(absPath, "utf8");
        auditMinisignSignature(sigRaw, expectedSemver, classified.file);
        collectedSigs.push(classified);
      } else {
        installerCount += 1;
      }
      seenDest.add(classified.file);
      const dst = path.join(outDir, classified.file);
      copyFileSync(absPath, dst);
      created.push({
        kind: classified.kind,
        file: classified.file,
        entryCount: null,
      });
    }
  }
  for (const sigInfo of collectedSigs) {
    if (!seenDest.has(sigInfo.pairedBundle)) {
      throw new Error(
        `アップデータ署名 (${sigInfo.file}) に対応する正規化バンドル (${sigInfo.pairedBundle}) が収集されていません。`,
      );
    }
  }
  if (bundleDir && requireInstaller && installerCount === 0) {
    throw new Error(
      `--require-installer が指定されていますが、対象インストーラが 0 件でした: ${bundleDir}`,
    );
  }
  if (requireUpdaterSigs) {
    if (!bundleDir || !existsSync(bundleDir)) {
      throw new Error(
        `--require-updater-sigs が指定されていますが、有効な --bundle-dir がありません: ${String(bundleDir)}`,
      );
    }
    const expectedBundle = updaterBundleName(brand.cliName, version, targetInfo);
    const expectedSig = `${expectedBundle}.sig`;
    const missing = [];
    if (!seenDest.has(expectedBundle)) missing.push(expectedBundle);
    if (!seenDest.has(expectedSig)) missing.push(expectedSig);
    if (missing.length > 0) {
      throw new Error(
        `--require-updater-sigs 検証失敗 (${targetInfo.slug}): 必須アップデータ成果物が不足しています: ${missing.join(", ")}`,
      );
    }
  }
  if (verifyMacosCodesign) {
    verifyMacosReleaseCodesign({
      target,
      bundleDir,
      outDir,
      collectedFiles: [...seenDest].sort(asciiCompare),
      expectedIdentifier: brand.bundleIdentifier,
      runCommand,
    });
  }

  return {
    version,
    target: targetInfo,
    outDir,
    created,
  };
}

export function sha256File(filePath) {
  const hash = createHash("sha256");
  hash.update(readFileSync(filePath));
  return hash.digest("hex");
}

export function validateChecksumFileName(name) {
  if (
    typeof name !== "string" ||
    name.length === 0 ||
    /[\r\n/\\\x00-\x1f\x7f]/.test(name) ||
    name !== name.trim()
  ) {
    throw new Error(
      `チェックサム対象ファイル名が不正です（制御文字・パス区切り・前後空白は不可）: ${JSON.stringify(name)}`,
    );
  }
}

function isStrictBase64(text) {
  if (typeof text !== "string" || text.length === 0 || text.length % 4 !== 0) {
    return false;
  }
  if (!STRICT_BASE64_RE.test(text)) {
    return false;
  }
  const decoded = Buffer.from(text, "base64");
  return decoded.length > 0 && decoded.toString("base64") === text;
}

/**
 * Minisign 署名ファイル (.sig) のフォーマットおよび署名内バージョンを自己監査する。
 */
export function auditMinisignSignature(sigText, expectedSemver, fileLabel = "signature") {
  if (typeof sigText !== "string") {
    throw new Error(`Minisign 署名フォーマット不正 (${fileLabel}): 文字列ではありません。`);
  }
  const trimmed = sigText.trim();
  if (!isStrictBase64(trimmed)) {
    throw new Error(`Minisign 署名フォーマット不正 (${fileLabel}): Base64 デコードできません。`);
  }
  const decodedBuf = Buffer.from(trimmed, "base64");
  const decodedUtf8 = decodedBuf.toString("utf8");
  if (!Buffer.from(decodedUtf8, "utf8").equals(decodedBuf)) {
    throw new Error(
      `Minisign 署名フォーマット不正 (${fileLabel}): デコード結果が有効な UTF-8 ではありません。`,
    );
  }

  const lines = decodedUtf8.replace(/\r?\n$/, "").split(/\r?\n/);
  if (lines.length !== 4) {
    throw new Error(
      `Minisign 署名フォーマット不正 (${fileLabel}): 4 行構成である必要があります（検出: ${lines.length} 行）。`,
    );
  }
  if (!lines[0].startsWith("untrusted comment:")) {
    throw new Error(
      `Minisign 署名フォーマット不正 (${fileLabel}): 1 行目が 'untrusted comment:' で始まっていません。`,
    );
  }
  if (!isStrictBase64(lines[1])) {
    throw new Error(
      `Minisign 署名フォーマット不正 (${fileLabel}): 2 行目が有効な Base64 署名ではありません。`,
    );
  }
  if (!lines[2].startsWith("trusted comment: ")) {
    throw new Error(
      `Minisign 署名フォーマット不正 (${fileLabel}): 3 行目が 'trusted comment: ' で始まっていません。`,
    );
  }
  const versionMatch = /(?:^|[\s\t])version:([^\s\t]+)/.exec(lines[2].slice("trusted comment: ".length));
  if (versionMatch && versionMatch[1] !== expectedSemver) {
    throw new Error(
      `Minisign 署名バージョン不一致 (${fileLabel}): 署名内 version:${versionMatch[1]} != 期待値 ${expectedSemver}`,
    );
  }
  if (!isStrictBase64(lines[3])) {
    throw new Error(
      `Minisign 署名フォーマット不正 (${fileLabel}): 4 行目が有効な Base64 グローバル署名ではありません。`,
    );
  }

  return trimmed;
}

export function resolvePubDate(pubDateArg = null, env = process.env) {
  if (pubDateArg !== null && pubDateArg !== undefined) {
    const trimmed = String(pubDateArg).trim();
    if (!RFC3339_RE.test(trimmed) || !Number.isFinite(Date.parse(trimmed))) {
      throw new Error(
        `--pub-date は RFC 3339 形式で指定してください（例: 2026-12-13T00:00:00Z）: ${JSON.stringify(pubDateArg)}`,
      );
    }
    return trimmed;
  }

  const epochRaw = typeof env?.SOURCE_DATE_EPOCH === "string" ? env.SOURCE_DATE_EPOCH.trim() : "";
  if (epochRaw.length > 0) {
    if (!/^\d+$/.test(epochRaw)) {
      throw new Error(`SOURCE_DATE_EPOCH の値が不正です: ${JSON.stringify(epochRaw)}`);
    }
    return new Date(Number(epochRaw) * 1000).toISOString().replace(/\.\d{3}Z$/, "Z");
  }

  return new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
}

function normalizeHttpsRepoUrl(raw) {
  if (typeof raw !== "string" || raw.trim().length === 0) {
    throw new Error("branding/brand.toml に repo_url が未定義または空です。");
  }
  const trimmed = raw.trim().replace(/\/+$/, "");
  let parsed;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new Error(`branding/brand.toml の repo_url が不正な URL です: ${JSON.stringify(raw)}`);
  }
  if (parsed.protocol !== "https:" || !parsed.hostname) {
    throw new Error(
      `branding/brand.toml の repo_url は https:// URL である必要があります: ${JSON.stringify(raw)}`,
    );
  }
  return trimmed;
}

function auditLatestJsonPayload(parsed, { expectedSemver, expectedTag, expectedPlatformKeys }) {
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("latest.json 自己監査失敗: ルートが JSON オブジェクトではありません。");
  }
  if (parsed.version !== expectedSemver) {
    throw new Error(
      `latest.json 自己監査失敗: version が期待値と一致しません (${JSON.stringify(parsed.version)} != ${expectedSemver})`,
    );
  }
  if (typeof parsed.notes !== "string" || parsed.notes.length === 0) {
    throw new Error("latest.json 自己監査失敗: notes が空または文字列ではありません。");
  }
  if (typeof parsed.pub_date !== "string" || !RFC3339_RE.test(parsed.pub_date)) {
    throw new Error("latest.json 自己監査失敗: pub_date が有効な RFC 3339 形式ではありません。");
  }
  if (!parsed.platforms || typeof parsed.platforms !== "object" || Array.isArray(parsed.platforms)) {
    throw new Error("latest.json 自己監査失敗: platforms がオブジェクトではありません。");
  }
  const actualKeys = Object.keys(parsed.platforms);
  if (
    actualKeys.length !== expectedPlatformKeys.length ||
    !expectedPlatformKeys.every((key, idx) => actualKeys[idx] === key)
  ) {
    throw new Error(
      `latest.json 自己監査失敗: platforms キー構成が一致しません (${actualKeys.join(", ")})`,
    );
  }
  for (const key of expectedPlatformKeys) {
    const entry = parsed.platforms[key];
    if (!entry || typeof entry !== "object") {
      throw new Error(`latest.json 自己監査失敗: platforms[${key}] が不正です。`);
    }
    if (typeof entry.url !== "string" || !entry.url.startsWith("https://")) {
      throw new Error(`latest.json 自己監査失敗: platforms[${key}].url が https:// ではありません。`);
    }
    if (!entry.url.includes(`/releases/download/${expectedTag}/`)) {
      throw new Error(
        `latest.json 自己監査失敗: platforms[${key}].url に /releases/download/${expectedTag}/ が含まれていません。`,
      );
    }
    if (typeof entry.signature !== "string" || entry.signature.length === 0) {
      throw new Error(`latest.json 自己監査失敗: platforms[${key}].signature が空です。`);
    }
  }
}

/**
 * 4 ターゲットの .sig ファイルから決定論的 latest.json を生成・自己監査する。
 */
export function generateLatestJson({
  dir,
  root = DEFAULT_REPO_ROOT,
  pubDate = null,
  notes = null,
  requireLatestJson = false,
  env = process.env,
}) {
  const allSigNames = readdirSync(dir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith(".sig"))
    .map((entry) => entry.name)
    .sort(asciiCompare);

  if (allSigNames.length === 0) {
    if (requireLatestJson) {
      throw new Error(
        `--require-latest-json が指定されていますが、アップデータ署名ファイル (.sig) が 0 件でした: ${dir}`,
      );
    }
    return { latestJsonPath: null, skipped: true, payload: null };
  }

  const version = readSimver(root);
  const expectedSemver = toManifestVersion(version);
  const expectedTag = `v${version}`;
  const brand = readBrandConfig(root, { required: true });
  const baseRepoUrl = normalizeHttpsRepoUrl(brand.repoUrl);
  const resolvedPubDate = resolvePubDate(pubDate, env);
  const resolvedNotes = notes !== null && notes !== undefined ? String(notes) : `${brand.appName} ${expectedTag}`;

  const targetSpecs = Object.values(RELEASE_TARGETS).map((targetInfo) => {
    const bundleFile = updaterBundleName(brand.cliName, version, targetInfo);
    return {
      targetInfo,
      bundleFile,
      sigFile: `${bundleFile}.sig`,
    };
  });

  const missingSigs = targetSpecs
    .filter((spec) => !existsSync(path.join(dir, spec.sigFile)))
    .map((spec) => spec.sigFile);

  if (missingSigs.length > 0) {
    throw new Error(
      `アップデータ署名ファイル (.sig) が部分欠落しています（4 ターゲットすべて必須）。不足: ${missingSigs.join(", ")}`,
    );
  }

  const platformEntries = [];
  for (const spec of targetSpecs) {
    const bundlePath = path.join(dir, spec.bundleFile);
    if (!existsSync(bundlePath) || !statSync(bundlePath).isFile() || statSync(bundlePath).size <= 0) {
      throw new Error(
        `アップデータ本体ファイルが存在しないか空です: ${spec.bundleFile}`,
      );
    }
    const sigRaw = readFileSync(path.join(dir, spec.sigFile), "utf8");
    const normalizedSig = auditMinisignSignature(sigRaw, expectedSemver, spec.sigFile);
    const downloadUrl = `${baseRepoUrl}/releases/download/${expectedTag}/${spec.bundleFile}`;
    for (const platformKey of spec.targetInfo.updaterPlatforms) {
      platformEntries.push([
        platformKey,
        {
          signature: normalizedSig,
          url: downloadUrl,
        },
      ]);
    }
  }

  platformEntries.sort(([a], [b]) => asciiCompare(a, b));
  const platforms = Object.fromEntries(platformEntries);
  const expectedPlatformKeys = platformEntries.map(([key]) => key);

  const payload = {
    notes: resolvedNotes,
    platforms,
    pub_date: resolvedPubDate,
    version: expectedSemver,
  };

  const latestJsonPath = path.join(dir, "latest.json");
  const serialized = `${JSON.stringify(payload, null, 2)}\n`;
  writeFileSync(latestJsonPath, serialized, "utf8");

  // 書き出し直後に再パースして JSON スキーマ自己監査を実行する。
  const reparsed = JSON.parse(readFileSync(latestJsonPath, "utf8"));
  auditLatestJsonPayload(reparsed, { expectedSemver, expectedTag, expectedPlatformKeys });

  return {
    latestJsonPath,
    skipped: false,
    payload: reparsed,
  };
}

/**
 * モード B: latest.json 生成（条件成立時）および SHA256SUMS.txt を決定論的 ASCII 順で生成し、
 * THIRD_PARTY_NOTICES.html 同梱を検証する。
 */
export function generateChecksums({
  dir,
  noticesSrc = null,
  root = DEFAULT_REPO_ROOT,
  pubDate = null,
  notes = null,
  requireLatestJson = false,
  env = process.env,
}) {
  if (!existsSync(dir) || !statSync(dir).isDirectory()) {
    throw new Error(`成果物ディレクトリが存在しません: ${dir}`);
  }

  const destNotices = path.join(dir, "THIRD_PARTY_NOTICES.html");
  if (noticesSrc) {
    if (!existsSync(noticesSrc)) {
      throw new Error(`指定された THIRD_PARTY_NOTICES.html が見つかりません: ${noticesSrc}`);
    }
    if (existsSync(destNotices)) {
      const srcBuf = readFileSync(noticesSrc);
      const dstBuf = readFileSync(destNotices);
      if (!srcBuf.equals(dstBuf)) {
        throw new Error(
          `既存の ${destNotices} が --notices-src (${noticesSrc}) と一致しません。`,
        );
      }
    } else {
      copyFileSync(noticesSrc, destNotices);
    }
  }

  const latestResult = generateLatestJson({
    dir,
    root,
    pubDate,
    notes,
    requireLatestJson,
    env,
  });

  const fileNames = readdirSync(dir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name !== "SHA256SUMS.txt")
    .map((entry) => {
      validateChecksumFileName(entry.name);
      return entry.name;
    })
    .sort(asciiCompare);

  if (fileNames.length === 0) {
    throw new Error(`成果物ディレクトリにチェックサム対象ファイルが 0 件です: ${dir}`);
  }
  if (!fileNames.includes("THIRD_PARTY_NOTICES.html")) {
    throw new Error(`成果物ディレクトリに THIRD_PARTY_NOTICES.html が含まれていません: ${dir}`);
  }

  const entries = fileNames.map((name) => {
    const hash = sha256File(path.join(dir, name));
    return { name, hash };
  });

  const content = `${entries.map((item) => `${item.hash}  ${item.name}`).join("\n")}\n`;
  const sumsPath = path.join(dir, "SHA256SUMS.txt");
  writeFileSync(sumsPath, content, "utf8");

  return {
    sumsPath,
    entries,
    content,
    latestJsonPath: latestResult.latestJsonPath,
    latestJsonSkipped: latestResult.skipped,
  };
}

function printUsage() {
  console.log(
    [
      "Usage:",
      "  Mode A (package):   node scripts/package-release.mjs --target <triple> --out-dir <dir> --bin-dir <dir> [--bundle-dir <dir>] [--require-installer] [--require-updater-sigs] [--verify-macos-codesign] [--root <repoRoot>]",
      "  Mode B (checksums): node scripts/package-release.mjs --checksums-only --dir <distDir> [--notices-src <path>] [--root <repoRoot>] [--pub-date <rfc3339>] [--notes <text>] [--require-latest-json]",
    ].join("\n"),
  );
}

function main() {
  let parsed;
  try {
    parsed = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`パッケージ生成引数エラー: ${err.message}`);
    process.exit(1);
  }

  if (parsed.help) {
    printUsage();
    process.exit(0);
  }

  try {
    if (parsed.mode === "checksums") {
      const result = generateChecksums({
        dir: parsed.dir,
        noticesSrc: parsed.noticesSrc,
        root: parsed.root,
        pubDate: parsed.pubDate,
        notes: parsed.notes,
        requireLatestJson: parsed.requireLatestJson,
      });
      if (result.latestJsonPath) {
        console.log(`latest.json を生成・自己監査しました: ${result.latestJsonPath}`);
      } else {
        console.log("アップデータ署名 (.sig) が 0 件のため latest.json 生成を安全スキップしました。");
      }
      console.log(
        `SHA256SUMS.txt を生成しました (${result.entries.length} ファイル): ${result.sumsPath}`,
      );
      return;
    }

    const result = packageReleaseTarget({
      target: parsed.target,
      outDir: parsed.outDir,
      binDir: parsed.binDir,
      bundleDir: parsed.bundleDir,
      requireInstaller: parsed.requireInstaller,
      requireUpdaterSigs: parsed.requireUpdaterSigs,
      verifyMacosCodesign: parsed.verifyMacosCodesign,
      root: parsed.root,
    });
    for (const item of result.created) {
      const detail = item.entryCount !== null ? ` (${item.entryCount} entries, audit PASS)` : "";
      console.log(`[${item.kind}] ${item.file}${detail}`);
    }
  } catch (err) {
    console.error(`パッケージ生成エラー: ${err.message}`);
    process.exit(1);
  }
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  main();
}

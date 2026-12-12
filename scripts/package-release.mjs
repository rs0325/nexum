#!/usr/bin/env node
// M6 リリースパッケージ生成・同梱自己監査・SHA256SUMS.txt 生成スクリプト。
// 純 Node.js 標準ライブラリのみを使用し、クロス OS で決定論的に動作する。
import { execFileSync } from "node:child_process";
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

const SIMVER_RE = /^\d+\.\d+$/;
const REQUIRED_ARCHIVE_NOTICES = ["LICENSE", "THIRD_PARTY_NOTICES.html"];

export const RELEASE_TARGETS = Object.freeze({
  "x86_64-unknown-linux-gnu": Object.freeze({
    triple: "x86_64-unknown-linux-gnu",
    slug: "linux-x64",
    archive: "tar.gz",
    exeExt: "",
  }),
  "x86_64-pc-windows-msvc": Object.freeze({
    triple: "x86_64-pc-windows-msvc",
    slug: "windows-x64",
    archive: "zip",
    exeExt: ".exe",
  }),
  "aarch64-apple-darwin": Object.freeze({
    triple: "aarch64-apple-darwin",
    slug: "macos-arm64",
    archive: "tar.gz",
    exeExt: "",
  }),
  "x86_64-apple-darwin": Object.freeze({
    triple: "x86_64-apple-darwin",
    slug: "macos-x64",
    archive: "tar.gz",
    exeExt: "",
  }),
});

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
    throw new Error(`VERSION の形式が不正です: ${JSON.stringify(raw)}（期待形式: MAJOR.MINOR）`);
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

export function parseArgs(argv, defaultRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..")) {
  let mode = "package";
  let target = null;
  let outDir = null;
  let binDir = null;
  let bundleDir = null;
  let requireInstaller = false;
  let root = defaultRoot;
  let dir = null;
  let noticesSrc = null;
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
    if (target || outDir || binDir || bundleDir || requireInstaller) {
      throw new Error(
        "--checksums-only モードでは --target / --out-dir / --bin-dir / --bundle-dir / --require-installer は併用できません。",
      );
    }
    return { help: false, mode, dir, noticesSrc };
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
  if (dir || noticesSrc) {
    throw new Error("パッケージ生成モードでは --dir / --notices-src は使用できません。");
  }

  return {
    help: false,
    mode,
    target,
    outDir,
    binDir,
    bundleDir,
    requireInstaller,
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

function classifyBundleFile(absPath, version, slug) {
  const lower = path.basename(absPath).toLowerCase();
  const normalized = absPath.replace(/\\/g, "/").toLowerCase();

  if (lower.endsWith(".app.tar.gz")) {
    return `nexum-desktop-v${version}-${slug}.app.tar.gz`;
  }
  if (lower.endsWith(".dmg")) {
    return `nexum-desktop-v${version}-${slug}.dmg`;
  }
  if (lower.endsWith(".deb")) {
    return `nexum-desktop-v${version}-${slug}.deb`;
  }
  if (lower.endsWith(".appimage")) {
    return `nexum-desktop-v${version}-${slug}.AppImage`;
  }
  if (lower.endsWith(".msi")) {
    return `nexum-desktop-v${version}-${slug}.msi`;
  }
  if (lower.endsWith(".exe") && (normalized.includes("/nsis/") || lower.includes("setup"))) {
    return `nexum-desktop-v${version}-${slug}-setup.exe`;
  }
  return null;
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
  root,
}) {
  const targetInfo = resolveTarget(target);
  const version = readSimver(root);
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
  const standaloneStem = `nexum-v${version}-${targetInfo.slug}`;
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
        ? `nexum-desktop-v${version}-linux-x64`
        : `nexum-desktop-v${version}-${targetInfo.slug}-portable`;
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

  // 3. Tauri インストーラ / バンドル収集（--bundle-dir 指定時）
  let installerCount = 0;
  if (bundleDir && existsSync(bundleDir)) {
    const bundleFiles = walkFiles(bundleDir);
    const seenDest = new Set();
    for (const absPath of bundleFiles) {
      const normalizedName = classifyBundleFile(absPath, version, targetInfo.slug);
      if (!normalizedName || seenDest.has(normalizedName)) continue;
      seenDest.add(normalizedName);
      const dst = path.join(outDir, normalizedName);
      copyFileSync(absPath, dst);
      installerCount += 1;
      created.push({
        kind: "installer",
        file: normalizedName,
        entryCount: null,
      });
    }
  }
  if (bundleDir && requireInstaller && installerCount === 0) {
    throw new Error(
      `--require-installer が指定されていますが、対象インストーラが 0 件でした: ${bundleDir}`,
    );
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

/**
 * モード B: SHA256SUMS.txt を決定論的 ASCII 順で生成し、THIRD_PARTY_NOTICES.html 同梱を検証する。
 */
export function generateChecksums({ dir, noticesSrc = null }) {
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
  };
}

function printUsage() {
  console.log(
    [
      "Usage:",
      "  Mode A (package):   node scripts/package-release.mjs --target <triple> --out-dir <dir> --bin-dir <dir> [--bundle-dir <dir>] [--require-installer] [--root <repoRoot>]",
      "  Mode B (checksums): node scripts/package-release.mjs --checksums-only --dir <distDir> [--notices-src <path>]",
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
      });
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

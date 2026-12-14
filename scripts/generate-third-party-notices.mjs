#!/usr/bin/env node
// Rust / Web 本番依存から決定論的に THIRD_PARTY_NOTICES.html を生成・検証するスクリプト。
// 純 Node.js 標準ライブラリのみを使用し、クロス OS でバイト完全一致する出力を生成する。

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  statSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const LICENSE_FILE_RE = /^(?:LICEN[CS]E|COPYING|COPYRIGHT|UNLICENSE|BSL-1\.0\.txt)/i;
const NOTICE_FILE_RE = /^NOTICE/i;

export const WEB_ALLOWED_LICENSES = new Set([
  "MIT",
  "Apache-2.0",
  "BSD-2-Clause",
  "BSD-3-Clause",
  "ISC",
  "0BSD",
  "CC0-1.0",
  "BlueOak-1.0.0",
  "Python-2.0",
  "Unlicense",
]);

export const WEB_FORBIDDEN_PACKAGES = new Set([
  "dockview-pro",
  "@dockview/pro",
  "@xyflow/pro",
  "xyflow-pro",
]);

export const LEAK_AUDIT_PATTERNS = [
  { name: "windows-absolute-path", regex: /[A-Za-z]:\\/ },
  { name: "macos-users-path", regex: /\/Users\// },
  { name: "linux-home-path", regex: /\/home\// },
  { name: "cargo-registry-path", regex: /\.cargo\/registry/ },
  { name: "node-modules-path", regex: /node_modules\// },
];

const FALLBACK_LICENSE_PREFERENCE = [
  "MIT",
  "Apache-2.0",
  "BSD-3-Clause",
  "BSD-2-Clause",
  "ISC",
  "Zlib",
  "0BSD",
  "CC0-1.0",
  "Unicode-3.0",
  "BSL-1.0",
  "CDLA-Permissive-2.0",
  "BlueOak-1.0.0",
  "Python-2.0",
  "Unlicense",
  "MPL-2.0",
];

function asciiCompare(a, b) {
  if (a < b) return -1;
  if (a > b) return 1;
  return 0;
}

export function normalizeLf(text) {
  return String(text)
    .replace(/^\uFEFF/, "")
    .replace(/\r\n/g, "\n")
    .replace(/\r/g, "\n");
}

export function escapeHtml(value) {
  return String(value)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function sanitizeHttpUrl(rawUrl) {
  if (typeof rawUrl !== "string") return null;
  let trimmed = rawUrl.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith("git+")) {
    trimmed = trimmed.slice(4);
  }
  if (trimmed.endsWith(".git")) {
    trimmed = trimmed.slice(0, -4);
  }
  if (/^https?:\/\/[^\s<>"']+$/i.test(trimmed)) {
    return trimmed;
  }
  return null;
}

function readUtf8TextFile(filePath) {
  let st;
  try {
    st = statSync(filePath);
  } catch {
    return null;
  }
  if (!st.isFile()) return null;
  const buf = readFileSync(filePath);
  // NUL バイトを含むバイナリファイルは除外する。
  if (buf.includes(0)) return null;
  return normalizeLf(buf.toString("utf8"));
}

// ---------------------------------------------------------------------------
// 1. deny.toml / branding/brand.toml / VERSION パーサ
// ---------------------------------------------------------------------------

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
    return JSON.parse(trimmed);
  }
  if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
    return trimmed.slice(1, -1);
  }
  throw new Error(`TOML 文字列をパースできません: ${trimmed}`);
}

function parseTomlStringArray(raw) {
  const inner = raw.trim();
  if (!inner.startsWith("[") || !inner.endsWith("]")) {
    throw new Error(`TOML 配列をパースできません: ${inner}`);
  }
  const content = inner.slice(1, -1);
  const items = [];
  let i = 0;
  while (i < content.length) {
    const ch = content[i];
    if (ch === "\"" || ch === "'") {
      const quote = ch;
      let j = i + 1;
      let escaped = false;
      while (j < content.length) {
        const c = content[j];
        if (quote === "\"" && escaped) {
          escaped = false;
        } else if (quote === "\"" && c === "\\") {
          escaped = true;
        } else if (c === quote) {
          break;
        }
        j += 1;
      }
      if (j >= content.length) {
        throw new Error(`TOML 配列内の文字列が閉じていません: ${inner}`);
      }
      items.push(parseTomlStringValue(content.slice(i, j + 1)));
      i = j + 1;
    } else {
      i += 1;
    }
  }
  return items;
}

export function parseDenyToml(tomlText) {
  const allow = new Set();
  const exceptions = new Map();
  const lines = normalizeLf(tomlText).split("\n");

  let section = "";
  let currentException = null;
  let pendingKey = null;
  let pendingBuf = "";

  function commitAssignment(sec, key, valueStr) {
    if (sec === "licenses" && key === "allow") {
      for (const lic of parseTomlStringArray(valueStr)) {
        allow.add(lic);
      }
    } else if (sec === "licenses.exceptions" && currentException) {
      if (key === "crate" || key === "name") {
        const crateSpec = parseTomlStringValue(valueStr);
        if (/[@\s]/.test(crateSpec)) {
          throw new Error(
            `deny.toml の [[licenses.exceptions]] におけるバージョン指定付きクレート (${crateSpec}) は未対応です。`,
          );
        }
        currentException.crate = crateSpec;
      } else if (key === "version") {
        const versionSpec = parseTomlStringValue(valueStr);
        throw new Error(
          `deny.toml の [[licenses.exceptions]] における version 指定 (${versionSpec}) は未対応です。`,
        );
      } else if (key === "allow") {
        currentException.allow.push(...parseTomlStringArray(valueStr));
      }
    }
  }

  function flushException() {
    if (currentException && currentException.crate) {
      const existing = exceptions.get(currentException.crate) ?? new Set();
      for (const lic of currentException.allow) {
        existing.add(lic);
      }
      exceptions.set(currentException.crate, existing);
    }
    currentException = null;
  }

  for (const rawLine of lines) {
    const line = stripTomlComment(rawLine).trim();
    if (!line) continue;

    if (pendingKey !== null) {
      pendingBuf += ` ${line}`;
      if (line.includes("]")) {
        commitAssignment(section, pendingKey, pendingBuf);
        pendingKey = null;
        pendingBuf = "";
      }
      continue;
    }

    if (line.startsWith("[[") && line.endsWith("]]")) {
      flushException();
      section = line.slice(2, -2).trim();
      if (section === "licenses.exceptions") {
        currentException = { crate: "", allow: [] };
      }
      continue;
    }

    if (line.startsWith("[") && line.endsWith("]")) {
      flushException();
      section = line.slice(1, -1).trim();
      continue;
    }

    const eqIdx = line.indexOf("=");
    if (eqIdx === -1) continue;
    const key = line.slice(0, eqIdx).trim();
    const val = line.slice(eqIdx + 1).trim();

    if (val.startsWith("[") && !val.includes("]")) {
      pendingKey = key;
      pendingBuf = val;
      continue;
    }

    commitAssignment(section, key, val);
  }
  flushException();

  if (allow.size === 0) {
    throw new Error("deny.toml から [licenses].allow を取得できませんでした。");
  }

  return { allow, exceptions };
}

function readBrandAppName(rootDir) {
  const brandPath = path.join(rootDir, "branding", "brand.toml");
  if (!existsSync(brandPath)) return "Nexum";
  const text = normalizeLf(readFileSync(brandPath, "utf8"));
  for (const rawLine of text.split("\n")) {
    const line = stripTomlComment(rawLine).trim();
    const match = /^app_name\s*=\s*(.+)$/.exec(line);
    if (match) {
      try {
        const parsed = parseTomlStringValue(match[1]);
        if (parsed.trim()) return parsed.trim();
      } catch {
        // フォールバックへ
      }
    }
  }
  return "Nexum";
}

function readVersion(rootDir) {
  const versionPath = path.join(rootDir, "VERSION");
  if (!existsSync(versionPath)) return "0.0";
  return normalizeLf(readFileSync(versionPath, "utf8")).trim() || "0.0";
}

// ---------------------------------------------------------------------------
// 2. SPDX 式パーサ & 許可評価器（OR / / / AND / WITH / 括弧 対応）
// ---------------------------------------------------------------------------

function tokenizeSpdx(expr) {
  const tokens = [];
  let i = 0;
  while (i < expr.length) {
    const ch = expr[i];
    if (/\s/.test(ch)) {
      i += 1;
      continue;
    }
    if (ch === "(") {
      tokens.push({ type: "LPAREN", value: "(" });
      i += 1;
      continue;
    }
    if (ch === ")") {
      tokens.push({ type: "RPAREN", value: ")" });
      i += 1;
      continue;
    }
    if (ch === "/") {
      // Cargo 互換のレガシー区切り（例: "MIT/Apache-2.0"）を OR として扱う。
      tokens.push({ type: "OR", value: "OR" });
      i += 1;
      continue;
    }
    let j = i;
    while (j < expr.length && !/[\s()/]/.test(expr[j])) {
      j += 1;
    }
    const word = expr.slice(i, j);
    if (word === "OR") {
      tokens.push({ type: "OR", value: "OR" });
    } else if (word === "AND") {
      tokens.push({ type: "AND", value: "AND" });
    } else if (word === "WITH") {
      tokens.push({ type: "WITH", value: "WITH" });
    } else {
      tokens.push({ type: "IDENT", value: word });
    }
    i = j;
  }
  return tokens;
}

export function parseSpdxExpression(expr) {
  if (typeof expr !== "string" || !expr.trim()) {
    throw new Error("SPDX ライセンス式が空です。");
  }
  const tokens = tokenizeSpdx(expr.trim());
  let pos = 0;

  function peek() {
    return tokens[pos] ?? null;
  }

  function consume() {
    const tok = tokens[pos];
    pos += 1;
    return tok;
  }

  function parseOr() {
    let left = parseAnd();
    while (peek()?.type === "OR") {
      consume();
      const right = parseAnd();
      left = { type: "OR", left, right };
    }
    return left;
  }

  function parseAnd() {
    let left = parseAtom();
    while (peek()?.type === "AND") {
      consume();
      const right = parseAtom();
      left = { type: "AND", left, right };
    }
    return left;
  }

  function parseAtom() {
    const tok = peek();
    if (!tok) {
      throw new Error(`SPDX 式の途中で予期せぬ終端に達しました: "${expr}"`);
    }
    if (tok.type === "LPAREN") {
      consume();
      const inner = parseOr();
      if (peek()?.type !== "RPAREN") {
        throw new Error(`SPDX 式の閉じ括弧 ')' が不足しています: "${expr}"`);
      }
      consume();
      return inner;
    }
    if (tok.type === "IDENT") {
      const idTok = consume();
      if (peek()?.type === "WITH") {
        consume();
        const excTok = peek();
        if (!excTok || excTok.type !== "IDENT") {
          throw new Error(`SPDX 式の WITH の後に例外 ID がありません: "${expr}"`);
        }
        consume();
        return {
          type: "LICENSE",
          id: `${idTok.value} WITH ${excTok.value}`,
          baseId: idTok.value,
          exceptionId: excTok.value,
        };
      }
      return {
        type: "LICENSE",
        id: idTok.value,
        baseId: idTok.value,
        exceptionId: null,
      };
    }
    throw new Error(`SPDX 式に不正なトークン "${tok.value}" があります: "${expr}"`);
  }

  const ast = parseOr();
  if (pos < tokens.length) {
    throw new Error(`SPDX 式の末尾に余剰トークン "${tokens[pos].value}" があります: "${expr}"`);
  }
  return ast;
}

function preferenceRank(spdxId) {
  const idx = FALLBACK_LICENSE_PREFERENCE.indexOf(spdxId);
  return idx === -1 ? 9999 : idx;
}

function evalAst(node, allowedSet) {
  if (node.type === "LICENSE") {
    const ok = allowedSet.has(node.id);
    return {
      allowed: ok,
      chosenIds: ok ? [node.id] : [],
      rejectedIds: ok ? [] : [node.id],
    };
  }
  if (node.type === "AND") {
    const l = evalAst(node.left, allowedSet);
    const r = evalAst(node.right, allowedSet);
    if (l.allowed && r.allowed) {
      return {
        allowed: true,
        chosenIds: [...new Set([...l.chosenIds, ...r.chosenIds])],
        rejectedIds: [],
      };
    }
    return {
      allowed: false,
      chosenIds: [],
      rejectedIds: [...new Set([...l.rejectedIds, ...r.rejectedIds])],
    };
  }
  if (node.type === "OR") {
    const l = evalAst(node.left, allowedSet);
    const r = evalAst(node.right, allowedSet);
    if (l.allowed && r.allowed) {
      // 決定論的に優先度が高い側（MIT / Apache-2.0 等）を選択する。
      const lBest = Math.min(...l.chosenIds.map(preferenceRank));
      const rBest = Math.min(...r.chosenIds.map(preferenceRank));
      if (lBest < rBest) return l;
      if (rBest < lBest) return r;
      const lKey = [...l.chosenIds].sort(asciiCompare).join("|");
      const rKey = [...r.chosenIds].sort(asciiCompare).join("|");
      return asciiCompare(lKey, rKey) <= 0 ? l : r;
    }
    if (l.allowed) return l;
    if (r.allowed) return r;
    return {
      allowed: false,
      chosenIds: [],
      rejectedIds: [...new Set([...l.rejectedIds, ...r.rejectedIds])],
    };
  }
  throw new Error(`未知の SPDX AST ノード: ${node.type}`);
}

export function evaluateSpdxExpression(expr, allowedSet) {
  const ast = parseSpdxExpression(expr);
  return evalAst(ast, allowedSet);
}

// ---------------------------------------------------------------------------
// 3. ライセンスファイル・NOTICE ファイル収集 + SPDX フォールバック
// ---------------------------------------------------------------------------

export function loadSpdxFallbackText(spdxDir, spdxId) {
  // WITH 例外付き ID を含む全 SPDX ID は完全一致ファイルのみを許可し、基底ライセンスへの暗黙ダウングレードを禁止する。
  const filePath = path.join(spdxDir, `${spdxId}.txt`);
  const content = readUtf8TextFile(filePath);
  if (content !== null && content.trim().length > 0) {
    return { filename: `SPDX:${spdxId}.txt`, text: content.trimEnd() + "\n" };
  }
  return null;
}

export function collectPackageTexts(pkgDir, explicitLicenseFile, chosenSpdxIds, spdxDir, pkgLabel) {
  if (pkgDir && !existsSync(pkgDir)) {
    throw new Error(`${pkgLabel}: パッケージディレクトリが存在しません: ${pkgDir}`);
  }

  const licenseFiles = [];
  const noticeFiles = [];
  const seenNames = new Set();

  function addFileIfValid(relName, fullPath, targetList) {
    const normalizedRel = path.posix.normalize(String(relName).replace(/\\/g, "/"));
    const key = normalizedRel.toLowerCase();
    if (seenNames.has(key)) return;
    const text = readUtf8TextFile(fullPath);
    if (text === null || text.trim().length === 0) return;
    seenNames.add(key);
    targetList.push({
      filename: normalizedRel,
      text: text.trimEnd() + "\n",
    });
  }

  if (explicitLicenseFile && pkgDir) {
    const resolved = path.resolve(pkgDir, explicitLicenseFile);
    addFileIfValid(explicitLicenseFile, resolved, licenseFiles);
  }

  if (pkgDir) {
    const entries = readdirSync(pkgDir).sort(asciiCompare);
    for (const entry of entries) {
      const fullPath = path.join(pkgDir, entry);
      if (LICENSE_FILE_RE.test(entry)) {
        addFileIfValid(entry, fullPath, licenseFiles);
      } else if (NOTICE_FILE_RE.test(entry)) {
        addFileIfValid(entry, fullPath, noticeFiles);
      }
    }
  }

  licenseFiles.sort((a, b) => asciiCompare(a.filename, b.filename));
  noticeFiles.sort((a, b) => asciiCompare(a.filename, b.filename));

  if (licenseFiles.length === 0) {
    const sortedIds = [...chosenSpdxIds].sort(asciiCompare);
    for (const spdxId of sortedIds) {
      const fallback = loadSpdxFallbackText(spdxDir, spdxId);
      if (!fallback) {
        throw new Error(
          `${pkgLabel}: ライセンス本文ファイルが見つからず、SPDX フォールバック (${spdxId}.txt) も存在しません。`,
        );
      }
      licenseFiles.push(fallback);
    }
  }

  if (licenseFiles.length === 0) {
    throw new Error(`${pkgLabel}: ライセンス本文を 1 件も収集できませんでした。`);
  }

  return { licenseFiles, noticeFiles };
}

// ---------------------------------------------------------------------------
// 4. Rust 依存収集（全ターゲット横断・本番依存のみ）
// ---------------------------------------------------------------------------

function collectRustDependencies(rootDir, denyPolicy, spdxDir) {
  const rawMetadata = execFileSync("cargo", ["metadata", "--format-version", "1", "--locked"], {
    cwd: rootDir,
    encoding: "utf8",
    maxBuffer: 128 * 1024 * 1024,
  });
  const metadata = JSON.parse(rawMetadata);

  const workspaceSet = new Set(metadata.workspace_members ?? []);
  const pkgById = new Map((metadata.packages ?? []).map((p) => [p.id, p]));
  const nodeById = new Map((metadata.resolve?.nodes ?? []).map((n) => [n.id, n]));

  const visited = new Set(workspaceSet);
  const queue = [...workspaceSet];

  while (queue.length > 0) {
    const currentId = queue.shift();
    const node = nodeById.get(currentId);
    if (!node) continue;
    for (const dep of node.deps ?? []) {
      const isRuntimeNormal = (dep.dep_kinds ?? []).some((k) => k.kind === null);
      if (!isRuntimeNormal) continue;
      if (!visited.has(dep.pkg)) {
        visited.add(dep.pkg);
        queue.push(dep.pkg);
      }
    }
  }

  const results = [];
  for (const pkgId of visited) {
    if (workspaceSet.has(pkgId)) continue;
    const pkg = pkgById.get(pkgId);
    if (!pkg) continue;

    const crateAllowed = new Set(denyPolicy.allow);
    const crateExceptions = denyPolicy.exceptions.get(pkg.name);
    if (crateExceptions) {
      for (const excLic of crateExceptions) {
        crateAllowed.add(excLic);
      }
    }

    if (!pkg.license || !pkg.license.trim()) {
      throw new Error(
        `Rust クレート ${pkg.name}@${pkg.version} に SPDX license フィールドがありません。`,
      );
    }

    const evalResult = evaluateSpdxExpression(pkg.license, crateAllowed);
    if (!evalResult.allowed) {
      throw new Error(
        `未許可の Rust ライセンスを検出しました: ${pkg.name}@${pkg.version} (${pkg.license})`,
      );
    }

    const isMplException =
      evalResult.chosenIds.includes("MPL-2.0") ||
      Boolean(crateExceptions && crateExceptions.has("MPL-2.0"));

    const pkgDir = pkg.manifest_path ? path.dirname(pkg.manifest_path) : null;
    const { licenseFiles, noticeFiles } = collectPackageTexts(
      pkgDir,
      pkg.license_file ?? null,
      evalResult.chosenIds,
      spdxDir,
      `Rust:${pkg.name}@${pkg.version}`,
    );

    const repoUrl = sanitizeHttpUrl(pkg.repository) ?? sanitizeHttpUrl(pkg.homepage);
    const sourceUrl = `https://crates.io/crates/${encodeURIComponent(pkg.name)}/${encodeURIComponent(pkg.version)}`;

    results.push({
      ecosystem: "rust",
      name: pkg.name,
      version: pkg.version,
      licenseExpr: pkg.license.trim(),
      chosenSpdxIds: [...evalResult.chosenIds].sort(asciiCompare),
      repositoryUrl: repoUrl,
      sourceUrl,
      isMplException,
      licenseFiles,
      noticeFiles,
    });
  }

  results.sort(
    (a, b) => asciiCompare(a.name, b.name) || asciiCompare(a.version, b.version),
  );
  return results;
}

// ---------------------------------------------------------------------------
// 5. Web 依存収集（apps/web 本番 dependencies のみ）
// ---------------------------------------------------------------------------

function extractNpmLicenseString(pkgJson) {
  if (typeof pkgJson.license === "string" && pkgJson.license.trim()) {
    return pkgJson.license.trim();
  }
  if (pkgJson.license && typeof pkgJson.license === "object" && typeof pkgJson.license.type === "string") {
    return pkgJson.license.type.trim();
  }
  if (Array.isArray(pkgJson.licenses) && pkgJson.licenses.length > 0) {
    const types = pkgJson.licenses
      .map((item) => (typeof item === "string" ? item : item?.type))
      .filter((t) => typeof t === "string" && t.trim().length > 0);
    if (types.length > 0) {
      return types.join(" OR ");
    }
  }
  return "";
}

const CANONICAL_SPDX_MIT_BODY = [
  'Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:',
  "The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.",
  'THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.',
].join(" ");

function isCanonicalSpdxMitLicenseText(raw) {
  const normalized = normalizeLf(raw);
  const grantMarker = "Permission is hereby granted,";
  const grantIdx = normalized.indexOf(grantMarker);
  if (grantIdx === -1) return false;

  const preamble = normalized.slice(0, grantIdx);
  const lastNewlineIdx = preamble.lastIndexOf("\n");
  const sameLinePrefix = lastNewlineIdx === -1 ? preamble : preamble.slice(lastNewlineIdx + 1);
  if (sameLinePrefix.trim() !== "") return false;

  const headerPart = lastNewlineIdx === -1 ? "" : preamble.slice(0, lastNewlineIdx);
  const headerLines = headerPart ? headerPart.split("\n") : [];
  for (const line of headerLines) {
    const trimmed = line.trim();
    if (trimmed === "") continue;
    if (/^(?:The\s+)?MIT License(?:\s*\(MIT\))?$/i.test(trimmed)) continue;
    if (/^Copyright\b/i.test(trimmed)) continue;
    return false;
  }

  const bodyCompact = normalized.slice(grantIdx).replace(/\s+/g, " ").trim();
  return bodyCompact === CANONICAL_SPDX_MIT_BODY;
}

/**
 * `package.json` に `license` フィールドが欠落しているパッケージ（例: `khroma@2.1.0`）について、
 * パッケージ直下に同梱された全 `LICENSE*` 候補ファイルを検査し、すべてが SPDX 標準 MIT 全文と
 * 完全一致する場合のみ `"MIT"` を返す。1 件でも非標準本文が含まれる場合は `""` を返す。
 */
export function inferNpmLicenseFromBundledFile(pkgDir) {
  if (!pkgDir || !existsSync(pkgDir)) return "";
  let entries;
  try {
    entries = readdirSync(pkgDir).sort(asciiCompare);
  } catch {
    return "";
  }
  const candidateFiles = [];
  for (const entry of entries) {
    if (!LICENSE_FILE_RE.test(entry)) continue;
    const fullPath = path.join(pkgDir, entry);
    let st;
    try {
      st = statSync(fullPath);
    } catch {
      continue;
    }
    if (!st.isFile()) continue;
    candidateFiles.push(fullPath);
  }
  if (candidateFiles.length === 0) return "";
  for (const fullPath of candidateFiles) {
    const raw = readUtf8TextFile(fullPath);
    if (raw === null || !isCanonicalSpdxMitLicenseText(raw)) {
      return "";
    }
  }
  return "MIT";
}

function extractNpmRepoUrl(pkgJson) {
  if (typeof pkgJson.repository === "string") {
    return sanitizeHttpUrl(pkgJson.repository);
  }
  if (pkgJson.repository && typeof pkgJson.repository === "object") {
    const fromRepo = sanitizeHttpUrl(pkgJson.repository.url);
    if (fromRepo) return fromRepo;
  }
  return sanitizeHttpUrl(pkgJson.homepage);
}

export function validateWebPackage(pkgName, version, licenseExpr, pkgMeta = {}) {
  if (WEB_FORBIDDEN_PACKAGES.has(pkgName.toLowerCase())) {
    throw new Error(`商用・禁止 Web パッケージを検出しました: ${pkgName}@${version}`);
  }
  const hasOsConstraint = Array.isArray(pkgMeta?.os) && pkgMeta.os.length > 0;
  const hasCpuConstraint = Array.isArray(pkgMeta?.cpu) && pkgMeta.cpu.length > 0;
  if (hasOsConstraint || hasCpuConstraint) {
    throw new Error(
      `プラットフォーム固有の Web 本番依存を検出しました（クロス OS 決定論生成に未対応）: ${pkgName}@${version}`,
    );
  }
  if (!licenseExpr || !licenseExpr.trim()) {
    throw new Error(`Web パッケージ ${pkgName}@${version} に SPDX license フィールドがありません。`);
  }
  const evalResult = evaluateSpdxExpression(licenseExpr, WEB_ALLOWED_LICENSES);
  if (!evalResult.allowed) {
    throw new Error(
      `未許可の Web ライセンスを検出しました: ${pkgName}@${version} (${licenseExpr})`,
    );
  }
  return evalResult;
}

function resolveNodeModuleDir(fromDir, depName) {
  let current = fromDir;
  while (true) {
    const candidatePkgJson = path.join(current, "node_modules", depName, "package.json");
    if (existsSync(candidatePkgJson)) {
      return realpathSync(path.dirname(candidatePkgJson));
    }
    const parent = path.dirname(current);
    if (parent === current) return null;
    current = parent;
  }
}

function collectWebDependencies(rootDir, spdxDir) {
  const webDir = path.join(rootDir, "apps", "web");
  const webPkgPath = path.join(webDir, "package.json");
  if (!existsSync(webPkgPath)) {
    throw new Error(`apps/web/package.json が見つかりません: ${webPkgPath}`);
  }

  const rootReal = realpathSync(rootDir);
  const packagesRootReal = path.join(rootReal, "packages");
  const webPkg = JSON.parse(readFileSync(webPkgPath, "utf8"));

  const seenDirs = new Set([realpathSync(webDir)]);
  const queue = [{ dir: realpathSync(webDir), pkg: webPkg }];
  const deduped = new Map();

  while (queue.length > 0) {
    const { dir, pkg } = queue.shift();
    const requiredDeps = pkg.dependencies ?? {};
    const optionalDeps = pkg.optionalDependencies ?? {};
    const depNames = [...new Set([...Object.keys(requiredDeps), ...Object.keys(optionalDeps)])].sort(
      asciiCompare,
    );

    for (const depName of depNames) {
      const isRequired = Object.prototype.hasOwnProperty.call(requiredDeps, depName);
      const spec = String(requiredDeps[depName] ?? optionalDeps[depName] ?? "");
      const resolvedDir = resolveNodeModuleDir(dir, depName);
      if (!resolvedDir) {
        if (isRequired) {
          throw new Error(
            `Web 本番依存 "${depName}" を解決できませんでした（corepack pnpm install --frozen-lockfile を先に実行してください）。`,
          );
        }
        continue;
      }

      const depPkg = JSON.parse(readFileSync(path.join(resolvedDir, "package.json"), "utf8"));
      const isInternalWorkspace =
        spec.startsWith("workspace:") ||
        resolvedDir === packagesRootReal ||
        resolvedDir.startsWith(packagesRootReal + path.sep);

      if (!isInternalWorkspace) {
        const pkgName = depPkg.name ?? depName;
        const pkgVersion = depPkg.version ?? "0.0.0";
        const key = `${pkgName}@${pkgVersion}`;

        if (!deduped.has(key)) {
          const licenseExpr =
            extractNpmLicenseString(depPkg) || inferNpmLicenseFromBundledFile(resolvedDir);
          const evalResult = validateWebPackage(pkgName, pkgVersion, licenseExpr, depPkg);
          const { licenseFiles, noticeFiles } = collectPackageTexts(
            resolvedDir,
            null,
            evalResult.chosenIds,
            spdxDir,
            `Web:${key}`,
          );

          deduped.set(key, {
            ecosystem: "web",
            name: pkgName,
            version: pkgVersion,
            licenseExpr,
            chosenSpdxIds: [...evalResult.chosenIds].sort(asciiCompare),
            repositoryUrl: extractNpmRepoUrl(depPkg),
            sourceUrl: `https://www.npmjs.com/package/${pkgName}/v/${encodeURIComponent(pkgVersion)}`,
            isMplException: false,
            licenseFiles,
            noticeFiles,
          });
        }
      }

      if (!seenDirs.has(resolvedDir)) {
        seenDirs.add(resolvedDir);
        queue.push({ dir: resolvedDir, pkg: depPkg });
      }
    }
  }

  return [...deduped.values()].sort(
    (a, b) => asciiCompare(a.name, b.name) || asciiCompare(a.version, b.version),
  );
}

// ---------------------------------------------------------------------------
// 6. SHA-256 集約 & CSP 安全 HTML レンダリング
// ---------------------------------------------------------------------------

export function renderNoticesHtml({ appName, version, rustPackages, webPackages }) {
  const sortedRust = [...rustPackages].sort(
    (a, b) => asciiCompare(a.name, b.name) || asciiCompare(a.version, b.version),
  );
  const sortedWeb = [...webPackages].sort(
    (a, b) => asciiCompare(a.name, b.name) || asciiCompare(a.version, b.version),
  );
  const allPackages = [...sortedRust, ...sortedWeb];

  // パッケージごとに決定論的なアンカー ID を付与する。
  const pkgEntries = allPackages.map((pkg, idx) => ({
    ...pkg,
    anchorId: `pkg-${pkg.ecosystem}-${idx + 1}`,
    licenseRefs: [],
  }));

  // ライセンス本文を SHA-256 で集約（バイト完全一致のみ共有、固有著作権行を含む本文は個別保持）。
  const blocksByHash = new Map();
  const blockIdToHash = new Map();

  for (const pkg of pkgEntries) {
    for (const file of pkg.licenseFiles) {
      const normalizedText = normalizeLf(file.text);
      const sha256 = createHash("sha256").update(normalizedText, "utf8").digest("hex");
      let block = blocksByHash.get(sha256);
      if (!block) {
        let blockId = `lic-${sha256.slice(0, 12)}`;
        if (blockIdToHash.has(blockId) && blockIdToHash.get(blockId) !== sha256) {
          blockId = `lic-${sha256}`;
        }
        blockIdToHash.set(blockId, sha256);
        block = {
          id: blockId,
          sha256,
          text: normalizedText,
          sampleFilename: file.filename,
          refs: [],
        };
        blocksByHash.set(sha256, block);
      }
      block.refs.push({
        anchorId: pkg.anchorId,
        ecosystem: pkg.ecosystem,
        name: pkg.name,
        version: pkg.version,
        filename: file.filename,
      });
      pkg.licenseRefs.push({
        blockId: block.id,
        filename: file.filename,
      });
    }
  }

  // ライセンス式別サマリを集計する。
  const licenseSummaryMap = new Map();
  for (const pkg of pkgEntries) {
    const entry = licenseSummaryMap.get(pkg.licenseExpr) ?? {
      licenseExpr: pkg.licenseExpr,
      rustCount: 0,
      webCount: 0,
    };
    if (pkg.ecosystem === "rust") {
      entry.rustCount += 1;
    } else {
      entry.webCount += 1;
    }
    licenseSummaryMap.set(pkg.licenseExpr, entry);
  }
  const licenseSummary = [...licenseSummaryMap.values()].sort(
    (a, b) =>
      b.rustCount + b.webCount - (a.rustCount + a.webCount) ||
      asciiCompare(a.licenseExpr, b.licenseExpr),
  );

  // 本文ブロックを SHA-256 辞書順で決定論的にソートする。
  const sortedBlocks = [...blocksByHash.values()].sort((a, b) => asciiCompare(a.sha256, b.sha256));
  const mplPackages = pkgEntries.filter((p) => p.isMplException);

  function renderPackageRow(pkg) {
    const licLinks = pkg.licenseRefs
      .map(
        (ref) =>
          `<a href="#${escapeHtml(ref.blockId)}">${escapeHtml(ref.filename)}</a>`,
      )
      .join(", ");

    const sourceParts = [];
    if (pkg.repositoryUrl) {
      sourceParts.push(
        `<a href="${escapeHtml(pkg.repositoryUrl)}" rel="noopener noreferrer">Repository</a>`,
      );
    }
    if (pkg.sourceUrl) {
      sourceParts.push(
        `<a href="${escapeHtml(pkg.sourceUrl)}" rel="noopener noreferrer">${pkg.ecosystem === "rust" ? "crates.io" : "npm"}</a>`,
      );
    }
    const sourceCell = sourceParts.length > 0 ? sourceParts.join(" / ") : "—";

    const extraBlocks = [];
    if (pkg.isMplException) {
      extraBlocks.push(
        `<div class="mpl-note"><strong>MPL-2.0 §3.2 Source Notice:</strong> Unmodified crates.io dependency. Source code is available at <a href="${escapeHtml(pkg.sourceUrl)}" rel="noopener noreferrer">${escapeHtml(pkg.sourceUrl)}</a>${pkg.repositoryUrl ? ` and <a href="${escapeHtml(pkg.repositoryUrl)}" rel="noopener noreferrer">${escapeHtml(pkg.repositoryUrl)}</a>` : ""}.</div>`,
      );
    }
    for (const notice of pkg.noticeFiles) {
      extraBlocks.push(
        `<details class="notice-details"><summary>NOTICE: ${escapeHtml(notice.filename)}</summary><pre>${escapeHtml(notice.text)}</pre></details>`,
      );
    }

    const extraRow =
      extraBlocks.length > 0
        ? `\n<tr class="extra-row"><td colspan="4">${extraBlocks.join("\n")}</td></tr>`
        : "";

    return `<tr id="${escapeHtml(pkg.anchorId)}"><td><code>${escapeHtml(pkg.name)}</code></td><td><code>${escapeHtml(pkg.version)}</code></td><td>${escapeHtml(pkg.licenseExpr)}</td><td>${licLinks} <span class="sep">|</span> ${sourceCell}</td></tr>${extraRow}`;
  }

  const summaryRowsHtml = licenseSummary
    .map(
      (row) =>
        `<tr><td><code>${escapeHtml(row.licenseExpr)}</code></td><td class="num">${row.rustCount}</td><td class="num">${row.webCount}</td><td class="num">${row.rustCount + row.webCount}</td></tr>`,
    )
    .join("\n");

  const rustRowsHtml = pkgEntries
    .filter((p) => p.ecosystem === "rust")
    .map(renderPackageRow)
    .join("\n");

  const webRowsHtml = pkgEntries
    .filter((p) => p.ecosystem === "web")
    .map(renderPackageRow)
    .join("\n");

  const mplSectionHtml =
    mplPackages.length > 0
      ? `<section id="mpl-notices">
<h2>MPL-2.0 Source Availability Notice (MPL-2.0 §3.2)</h2>
<p>The following crates are unmodified third-party dependencies distributed under MPL-2.0. The host application source code remains MIT-licensed.</p>
<ul>
${mplPackages
  .map(
    (p) =>
      `<li><a href="#${escapeHtml(p.anchorId)}"><code>${escapeHtml(p.name)} ${escapeHtml(p.version)}</code></a> — Source: <a href="${escapeHtml(p.sourceUrl)}" rel="noopener noreferrer">${escapeHtml(p.sourceUrl)}</a>${p.repositoryUrl ? ` (Upstream: <a href="${escapeHtml(p.repositoryUrl)}" rel="noopener noreferrer">${escapeHtml(p.repositoryUrl)}</a>)` : ""}</li>`,
  )
  .join("\n")}
</ul>
</section>`
      : "";

  const licenseBlocksHtml = sortedBlocks
    .map((block) => {
      const refLinks = block.refs
        .map(
          (ref) =>
            `<a href="#${escapeHtml(ref.anchorId)}">${escapeHtml(ref.ecosystem)}:${escapeHtml(ref.name)}@${escapeHtml(ref.version)}</a>`,
        )
        .join(", ");
      return `<article id="${escapeHtml(block.id)}" class="license-block">
<details>
<summary><code>${escapeHtml(block.id)}</code> — ${escapeHtml(block.sampleFilename)} (${block.refs.length} package${block.refs.length === 1 ? "" : "s"})</summary>
<p class="ref-list"><strong>Referenced by:</strong> ${refLinks}</p>
<pre>${escapeHtml(block.text)}</pre>
</details>
</article>`;
    })
    .join("\n");

  const html = `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escapeHtml(appName)} ${escapeHtml(version)} — Third-Party Notices</title>
<style>
:root { color-scheme: light dark; --bg: #ffffff; --fg: #1b1f23; --muted: #57606a; --border: #d0d7de; --surface: #f6f8fa; --accent: #0969da; }
@media (prefers-color-scheme: dark) {
  :root { --bg: #0d1117; --fg: #e6edf3; --muted: #8b949e; --border: #30363d; --surface: #161b22; --accent: #58a6ff; }
}
* { box-sizing: border-box; }
body { margin: 0; padding: 24px; font-family: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; line-height: 1.5; background: var(--bg); color: var(--fg); }
main { max-width: 1120px; margin: 0 auto; }
h1, h2 { border-bottom: 1px solid var(--border); padding-bottom: 6px; }
a { color: var(--accent); text-decoration: none; }
a:hover { text-decoration: underline; }
nav ul { display: flex; flex-wrap: wrap; gap: 16px; list-style: none; padding: 0; margin: 12px 0 24px; }
.meta { color: var(--muted); font-size: 0.95rem; }
table { width: 100%; border-collapse: collapse; margin: 12px 0 28px; font-size: 0.9rem; }
th, td { border: 1px solid var(--border); padding: 6px 10px; text-align: left; vertical-align: top; }
th { background: var(--surface); }
td.num, th.num { text-align: right; font-variant-numeric: tabular-nums; }
tr.extra-row td { background: var(--surface); }
code { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 0.88em; }
pre { margin: 10px 0 0; padding: 12px; background: var(--surface); border: 1px solid var(--border); border-radius: 6px; overflow-x: auto; white-space: pre-wrap; word-break: break-word; font-size: 0.82rem; line-height: 1.45; }
details { margin: 6px 0; }
summary { cursor: pointer; font-weight: 600; }
.license-block { border: 1px solid var(--border); border-radius: 6px; padding: 8px 12px; margin: 10px 0; }
.ref-list { font-size: 0.85rem; color: var(--muted); margin: 8px 0; }
.mpl-note { font-size: 0.85rem; padding: 6px 8px; border-left: 3px solid var(--accent); margin: 4px 0; }
.sep { color: var(--muted); margin: 0 4px; }
</style>
</head>
<body>
<main>
<header>
<h1>${escapeHtml(appName)} ${escapeHtml(version)} — Third-Party Software Notices</h1>
<p class="meta">Production dependencies bundled or linked by ${escapeHtml(appName)}: <strong>${sortedRust.length}</strong> Rust crates, <strong>${sortedWeb.length}</strong> Web packages, <strong>${sortedBlocks.length}</strong> deduplicated license text blocks.</p>
<nav aria-label="Sections">
<ul>
<li><a href="#license-summary">License Summary</a></li>
${mplPackages.length > 0 ? '<li><a href="#mpl-notices">MPL-2.0 Notices</a></li>' : ""}
<li><a href="#rust-dependencies">Rust Dependencies (${sortedRust.length})</a></li>
<li><a href="#web-dependencies">Web Dependencies (${sortedWeb.length})</a></li>
<li><a href="#license-texts">License Texts (${sortedBlocks.length})</a></li>
</ul>
</nav>
</header>

<section id="license-summary">
<h2>License Summary</h2>
<table>
<thead><tr><th>SPDX License Expression</th><th class="num">Rust</th><th class="num">Web</th><th class="num">Total</th></tr></thead>
<tbody>
${summaryRowsHtml}
</tbody>
</table>
</section>

${mplSectionHtml}

<section id="rust-dependencies">
<h2>Rust Production Dependencies (${sortedRust.length})</h2>
<table>
<thead><tr><th>Crate</th><th>Version</th><th>License</th><th>License Text &amp; Source</th></tr></thead>
<tbody>
${rustRowsHtml}
</tbody>
</table>
</section>

<section id="web-dependencies">
<h2>Web Production Dependencies (${sortedWeb.length})</h2>
<table>
<thead><tr><th>Package</th><th>Version</th><th>License</th><th>License Text &amp; Source</th></tr></thead>
<tbody>
${webRowsHtml}
</tbody>
</table>
</section>

<section id="license-texts">
<h2>License Texts (${sortedBlocks.length})</h2>
${licenseBlocksHtml}
</section>
</main>
</body>
</html>
`;

  return {
    html: normalizeLf(html),
    stats: {
      rustCount: sortedRust.length,
      webCount: sortedWeb.length,
      licenseBlockCount: sortedBlocks.length,
    },
  };
}

// ---------------------------------------------------------------------------
// 7. 個人情報・ローカルパス漏洩ゼロ自己監査ガード
// ---------------------------------------------------------------------------

export function auditGeneratedHtml(html) {
  const violations = [];
  for (const { name, regex } of LEAK_AUDIT_PATTERNS) {
    const match = regex.exec(html);
    if (match) {
      violations.push({ name, sample: match[0] });
    }
  }
  if (/<script\b/i.test(html)) {
    violations.push({ name: "script-tag", sample: "<script" });
  }
  if (violations.length > 0) {
    const detail = violations.map((v) => `${v.name} ("${v.sample}")`).join(", ");
    throw new Error(`生成 HTML の自己監査に失敗しました（漏洩・禁止パターン検出）: ${detail}`);
  }
}

// ---------------------------------------------------------------------------
// 8. 統合実行 & CLI エントリポイント
// ---------------------------------------------------------------------------

export function generateNotices({ rootDir, spdxDir }) {
  const resolvedRoot = path.resolve(rootDir);
  const resolvedSpdxDir = spdxDir
    ? path.resolve(spdxDir)
    : path.join(resolvedRoot, "scripts", "spdx-licenses");

  const denyPath = path.join(resolvedRoot, "deny.toml");
  if (!existsSync(denyPath)) {
    throw new Error(`deny.toml が見つかりません: ${denyPath}`);
  }
  const denyPolicy = parseDenyToml(readFileSync(denyPath, "utf8"));
  const appName = readBrandAppName(resolvedRoot);
  const version = readVersion(resolvedRoot);

  const rustPackages = collectRustDependencies(resolvedRoot, denyPolicy, resolvedSpdxDir);
  const webPackages = collectWebDependencies(resolvedRoot, resolvedSpdxDir);

  const rendered = renderNoticesHtml({
    appName,
    version,
    rustPackages,
    webPackages,
  });

  auditGeneratedHtml(rendered.html);
  return rendered;
}

function parseCliArgs(argv) {
  let check = false;
  let rootDir = null;
  let outPath = null;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--check") {
      check = true;
    } else if (arg === "--root") {
      const value = argv[i + 1];
      if (!value) throw new Error("--root オプションにはパスを指定してください。");
      rootDir = path.resolve(value);
      i += 1;
    } else if (arg.startsWith("--root=")) {
      rootDir = path.resolve(arg.slice("--root=".length));
    } else if (arg === "--out") {
      const value = argv[i + 1];
      if (!value) throw new Error("--out オプションには出力先パスを指定してください。");
      outPath = path.resolve(value);
      i += 1;
    } else if (arg.startsWith("--out=")) {
      outPath = path.resolve(arg.slice("--out=".length));
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node scripts/generate-third-party-notices.mjs [--check] [--root <dir>] [--out <file>]",
      );
      process.exit(0);
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }

  if (!rootDir) {
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    rootDir = path.resolve(scriptDir, "..");
  }
  if (!outPath) {
    outPath = path.join(rootDir, "THIRD_PARTY_NOTICES.html");
  }
  return { check, rootDir, outPath };
}

function isMainModule() {
  if (!process.argv[1]) return false;
  return path.resolve(fileURLToPath(import.meta.url)) === path.resolve(process.argv[1]);
}

if (isMainModule()) {
  try {
    const { check, rootDir, outPath } = parseCliArgs(process.argv.slice(2));
    const { html, stats } = generateNotices({ rootDir });
    const generatedBuf = Buffer.from(html, "utf8");

    if (check) {
      if (!existsSync(outPath)) {
        console.error(`FAIL: ${outPath} が存在しません。再生成してください。`);
        process.exit(1);
      }
      const existingBuf = readFileSync(outPath);
      if (!existingBuf.equals(generatedBuf)) {
        console.error(
          "FAIL: THIRD_PARTY_NOTICES.html が最新ではありません。`node scripts/generate-third-party-notices.mjs` を実行してください。",
        );
        process.exit(1);
      }
      console.log(
        `OK: THIRD_PARTY_NOTICES.html は最新かつ決定論的に一致しています (Rust=${stats.rustCount}, Web=${stats.webCount}, Blocks=${stats.licenseBlockCount}, Bytes=${generatedBuf.length})`,
      );
    } else {
      mkdirSync(path.dirname(outPath), { recursive: true });
      writeFileSync(outPath, generatedBuf);
      console.log(
        `Generated THIRD_PARTY_NOTICES.html (Rust=${stats.rustCount}, Web=${stats.webCount}, Blocks=${stats.licenseBlockCount}, Bytes=${generatedBuf.length})`,
      );
    }
  } catch (err) {
    console.error(`ERROR: ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }
}

#!/usr/bin/env node
// SimVer (VERSION = MAJOR.MINOR) と各マニフェスト (MAJOR.MINOR.0) の一致を検証する。
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SIMVER_RE = /^\d+\.\d+$/;
const DEP_SECTION_RE =
  /^(?:workspace\.dependencies|dependencies|dev-dependencies|build-dependencies|target\.(?:'[^']*'|"[^"]*"|[^.]+)\.(?:dependencies|dev-dependencies|build-dependencies))$/;
const DEP_SUBTABLE_RE =
  /^(?:workspace\.dependencies|dependencies|dev-dependencies|build-dependencies|target\.(?:'[^']*'|"[^"]*"|[^.]+)\.(?:dependencies|dev-dependencies|build-dependencies))\.(.+)$/;
const WORKSPACE_INLINE_TRUE_RE = /^\{\s*workspace\s*=\s*true\s*\}$/;

function parseArgs(argv) {
  let root = null;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--root") {
      const value = argv[i + 1];
      if (!value) {
        throw new Error("--root オプションにはディレクトリパスを指定してください。");
      }
      root = path.resolve(value);
      i += 1;
    } else if (arg.startsWith("--root=")) {
      const value = arg.slice("--root=".length);
      if (!value) {
        throw new Error("--root オプションにはディレクトリパスを指定してください。");
      }
      root = path.resolve(value);
    } else if (arg === "-h" || arg === "--help") {
      console.log("Usage: node scripts/check-simver.mjs [--root <dir>]");
      process.exit(0);
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }
  if (!root) {
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    root = path.resolve(scriptDir, "..");
  }
  return { root };
}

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

function parseTomlSections(content) {
  const sections = new Map();
  let current = "";
  let arrayIndex = 0;
  sections.set(current, []);

  for (const rawLine of content.split(/\r?\n/)) {
    const line = stripTomlComment(rawLine).trim();
    if (!line) continue;
    const arrayHeaderMatch = /^\[\[([^\[\]]+)\]\]$/.exec(line);
    if (arrayHeaderMatch) {
      current = `[[${arrayHeaderMatch[1].trim()}]]#${arrayIndex}`;
      arrayIndex += 1;
      sections.set(current, []);
      continue;
    }
    const headerMatch = /^\[([^\[\]]+)\]$/.exec(line);
    if (headerMatch) {
      current = headerMatch[1].trim();
      if (!sections.has(current)) {
        sections.set(current, []);
      }
      continue;
    }
    sections.get(current).push(line);
  }
  return sections;
}

function extractInlineString(text, key) {
  const escapedKey = key.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const re = new RegExp(`(?:^|[{,\\s])${escapedKey}\\s*=\\s*(?:"([^"]*)"|'([^']*)')`);
  const match = re.exec(text);
  return match ? (match[1] ?? match[2]) : null;
}

function extractKvLine(lines, key) {
  const escapedKey = key.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const re = new RegExp(`^${escapedKey}\\s*=\\s*(.+)$`);
  for (const line of lines) {
    const match = re.exec(line);
    if (match) {
      return match[1].trim();
    }
  }
  return null;
}

function unquoteTomlString(raw) {
  const match = /^"([^"]*)"$/.exec(raw) || /^'([^']*)'$/.exec(raw);
  return match ? match[1] : null;
}

function listSubdirManifests(root, parentRel, filename) {
  const parentDir = path.join(root, parentRel);
  if (!existsSync(parentDir)) {
    return [];
  }
  const entries = readdirSync(parentDir, { withFileTypes: true });
  const results = [];
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const manifestPath = path.join(parentDir, entry.name, filename);
    if (existsSync(manifestPath)) {
      results.push({
        rel: `${parentRel}/${entry.name}/${filename}`,
        abs: manifestPath,
      });
    }
  }
  results.sort((a, b) => a.rel.localeCompare(b.rel));
  return results;
}

function checkLocalPathDeps(sections, relPath, expected, errors) {
  for (const [sectionName, lines] of sections.entries()) {
    if (DEP_SECTION_RE.test(sectionName)) {
      for (const line of lines) {
        const kv = /^([A-Za-z0-9_-]+)\s*=\s*(\{.*\})$/.exec(line);
        if (!kv) continue;
        const depName = kv[1];
        const tableBody = kv[2];
        const depPath = extractInlineString(tableBody, "path");
        if (depPath === null) continue;
        const depVersion = extractInlineString(tableBody, "version");
        if (depVersion !== null && depVersion !== expected) {
          errors.push({
            file: `${relPath} [${sectionName}].${depName}`,
            actual: depVersion,
            expected,
          });
        }
      }
    } else {
      const subMatch = DEP_SUBTABLE_RE.exec(sectionName);
      if (!subMatch) continue;
      const depPathRaw = extractKvLine(lines, "path");
      if (depPathRaw === null) continue;
      const depVersionRaw = extractKvLine(lines, "version");
      if (depVersionRaw === null) continue;
      const depVersion = unquoteTomlString(depVersionRaw);
      if (depVersion !== expected) {
        errors.push({
          file: `${relPath} [${sectionName}]`,
          actual: depVersion ?? depVersionRaw,
          expected,
        });
      }
    }
  }
}

function checkJsonManifest(absPath, relPath, expected, errors) {
  let raw;
  try {
    raw = readFileSync(absPath, "utf8");
  } catch (err) {
    errors.push({
      file: relPath,
      actual: `読取失敗 (${err.message})`,
      expected,
    });
    return;
  }

  let data;
  try {
    data = JSON.parse(raw);
  } catch (err) {
    errors.push({
      file: relPath,
      actual: `JSON解析失敗 (${err.message})`,
      expected,
    });
    return;
  }

  if (typeof data.version !== "string") {
    errors.push({
      file: relPath,
      actual: data.version === undefined ? "(未定義)" : String(data.version),
      expected,
    });
    return;
  }

  if (data.version !== expected) {
    errors.push({
      file: relPath,
      actual: data.version,
      expected,
    });
  }
}

export function checkSimver(root) {
  const errors = [];
  const versionPath = path.join(root, "VERSION");
  let versionRaw;
  try {
    versionRaw = readFileSync(versionPath, "utf8");
  } catch (err) {
    return {
      ok: false,
      simver: null,
      expected: null,
      checkedCount: 0,
      errors: [
        {
          file: "VERSION",
          actual: `読取失敗 (${err.message})`,
          expected: "MAJOR.MINOR",
        },
      ],
    };
  }

  const normalized = versionRaw.replace(/\r?\n$/, "");
  if (!SIMVER_RE.test(normalized)) {
    return {
      ok: false,
      simver: null,
      expected: null,
      checkedCount: 0,
      errors: [
        {
          file: "VERSION",
          actual: JSON.stringify(normalized),
          expected: "1行の MAJOR.MINOR 形式（例: 0.1）",
        },
      ],
    };
  }

  const simver = normalized;
  const expected = `${simver}.0`;
  let checkedCount = 0;

  // 1. ルート Cargo.toml
  const rootCargoAbs = path.join(root, "Cargo.toml");
  const rootCargoRel = "Cargo.toml";
  checkedCount += 1;
  try {
    const content = readFileSync(rootCargoAbs, "utf8");
    const sections = parseTomlSections(content);
    const wsPkgLines = sections.get("workspace.package");
    if (!wsPkgLines) {
      errors.push({
        file: `${rootCargoRel} [workspace.package]`,
        actual: "(セクション未定義)",
        expected,
      });
    } else {
      const versionRawVal = extractKvLine(wsPkgLines, "version");
      const versionVal = versionRawVal ? unquoteTomlString(versionRawVal) : null;
      if (versionVal !== expected) {
        errors.push({
          file: `${rootCargoRel} [workspace.package]`,
          actual: versionVal ?? versionRawVal ?? "(未定義)",
          expected,
        });
      }
    }
    checkLocalPathDeps(sections, rootCargoRel, expected, errors);
  } catch (err) {
    errors.push({
      file: rootCargoRel,
      actual: `読取失敗 (${err.message})`,
      expected,
    });
  }

  // 2. crates/*/Cargo.toml
  const crateManifests = listSubdirManifests(root, "crates", "Cargo.toml");
  for (const manifest of crateManifests) {
    checkedCount += 1;
    try {
      const content = readFileSync(manifest.abs, "utf8");
      const sections = parseTomlSections(content);
      const pkgLines = sections.get("package");
      if (!pkgLines) {
        errors.push({
          file: `${manifest.rel} [package]`,
          actual: "(セクション未定義)",
          expected,
        });
      } else {
        const wsVersionRaw = extractKvLine(pkgLines, "version.workspace");
        const directVersionRaw = extractKvLine(pkgLines, "version");
        const isWorkspaceInlineTrue =
          directVersionRaw !== null && WORKSPACE_INLINE_TRUE_RE.test(directVersionRaw);
        if (
          (wsVersionRaw === "true" && directVersionRaw === null) ||
          (isWorkspaceInlineTrue && wsVersionRaw === null)
        ) {
          // version.workspace = true / version = { workspace = true } はルート Cargo.toml 継承として許容。
        } else if (directVersionRaw !== null) {
          const directVersion = unquoteTomlString(directVersionRaw);
          if (directVersion !== expected) {
            errors.push({
              file: `${manifest.rel} [package]`,
              actual: directVersion ?? directVersionRaw,
              expected,
            });
          }
        } else {
          errors.push({
            file: `${manifest.rel} [package]`,
            actual: wsVersionRaw ? `version.workspace = ${wsVersionRaw}` : "(version 未定義)",
            expected: `${expected} または version.workspace = true / version = { workspace = true }`,
          });
        }
      }
      checkLocalPathDeps(sections, manifest.rel, expected, errors);
    } catch (err) {
      errors.push({
        file: manifest.rel,
        actual: `読取失敗 (${err.message})`,
        expected,
      });
    }
  }

  // 3. ルート package.json, packages/*/package.json, apps/*/package.json
  const jsonTargets = [
    { rel: "package.json", abs: path.join(root, "package.json") },
    ...listSubdirManifests(root, "packages", "package.json"),
    ...listSubdirManifests(root, "apps", "package.json"),
    {
      rel: "crates/nexum-desktop/tauri.conf.json",
      abs: path.join(root, "crates/nexum-desktop/tauri.conf.json"),
    },
  ];

  for (const target of jsonTargets) {
    checkedCount += 1;
    checkJsonManifest(target.abs, target.rel, expected, errors);
  }

  return {
    ok: errors.length === 0,
    simver,
    expected,
    checkedCount,
    errors,
  };
}

function main() {
  let root;
  try {
    ({ root } = parseArgs(process.argv.slice(2)));
  } catch (err) {
    console.error(`SimVer 検査エラー: ${err.message}`);
    process.exit(1);
  }

  const result = checkSimver(root);
  if (!result.ok) {
    console.error("SimVer 同期検査に失敗しました:");
    for (const err of result.errors) {
      console.error(`  - ${err.file}: 現在値=${err.actual} / 期待値=${err.expected}`);
    }
    process.exit(1);
  }

  console.log(
    `SimVer OK: VERSION=${result.simver} (期待値 ${result.expected}, ${result.checkedCount} ファイル一致)`,
  );
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  main();
}

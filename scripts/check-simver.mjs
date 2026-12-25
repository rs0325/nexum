#!/usr/bin/env node
// SimVer (VERSION = MAJOR.MINOR または MAJOR.MINOR.PATCH) と各マニフェスト (MAJOR.MINOR.0 または MAJOR.MINOR.PATCH) の一致を検証する。
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SIMVER_RE = /^\d+\.\d+(?:\.[1-9]\d*)?$/;
const SIMVER_TAG_RE = /^v(\d+\.\d+(?:\.[1-9]\d*)?)$/;

function toManifestVersion(simver) {
  return simver.split(".").length === 3 ? simver : `${simver}.0`;
}
const DEP_SECTION_RE =
  /^(?:workspace\.dependencies|dependencies|dev-dependencies|build-dependencies|target\.(?:'[^']*'|"[^"]*"|[^.]+)\.(?:dependencies|dev-dependencies|build-dependencies))$/;
const DEP_SUBTABLE_RE =
  /^(?:workspace\.dependencies|dependencies|dev-dependencies|build-dependencies|target\.(?:'[^']*'|"[^"]*"|[^.]+)\.(?:dependencies|dev-dependencies|build-dependencies))\.(.+)$/;
const WORKSPACE_INLINE_TRUE_RE = /^\{\s*workspace\s*=\s*true\s*\}$/;

function parseArgs(argv) {
  let root = null;
  let expectTag = null;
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
    } else if (arg === "--expect-tag") {
      const value = argv[i + 1];
      if (!value) {
        throw new Error("--expect-tag オプションにはタグ名を指定してください（例: v1.0）。");
      }
      expectTag = value;
      i += 1;
    } else if (arg.startsWith("--expect-tag=")) {
      const value = arg.slice("--expect-tag=".length);
      if (!value) {
        throw new Error("--expect-tag オプションにはタグ名を指定してください（例: v1.0）。");
      }
      expectTag = value;
    } else if (arg === "-h" || arg === "--help") {
      console.log("Usage: node scripts/check-simver.mjs [--root <dir>] [--expect-tag <vMAJOR.MINOR|vMAJOR.MINOR.PATCH>]");
      process.exit(0);
    } else {
      throw new Error(`不明な引数です: ${arg}`);
    }
  }
  if (!root) {
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    root = path.resolve(scriptDir, "..");
  }
  return { root, expectTag };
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

function updateBracketDepth(line, state) {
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
    } else if (ch === "{") {
      state.braces += 1;
    } else if (ch === "}") {
      state.braces -= 1;
    } else if (ch === "[") {
      state.brackets += 1;
    } else if (ch === "]") {
      state.brackets -= 1;
    }
  }
}

function joinMultilineTomlLines(rawLines) {
  const joined = [];
  let buffer = "";
  const depth = { braces: 0, brackets: 0 };

  for (const line of rawLines) {
    if (buffer.length > 0) {
      buffer = `${buffer} ${line}`;
    } else {
      buffer = line;
    }
    updateBracketDepth(line, depth);
    if (depth.braces <= 0 && depth.brackets <= 0) {
      joined.push(buffer);
      buffer = "";
      depth.braces = 0;
      depth.brackets = 0;
    }
  }
  if (buffer.length > 0) {
    joined.push(buffer);
  }
  return joined;
}

function parseTomlSections(content) {
  const sections = new Map();
  let current = "";
  let arrayIndex = 0;
  const depth = { braces: 0, brackets: 0 };
  sections.set(current, []);

  for (const rawLine of content.split(/\r?\n/)) {
    const line = stripTomlComment(rawLine).trim();
    if (!line) continue;
    if (depth.braces === 0 && depth.brackets === 0) {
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
    }
    sections.get(current).push(line);
    updateBracketDepth(line, depth);
    if (depth.braces < 0) depth.braces = 0;
    if (depth.brackets < 0) depth.brackets = 0;
  }

  for (const [key, lines] of sections.entries()) {
    sections.set(key, joinMultilineTomlLines(lines));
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

function parseTomlStringArray(raw) {
  const trimmed = raw.trim();
  if (!trimmed.startsWith("[") || !trimmed.endsWith("]")) {
    return null;
  }
  const inner = trimmed.slice(1, -1);
  const items = [];
  const re = /"([^"]*)"|'([^']*)'/g;
  let match;
  while ((match = re.exec(inner)) !== null) {
    items.push(match[1] ?? match[2]);
  }
  return items;
}

function normalizeMemberPath(member) {
  return member.replace(/\\/g, "/").replace(/^\.\//, "").replace(/\/+$/, "");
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
        memberRel: `${parentRel}/${entry.name}`,
        abs: manifestPath,
      });
    }
  }
  results.sort((a, b) => a.rel.localeCompare(b.rel));
  return results;
}

function segmentToGlobRegex(segment) {
  const escaped = segment.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, "[^/]*");
  return new RegExp(`^${escaped}$`);
}

function expandWorkspaceMemberGlob(root, pattern) {
  if (pattern.includes("**") || /[?[\]{}]/.test(pattern)) {
    return {
      matches: [],
      error: "未対応の glob 構文です（単一階層 '*' のみ対応）",
    };
  }

  const segments = pattern.split("/").filter((s) => s.length > 0);
  if (segments.length === 0) {
    return { matches: [], error: "空の glob パターンです" };
  }

  let currentDirs = [{ abs: root, rel: "" }];
  for (const seg of segments) {
    const nextDirs = [];
    if (seg.includes("*")) {
      const re = segmentToGlobRegex(seg);
      for (const dir of currentDirs) {
        if (!existsSync(dir.abs)) continue;
        let entries;
        try {
          entries = readdirSync(dir.abs, { withFileTypes: true });
        } catch {
          continue;
        }
        for (const entry of entries) {
          if (!entry.isDirectory()) continue;
          if (!re.test(entry.name)) continue;
          const nextRel = dir.rel ? `${dir.rel}/${entry.name}` : entry.name;
          nextDirs.push({ abs: path.join(dir.abs, entry.name), rel: nextRel });
        }
      }
    } else {
      for (const dir of currentDirs) {
        const nextAbs = path.join(dir.abs, seg);
        if (!existsSync(nextAbs)) continue;
        const nextRel = dir.rel ? `${dir.rel}/${seg}` : seg;
        nextDirs.push({ abs: nextAbs, rel: nextRel });
      }
    }
    currentDirs = nextDirs;
  }

  const matches = [];
  for (const dir of currentDirs) {
    const manifestPath = path.join(dir.abs, "Cargo.toml");
    if (existsSync(manifestPath)) {
      matches.push({
        rel: `${dir.rel}/Cargo.toml`,
        memberRel: dir.rel,
        abs: manifestPath,
      });
    }
  }
  matches.sort((a, b) => a.rel.localeCompare(b.rel));
  return { matches, error: null };
}

function checkWorkspaceMembers(root, sections, crateManifests, errors) {
  const wsLines = sections.get("workspace");
  if (!wsLines) {
    errors.push({
      file: "Cargo.toml [workspace]",
      actual: "(セクション未定義)",
      expected: "members 定義あり",
    });
    return [];
  }

  const membersRaw = extractKvLine(wsLines, "members");
  if (membersRaw === null) {
    errors.push({
      file: "Cargo.toml [workspace].members",
      actual: "(未定義)",
      expected: "crates/* と一致するメンバー配列",
    });
    return [];
  }

  const members = parseTomlStringArray(membersRaw);
  if (members === null) {
    errors.push({
      file: "Cargo.toml [workspace].members",
      actual: membersRaw,
      expected: "TOML 文字列配列",
    });
    return [];
  }

  const memberSet = new Set();
  const resolvedByMember = new Map();
  for (const rawMember of members) {
    const member = normalizeMemberPath(rawMember);
    if (/[*?[\]{}]/.test(member)) {
      const { matches, error } = expandWorkspaceMemberGlob(root, member);
      if (error) {
        errors.push({
          file: `Cargo.toml [workspace].members (${member})`,
          actual: error,
          expected: "有効なワークスペースメンバー指定または '*' glob",
        });
      } else if (matches.length === 0) {
        errors.push({
          file: `Cargo.toml [workspace].members (${member})`,
          actual: "(glob 一致なし)",
          expected: `${member} に一致する Cargo.toml が存在すること`,
        });
      } else {
        for (const match of matches) {
          memberSet.add(match.memberRel);
          resolvedByMember.set(match.memberRel, match);
        }
      }
      continue;
    }

    memberSet.add(member);
    const manifestPath = path.join(root, member, "Cargo.toml");
    if (!existsSync(manifestPath)) {
      errors.push({
        file: `Cargo.toml [workspace].members (${member})`,
        actual: "(Cargo.toml 未存在)",
        expected: `${member}/Cargo.toml が存在すること`,
      });
    } else {
      resolvedByMember.set(member, {
        rel: `${member}/Cargo.toml`,
        memberRel: member,
        abs: manifestPath,
      });
    }
  }

  for (const manifest of crateManifests) {
    if (!memberSet.has(manifest.memberRel)) {
      errors.push({
        file: `Cargo.toml [workspace].members (${manifest.memberRel})`,
        actual: "(孤立クレート: members 未登録)",
        expected: `[workspace].members に "${manifest.memberRel}" を含めること`,
      });
    }
  }

  return Array.from(resolvedByMember.values()).sort((a, b) => a.rel.localeCompare(b.rel));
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

function checkCargoLock(root, expected, workspacePackageNames, errors) {
  const lockPath = path.join(root, "Cargo.lock");
  if (!existsSync(lockPath)) {
    return false;
  }

  let content;
  try {
    content = readFileSync(lockPath, "utf8");
  } catch (err) {
    errors.push({
      file: "Cargo.lock",
      actual: `読取失敗 (${err.message})`,
      expected,
    });
    return true;
  }

  const sections = parseTomlSections(content);
  for (const [sectionName, lines] of sections.entries()) {
    if (!sectionName.startsWith("[[package]]#")) continue;
    const sourceRaw = extractKvLine(lines, "source");
    if (sourceRaw !== null) continue;
    const nameRaw = extractKvLine(lines, "name");
    const name = nameRaw ? unquoteTomlString(nameRaw) : null;
    if (!name) {
      errors.push({
        file: "Cargo.lock [[package]]",
        actual: nameRaw ?? "(name 未定義)",
        expected: "ワークスペースメンバーの name 定義あり",
      });
      continue;
    }
    if (workspacePackageNames.size > 0 && !workspacePackageNames.has(name)) {
      continue;
    }
    const versionRaw = extractKvLine(lines, "version");
    const version = versionRaw ? unquoteTomlString(versionRaw) : null;
    if (version !== expected) {
      errors.push({
        file: `Cargo.lock [[package]] (${name})`,
        actual: version ?? versionRaw ?? "(未定義)",
        expected,
      });
    }
  }

  return true;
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

export function checkSimver(root, options = {}) {
  const { expectTag = null } = options;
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
          expected: "MAJOR.MINOR (or MAJOR.MINOR.PATCH for patch >= 1)",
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
          expected: "1行の MAJOR.MINOR (or MAJOR.MINOR.PATCH for patch >= 1) 形式（例: 1.10, 1.10.1）",
        },
      ],
    };
  }

  const simver = normalized;
  const expected = toManifestVersion(simver);
  let checkedCount = 0;

  // 0. リリースタグ整合検査 (--expect-tag)
  if (expectTag !== null) {
    const tagMatch = SIMVER_TAG_RE.exec(expectTag);
    if (!tagMatch) {
      errors.push({
        file: "--expect-tag",
        actual: expectTag,
        expected: `v${simver} (vMAJOR.MINOR or vMAJOR.MINOR.PATCH 形式)`,
      });
    } else if (tagMatch[1] !== simver) {
      errors.push({
        file: "--expect-tag",
        actual: expectTag,
        expected: `v${simver}`,
      });
    }
  }

  const crateManifests = listSubdirManifests(root, "crates", "Cargo.toml");
  let resolvedMemberManifests = [];

  // 1. ルート Cargo.toml
  const rootCargoAbs = path.join(root, "Cargo.toml");
  const rootCargoRel = "Cargo.toml";
  checkedCount += 1;
  try {
    const content = readFileSync(rootCargoAbs, "utf8");
    const sections = parseTomlSections(content);
    resolvedMemberManifests = checkWorkspaceMembers(root, sections, crateManifests, errors);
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

  // 2. 全 [workspace].members と crates/* の重複排除和集合の Cargo.toml
  const memberManifestMap = new Map();
  for (const manifest of [...resolvedMemberManifests, ...crateManifests]) {
    if (!memberManifestMap.has(manifest.memberRel)) {
      memberManifestMap.set(manifest.memberRel, manifest);
    }
  }
  const allMemberManifests = Array.from(memberManifestMap.values()).sort((a, b) =>
    a.rel.localeCompare(b.rel),
  );
  const workspacePackageNames = new Set();

  for (const manifest of allMemberManifests) {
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
        const pkgNameRaw = extractKvLine(pkgLines, "name");
        const pkgName = pkgNameRaw ? unquoteTomlString(pkgNameRaw) : null;
        if (pkgName) {
          workspacePackageNames.add(pkgName);
        }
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

  // 3. Cargo.lock (存在時のみローカルワークスペースメンバー版数を検証)
  if (checkCargoLock(root, expected, workspacePackageNames, errors)) {
    checkedCount += 1;
  }

  // 4. ルート package.json, packages/*/package.json, apps/*/package.json, tauri.conf.json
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

  const iosConfig = "apps/ios/Config/Brand.xcconfig";
  checkedCount += 1;
  try {
    const content = readFileSync(path.join(root, iosConfig), "utf8");
    const matches = [...content.matchAll(/^\s*MARKETING_VERSION\s*=\s*(.*?)\s*$/gm)];
    const actual = matches.length === 1 ? matches[0][1] : "(未定義または重複)";
    if (actual !== expected) errors.push({ file: iosConfig, actual, expected });
  } catch (err) {
    errors.push({ file: iosConfig, actual: `読取失敗 (${err.message})`, expected });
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
  let expectTag;
  try {
    ({ root, expectTag } = parseArgs(process.argv.slice(2)));
  } catch (err) {
    console.error(`SimVer 検査エラー: ${err.message}`);
    process.exit(1);
  }

  const result = checkSimver(root, { expectTag });
  if (!result.ok) {
    console.error("SimVer 同期検査に失敗しました:");
    for (const err of result.errors) {
      console.error(`  - ${err.file}: 現在値=${err.actual} / 期待値=${err.expected}`);
    }
    process.exit(1);
  }

  const tagInfo = expectTag ? `, tag=${expectTag}` : "";
  console.log(
    `SimVer OK: VERSION=${result.simver} (期待値 ${result.expected}${tagInfo}, ${result.checkedCount} ファイル一致)`,
  );
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  main();
}

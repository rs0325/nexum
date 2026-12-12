import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, "..");
const checkScript = path.join(scriptDir, "check-simver.mjs");

function runChecker(rootDir) {
  return spawnSync(process.execPath, [checkScript, "--root", rootDir], {
    encoding: "utf8",
  });
}

function writeFile(root, rel, content) {
  const fullPath = path.join(root, rel);
  mkdirSync(path.dirname(fullPath), { recursive: true });
  writeFileSync(fullPath, content, "utf8");
}

function createValidFixture() {
  const dir = mkdtempSync(path.join(os.tmpdir(), "nexum-simver-test-"));
  writeFile(dir, "VERSION", "0.2\n");
  writeFile(
    dir,
    "Cargo.toml",
    [
      "[workspace]",
      'members = ["crates/core", "crates/desktop"]',
      "",
      "[workspace.package]",
      'version = "0.2.0"',
      'edition = "2024"',
      "",
      "[workspace.dependencies]",
      'core = { path = "crates/core", version = "0.2.0" }',
      "",
    ].join("\n"),
  );
  writeFile(
    dir,
    "crates/core/Cargo.toml",
    [
      "[package]",
      'name = "core"',
      "version.workspace = true",
      "",
    ].join("\n"),
  );
  writeFile(
    dir,
    "crates/desktop/Cargo.toml",
    [
      "[package]",
      'name = "desktop"',
      'version = "0.2.0"',
      "",
      "[dev-dependencies]",
      'core = { path = "../core", version = "0.2.0" }',
      "",
    ].join("\n"),
  );
  writeFile(dir, "package.json", JSON.stringify({ name: "fixture", version: "0.2.0" }, null, 2));
  writeFile(
    dir,
    "packages/rpc-types/package.json",
    JSON.stringify({ name: "@fixture/rpc-types", version: "0.2.0" }, null, 2),
  );
  writeFile(
    dir,
    "apps/web/package.json",
    JSON.stringify({ name: "@fixture/web", version: "0.2.0" }, null, 2),
  );
  writeFile(
    dir,
    "crates/nexum-desktop/tauri.conf.json",
    JSON.stringify({ productName: "Fixture", version: "0.2.0" }, null, 2),
  );
  return dir;
}

test("現行リポジトリは SimVer 同期検査を通過する", () => {
  const res = runChecker(repoRoot);
  assert.equal(res.status, 0, `stderr: ${res.stderr}\nstdout: ${res.stdout}`);
  assert.match(res.stdout, /SimVer OK:/);
});

test("正常フィクスチャ（version.workspace = true を含む）は通過する", () => {
  const dir = createValidFixture();
  try {
    const res = runChecker(dir);
    assert.equal(res.status, 0, `stderr: ${res.stderr}\nstdout: ${res.stdout}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("不正な VERSION 形式を検出して非ゼロ終了する", () => {
  for (const invalid of ["v0.2\n", "0.2.0\n", "abc\n", "0.2\n0.3\n", "\n"]) {
    const dir = createValidFixture();
    try {
      writeFile(dir, "VERSION", invalid);
      const res = runChecker(dir);
      assert.notEqual(res.status, 0, `VERSION=${JSON.stringify(invalid)} が通過してしまいました`);
      assert.match(res.stderr, /VERSION/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

test("package.json のバージョン不一致を検出して非ゼロ終了する", () => {
  const targets = ["package.json", "packages/rpc-types/package.json", "apps/web/package.json"];
  for (const target of targets) {
    const dir = createValidFixture();
    try {
      writeFile(dir, target, JSON.stringify({ name: "mismatch", version: "0.1.0" }, null, 2));
      const res = runChecker(dir);
      assert.notEqual(res.status, 0, `${target} の不一致を検出できませんでした`);
      assert.ok(res.stderr.includes(target), `stderr に ${target} が含まれていません: ${res.stderr}`);
      assert.match(res.stderr, /0\.1\.0/);
      assert.match(res.stderr, /0\.2\.0/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

test("tauri.conf.json のバージョン不一致を検出して非ゼロ終了する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "crates/nexum-desktop/tauri.conf.json",
      JSON.stringify({ productName: "Fixture", version: "9.9.9" }, null, 2),
    );
    const res = runChecker(dir);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /tauri\.conf\.json/);
    assert.match(res.stderr, /9\.9\.9/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("ルート Cargo.toml [workspace.package] の不一致を検出して非ゼロ終了する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core"]',
        "",
        "[workspace.package]",
        'version = "0.1.0"',
        "",
      ].join("\n"),
    );
    const res = runChecker(dir);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /Cargo\.toml \[workspace\.package\]/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("クレート個別 version およびローカル path 依存 version の不一致を検出する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "crates/desktop/Cargo.toml",
      [
        "[package]",
        'name = "desktop"',
        'version = "0.3.0"',
        "",
        "[dev-dependencies]",
        'core = { path = "../core", version = "0.1.0" }',
        "",
      ].join("\n"),
    );
    const res = runChecker(dir);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /crates\/desktop\/Cargo\.toml \[package\]/);
    assert.match(res.stderr, /crates\/desktop\/Cargo\.toml \[dev-dependencies\]\.core/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("[dependencies.foo] の直後に [[bin]] (path = ...) がある場合でも誤検知しない", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "crates/desktop/Cargo.toml",
      [
        "[package]",
        'name = "desktop"',
        'version = "0.2.0"',
        "",
        "[dependencies.foo]",
        'version = "1.0.0"',
        "",
        "[[bin]]",
        'name = "desktop-bin"',
        'path = "src/main.rs"',
        "",
      ].join("\n"),
    );
    const res = runChecker(dir);
    assert.equal(res.status, 0, `stderr: ${res.stderr}\nstdout: ${res.stdout}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("[package] の version = { workspace = true } は正常通過する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "crates/core/Cargo.toml",
      [
        "[package]",
        'name = "core"',
        "version = { workspace = true }",
        "",
      ].join("\n"),
    );
    const res = runChecker(dir);
    assert.equal(res.status, 0, `stderr: ${res.stderr}\nstdout: ${res.stdout}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("単一引用符 '0.1.0' と不一致 '0.2.0'（target 依存含む）を正しく判定する", () => {
  const dir = createValidFixture();
  try {
    writeFile(dir, "VERSION", "0.1\n");
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core", "crates/desktop"]',
        "",
        "[workspace.package]",
        "version = '0.1.0'",
        "",
        "[workspace.dependencies]",
        "core = { path = 'crates/core', version = '0.1.0' }",
        "",
      ].join("\n"),
    );
    writeFile(
      dir,
      "crates/desktop/Cargo.toml",
      [
        "[package]",
        'name = "desktop"',
        "version = '0.1.0'",
        "",
        "[target.'cfg(unix)'.dependencies]",
        "core = { path = '../core', version = '0.1.0' }",
        "",
      ].join("\n"),
    );
    writeFile(dir, "package.json", JSON.stringify({ name: "fixture", version: "0.1.0" }, null, 2));
    writeFile(
      dir,
      "packages/rpc-types/package.json",
      JSON.stringify({ name: "@fixture/rpc-types", version: "0.1.0" }, null, 2),
    );
    writeFile(
      dir,
      "apps/web/package.json",
      JSON.stringify({ name: "@fixture/web", version: "0.1.0" }, null, 2),
    );
    writeFile(
      dir,
      "crates/nexum-desktop/tauri.conf.json",
      JSON.stringify({ productName: "Fixture", version: "0.1.0" }, null, 2),
    );

    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    writeFile(
      dir,
      "crates/desktop/Cargo.toml",
      [
        "[package]",
        'name = "desktop"',
        "version = '0.2.0'",
        "",
        "[target.'cfg(unix)'.dependencies]",
        "core = { path = '../core', version = '0.2.0' }",
        "",
      ].join("\n"),
    );
    const ngRes = runChecker(dir);
    assert.notEqual(ngRes.status, 0);
    assert.match(ngRes.stderr, /crates\/desktop\/Cargo\.toml \[package\]/);
    assert.match(ngRes.stderr, /crates\/desktop\/Cargo\.toml \[target\.'cfg\(unix\)'\.dependencies\]\.core/);
    assert.match(ngRes.stderr, /0\.2\.0/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

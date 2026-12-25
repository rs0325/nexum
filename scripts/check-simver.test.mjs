import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, "..");
const checkScript = path.join(scriptDir, "check-simver.mjs");

function runChecker(rootDir, extraArgs = []) {
  return spawnSync(process.execPath, [checkScript, "--root", rootDir, ...extraArgs], {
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
  writeFile(dir, "apps/ios/Config/Brand.xcconfig", "MARKETING_VERSION = 0.2.0\n");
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

test("iOS のバージョン不一致と設定欠落を検出する", () => {
  const dir = createValidFixture();
  try {
    for (const content of ["MARKETING_VERSION = 9.0.0\n", ""]) {
      writeFile(dir, "apps/ios/Config/Brand.xcconfig", content);
      const res = runChecker(dir);
      assert.notEqual(res.status, 0);
      assert.match(res.stderr, /Brand\.xcconfig/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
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
    writeFile(dir, "apps/ios/Config/Brand.xcconfig", "MARKETING_VERSION = 0.1.0\n");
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

test("孤立クレートディレクトリと存在しない workspace.members 定義を双方検出する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "crates/orphan/Cargo.toml",
      [
        "[package]",
        'name = "orphan"',
        "version.workspace = true",
        "",
      ].join("\n"),
    );
    const orphanRes = runChecker(dir);
    assert.notEqual(orphanRes.status, 0);
    assert.match(orphanRes.stderr, /crates\/orphan/);
    assert.match(orphanRes.stderr, /孤立クレート/);

    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        "members = [",
        '    "crates/core",',
        '    "crates/desktop",',
        '    "crates/orphan",',
        '    "crates/missing",',
        "]",
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    const missingRes = runChecker(dir);
    assert.notEqual(missingRes.status, 0);
    assert.match(missingRes.stderr, /crates\/missing/);
    assert.match(missingRes.stderr, /Cargo\.toml 未存在/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("複数行インライン TOML テーブルのローカル path 依存一致・不一致を判定する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core", "crates/desktop"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
        "[workspace.dependencies]",
        "core = {",
        '    path = "crates/core",',
        '    version = "0.2.0",',
        '    features = ["extra"],',
        "}",
        "",
      ].join("\n"),
    );
    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core", "crates/desktop"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
        "[workspace.dependencies]",
        "core = {",
        '    path = "crates/core",',
        '    version = "0.1.0",',
        '    features = ["extra"],',
        "}",
        "",
      ].join("\n"),
    );
    const ngRes = runChecker(dir);
    assert.notEqual(ngRes.status, 0);
    assert.match(ngRes.stderr, /Cargo\.toml \[workspace\.dependencies\]\.core/);
    assert.match(ngRes.stderr, /0\.1\.0/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("Cargo.lock のローカルメンバー版数一致を検証し外部クレートは誤検知しない", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.lock",
      [
        "version = 4",
        "",
        "[[package]]",
        'name = "core"',
        'version = "0.2.0"',
        "",
        "[[package]]",
        'name = "desktop"',
        'version = "0.2.0"',
        "",
        "[[package]]",
        'name = "serde"',
        'version = "1.0.219"',
        'source = "registry+https://github.com/rust-lang/crates.io-index"',
        "",
      ].join("\n"),
    );
    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    writeFile(
      dir,
      "Cargo.lock",
      [
        "version = 4",
        "",
        "[[package]]",
        'name = "core"',
        'version = "0.1.0"',
        "",
        "[[package]]",
        'name = "serde"',
        'version = "1.0.219"',
        'source = "registry+https://github.com/rust-lang/crates.io-index"',
        "",
      ].join("\n"),
    );
    const ngRes = runChecker(dir);
    assert.notEqual(ngRes.status, 0);
    assert.match(ngRes.stderr, /Cargo\.lock \[\[package\]\] \(core\)/);
    assert.match(ngRes.stderr, /0\.1\.0/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("--expect-tag が SimVer タグ一致時に通過し、3 桁タグ・版数不一致・値欠落を拒否する", () => {
  const repoVersion = readFileSync(path.join(repoRoot, "VERSION"), "utf8").trim();
  const expectedTag = `v${repoVersion}`;
  const mismatchTag = repoVersion === "0.1" ? "v0.2" : "v0.1";

  const repoOk = runChecker(repoRoot, ["--expect-tag", expectedTag]);
  assert.equal(repoOk.status, 0, `stderr: ${repoOk.stderr}\nstdout: ${repoOk.stdout}`);
  assert.ok(repoOk.stdout.includes(`tag=${expectedTag}`), `stdout: ${repoOk.stdout}`);

  const repoThreeDigit = runChecker(repoRoot, ["--expect-tag", `${expectedTag}.0`]);
  assert.notEqual(repoThreeDigit.status, 0);
  assert.match(repoThreeDigit.stderr, /--expect-tag/);

  const repoMismatch = runChecker(repoRoot, ["--expect-tag", mismatchTag]);
  assert.notEqual(repoMismatch.status, 0);
  assert.match(repoMismatch.stderr, /--expect-tag/);

  const repoNoPrefix = runChecker(repoRoot, ["--expect-tag", repoVersion]);
  assert.notEqual(repoNoPrefix.status, 0);
  assert.match(repoNoPrefix.stderr, /--expect-tag/);

  const missingArg = runChecker(repoRoot, ["--expect-tag"]);
  assert.notEqual(missingArg.status, 0);
  assert.match(missingArg.stderr, /--expect-tag/);

  const emptyEquals = runChecker(repoRoot, ["--expect-tag="]);
  assert.notEqual(emptyEquals.status, 0);
  assert.match(emptyEquals.stderr, /--expect-tag/);
});

test("crates/ 外の workspace.members (tools/helper) の版数不一致を検出する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core", "crates/desktop", "tools/helper"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    writeFile(
      dir,
      "tools/helper/Cargo.toml",
      [
        "[package]",
        'name = "helper"',
        'version = "0.9.0"',
        "",
      ].join("\n"),
    );
    const ngRes = runChecker(dir);
    assert.notEqual(ngRes.status, 0);
    assert.match(ngRes.stderr, /tools\/helper\/Cargo\.toml \[package\]/);
    assert.match(ngRes.stderr, /0\.9\.0/);

    writeFile(
      dir,
      "tools/helper/Cargo.toml",
      [
        "[package]",
        'name = "helper"',
        "version.workspace = true",
        "",
      ].join("\n"),
    );
    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("[workspace].members の '*' glob 展開と未対応 glob エラーを正しく処理する", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/*"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/*", "tools/*"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    writeFile(
      dir,
      "tools/cli/Cargo.toml",
      [
        "[package]",
        'name = "tool-cli"',
        'version = "0.1.0"',
        "",
      ].join("\n"),
    );
    const ngGlobMember = runChecker(dir);
    assert.notEqual(ngGlobMember.status, 0);
    assert.match(ngGlobMember.stderr, /tools\/cli\/Cargo\.toml \[package\]/);

    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/**"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    const unsupportedGlob = runChecker(dir);
    assert.notEqual(unsupportedGlob.status, 0);
    assert.match(unsupportedGlob.stderr, /未対応の glob/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("文字列内 { } # とコメント混在の複数行インラインテーブルおよび配列内ブラケット行を誤解釈しない", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core", "crates/desktop"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
        "[workspace.dependencies]",
        "core = { # inline table start",
        '    path = "crates/core", # comment with } and [section]',
        '    package = "core-{v1}#tag",',
        "    features = [",
        '        "alpha",',
        "    ],",
        '    version = "0.2.0", # trailing comment',
        "}",
        "",
      ].join("\n"),
    );
    writeFile(
      dir,
      "crates/desktop/Cargo.toml",
      [
        "[package]",
        'name = "desktop"',
        "keywords = [",
        '["not-a-section"]',
        "]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core", "crates/desktop"]',
        "",
        "[workspace.package]",
        'version = "0.2.0"',
        "",
        "[workspace.dependencies]",
        "core = { # inline table start",
        '    path = "crates/core", # comment with } and [section]',
        '    package = "core-{v1}#tag",',
        '    version = "0.1.0", # mismatch',
        "}",
        "",
      ].join("\n"),
    );
    const ngRes = runChecker(dir);
    assert.notEqual(ngRes.status, 0);
    assert.match(ngRes.stderr, /Cargo\.toml \[workspace\.dependencies\]\.core/);
    assert.match(ngRes.stderr, /0\.1\.0/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("Cargo.lock の name 欠落を拒否し非ワークスペースローカルパッケージを誤検知しない", () => {
  const dir = createValidFixture();
  try {
    writeFile(
      dir,
      "Cargo.lock",
      [
        "version = 4",
        "",
        "[[package]]",
        'name = "core"',
        'version = "0.2.0"',
        "",
        "[[package]]",
        'name = "non-workspace-local"',
        'version = "9.9.9"',
        "",
      ].join("\n"),
    );
    const okRes = runChecker(dir);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    writeFile(
      dir,
      "Cargo.lock",
      [
        "version = 4",
        "",
        "[[package]]",
        'version = "0.2.0"',
        "",
      ].join("\n"),
    );
    const ngRes = runChecker(dir);
    assert.notEqual(ngRes.status, 0);
    assert.match(ngRes.stderr, /Cargo\.lock \[\[package\]\]/);
    assert.match(ngRes.stderr, /name 未定義/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("3桁パッチ版 SimVer (1.10.1) の正常系・異常系を正しく検証する", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "nexum-simver-patch-test-"));
  try {
    writeFile(dir, "VERSION", "1.10.1\n");
    writeFile(dir, "apps/ios/Config/Brand.xcconfig", "MARKETING_VERSION = 1.10.1\n");
    writeFile(
      dir,
      "Cargo.toml",
      [
        "[workspace]",
        'members = ["crates/core"]',
        "",
        "[workspace.package]",
        'version = "1.10.1"',
        "",
        "[workspace.dependencies]",
        'core = { path = "crates/core", version = "1.10.1" }',
        "",
      ].join("\n"),
    );
    writeFile(
      dir,
      "crates/core/Cargo.toml",
      ["[package]", 'name = "core"', "version.workspace = true", ""].join("\n"),
    );
    writeFile(dir, "package.json", JSON.stringify({ name: "fixture", version: "1.10.1" }, null, 2));
    writeFile(
      dir,
      "packages/rpc-types/package.json",
      JSON.stringify({ name: "@fixture/rpc-types", version: "1.10.1" }, null, 2),
    );
    writeFile(
      dir,
      "apps/web/package.json",
      JSON.stringify({ name: "@fixture/web", version: "1.10.1" }, null, 2),
    );
    writeFile(
      dir,
      "crates/nexum-desktop/tauri.conf.json",
      JSON.stringify({ productName: "Fixture", version: "1.10.1" }, null, 2),
    );

    const okRes = runChecker(dir, ["--expect-tag", "v1.10.1"]);
    assert.equal(okRes.status, 0, `stderr: ${okRes.stderr}\nstdout: ${okRes.stdout}`);

    const badTagRes = runChecker(dir, ["--expect-tag", "v1.10.1.0"]);
    assert.notEqual(badTagRes.status, 0);
    assert.match(badTagRes.stderr, /--expect-tag/);

    for (const invalid of ["1.10.0\n", "1.10.01\n"]) {
      writeFile(dir, "VERSION", invalid);
      const ngRes = runChecker(dir);
      assert.notEqual(ngRes.status, 0, `VERSION=${JSON.stringify(invalid)} が通過してしまいました`);
      assert.match(ngRes.stderr, /VERSION/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

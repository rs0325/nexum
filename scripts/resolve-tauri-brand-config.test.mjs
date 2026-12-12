import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptDir, "..");
const resolveScript = path.join(scriptDir, "resolve-tauri-brand-config.mjs");

function runResolver(args = []) {
  return spawnSync(process.execPath, [resolveScript, ...args], {
    encoding: "utf8",
  });
}

function writeFile(root, rel, content) {
  const fullPath = path.join(root, rel);
  mkdirSync(path.dirname(fullPath), { recursive: true });
  writeFileSync(fullPath, content, "utf8");
}

function createForkFixture() {
  const dir = mkdtempSync(path.join(os.tmpdir(), "nexum-tauri-brand-test-"));
  writeFile(dir, "VERSION", "1.0\n");
  writeFile(
    dir,
    "branding/brand.toml",
    [
      'app_name = "AcmeForge"',
      'cli_name = "acmeforge"',
      'daemon_name = "acmeforged"',
      'bundle_identifier = "com.example.acmeforge"',
      'repo_url = "https://example.com/acmeforge"',
      'data_dir_name = "acmeforge"',
      "default_daemon_port = 48920",
      "",
    ].join("\n"),
  );
  writeFile(
    dir,
    "crates/nexum-desktop/tauri.conf.json",
    JSON.stringify(
      {
        productName: "Nexum",
        version: "1.0.0",
        identifier: "dev.nexum.desktop",
        app: { windows: [] },
      },
      null,
      2,
    ),
  );
  return dir;
}

function extractSimpleTomlString(content, key) {
  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    if (line.startsWith("[")) break;
    const match = new RegExp(`^${key}\\s*=\\s*(?:"([^"]*)"|'([^']*)')`).exec(line);
    if (match) {
      return match[1] ?? match[2];
    }
  }
  return null;
}

test("リポジトリの branding/brand.toml と VERSION から動的に Tauri ブランド設定を解決する", () => {
  const brandRaw = readFileSync(path.join(repoRoot, "branding", "brand.toml"), "utf8");
  const expectedAppName = extractSimpleTomlString(brandRaw, "app_name");
  const expectedIdentifier = extractSimpleTomlString(brandRaw, "bundle_identifier");
  const expectedSimver = readFileSync(path.join(repoRoot, "VERSION"), "utf8").trim();
  assert.ok(expectedAppName, "branding/brand.toml に app_name が必要");
  assert.ok(expectedIdentifier, "branding/brand.toml に bundle_identifier が必要");

  const res = runResolver(["--root", repoRoot]);
  assert.equal(res.status, 0, `stderr: ${res.stderr}`);
  const parsed = JSON.parse(res.stdout);
  assert.equal(parsed.productName, expectedAppName);
  assert.equal(parsed.version, `${expectedSimver}.0`);
  assert.equal(parsed.identifier, expectedIdentifier);
});

test("架空フォークブランド (AcmeForge) を解決し --out ファイルへ出力できる", () => {
  const dir = createForkFixture();
  try {
    const outFile = path.join(dir, "out", "tauri.brand.json");
    const res = runResolver(["--root", dir, "--out", outFile]);
    assert.equal(res.status, 0, `stderr: ${res.stderr}`);
    assert.equal(res.stdout, "");

    const raw = readFileSync(outFile, "utf8");
    assert.ok(!raw.includes("\r"), "出力ファイルは LF 改行であること");
    const parsed = JSON.parse(raw);
    assert.deepEqual(parsed, {
      productName: "AcmeForge",
      version: "1.0.0",
      identifier: "com.example.acmeforge",
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("tauri.conf.json に静的ウィンドウが存在する場合は先頭ウィンドウの title をブランド名で上書きする", () => {
  const dir = createForkFixture();
  try {
    writeFile(
      dir,
      "crates/nexum-desktop/tauri.conf.json",
      JSON.stringify(
        {
          productName: "Nexum",
          version: "1.0.0",
          identifier: "dev.nexum.desktop",
          app: {
            windows: [{ label: "main", title: "Nexum", width: 1200, height: 800 }],
          },
        },
        null,
        2,
      ),
    );
    const res = runResolver(["--root", dir]);
    assert.equal(res.status, 0, `stderr: ${res.stderr}`);
    const parsed = JSON.parse(res.stdout);
    assert.equal(parsed.productName, "AcmeForge");
    assert.equal(parsed.identifier, "com.example.acmeforge");
    assert.equal(parsed.version, "1.0.0");
    assert.equal(parsed.app.windows[0].title, "AcmeForge");
    assert.equal(parsed.app.windows[0].label, "main");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("必須フィールド欠落または不正 VERSION 時は非ゼロ終了する", () => {
  const missingAppName = createForkFixture();
  try {
    writeFile(
      missingAppName,
      "branding/brand.toml",
      ['bundle_identifier = "com.example.acmeforge"', ""].join("\n"),
    );
    const res = runResolver(["--root", missingAppName]);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /app_name/);
  } finally {
    rmSync(missingAppName, { recursive: true, force: true });
  }

  const missingIdentifier = createForkFixture();
  try {
    writeFile(
      missingIdentifier,
      "branding/brand.toml",
      ['app_name = "AcmeForge"', ""].join("\n"),
    );
    const res = runResolver(["--root", missingIdentifier]);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /bundle_identifier/);
  } finally {
    rmSync(missingIdentifier, { recursive: true, force: true });
  }

  const invalidVersion = createForkFixture();
  try {
    writeFile(invalidVersion, "VERSION", "v1.0.0\n");
    const res = runResolver(["--root", invalidVersion]);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /VERSION/);
  } finally {
    rmSync(invalidVersion, { recursive: true, force: true });
  }
});

test("単一引用符内の不正クォートや未閉鎖文字列を拒否する", () => {
  for (const badLine of [
    "app_name = 'bad'quote'",
    "app_name = 'unclosed",
    'app_name = "bad"quote"',
  ]) {
    const dir = createForkFixture();
    try {
      writeFile(
        dir,
        "branding/brand.toml",
        [badLine, 'bundle_identifier = "com.example.acmeforge"', ""].join("\n"),
      );
      const res = runResolver(["--root", dir]);
      assert.notEqual(res.status, 0, `${badLine} が通過してしまいました`);
      assert.match(res.stderr, /app_name/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

test("--external-bin 指定時のみ bundle.externalBin を出力し、未指定時は後方互換出力を維持する", () => {
  const dir = createForkFixture();
  try {
    // 未指定時は bundle キーを含まない。
    const plainRes = runResolver(["--root", dir]);
    assert.equal(plainRes.status, 0, `stderr: ${plainRes.stderr}`);
    const plainParsed = JSON.parse(plainRes.stdout);
    assert.equal("bundle" in plainParsed, false);

    // 単一 --external-bin + --out 指定時
    const outFile = path.join(dir, "out", "override.json");
    const singleRes = runResolver([
      "--root",
      dir,
      "--external-bin",
      "binaries/nexumd",
      "--out",
      outFile,
    ]);
    assert.equal(singleRes.status, 0, `stderr: ${singleRes.stderr}`);
    const singleParsed = JSON.parse(readFileSync(outFile, "utf8"));
    assert.deepEqual(singleParsed, {
      productName: "AcmeForge",
      version: "1.0.0",
      identifier: "com.example.acmeforge",
      bundle: {
        externalBin: ["binaries/nexumd"],
      },
    });

    // 複数 --external-bin 指定時
    const multiRes = runResolver([
      "--root",
      dir,
      "--external-bin=binaries/nexumd",
      "--external-bin",
      "binaries/nexum",
    ]);
    assert.equal(multiRes.status, 0, `stderr: ${multiRes.stderr}`);
    const multiParsed = JSON.parse(multiRes.stdout);
    assert.deepEqual(multiParsed.bundle, {
      externalBin: ["binaries/nexumd", "binaries/nexum"],
    });

    // 値欠落時は非ゼロ終了する。
    const missingVal = runResolver(["--root", dir, "--external-bin"]);
    assert.notEqual(missingVal.status, 0);
    assert.match(missingVal.stderr, /--external-bin/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

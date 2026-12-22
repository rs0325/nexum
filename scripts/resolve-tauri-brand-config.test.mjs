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

function runResolver(args = [], extraEnv = {}) {
  const env = { ...process.env };
  delete env.TAURI_SIGNING_PRIVATE_KEY;
  delete env.APPLE_CERTIFICATE;
  delete env.APPLE_SIGNING_IDENTITY;
  for (const [k, v] of Object.entries(extraEnv)) {
    if (v === undefined) {
      delete env[k];
    } else {
      env[k] = v;
    }
  }
  return spawnSync(process.execPath, [resolveScript, ...args], {
    encoding: "utf8",
    env,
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
  const expectedManifestVersion =
    expectedSimver.split(".").length === 3 ? expectedSimver : `${expectedSimver}.0`;
  assert.equal(parsed.productName, expectedAppName);
  assert.equal(parsed.version, expectedManifestVersion);
  assert.equal(parsed.identifier, expectedIdentifier);
});

test("3桁パッチ版 VERSION (1.10.1) で version === 1.10.1 を出力する", () => {
  const dir = createForkFixture();
  try {
    writeFile(dir, "VERSION", "1.10.1\n");
    const res = runResolver(["--root", dir]);
    assert.equal(res.status, 0, `stderr: ${res.stderr}`);
    const parsed = JSON.parse(res.stdout);
    assert.equal(parsed.version, "1.10.1");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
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

const TEST_UPDATER_PUBKEY =
  "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKUldSZmFrZXB1YmxpY2tleWZvcnRlc3Rvbmx5MTIzNDU2Nzg5MDEyMzQ1Njc4OTAxMjM0NQo=";
const TEST_UPDATER_ENDPOINT = "https://example.com/acmeforge/releases/latest/download/latest.json";

function createUpdaterForkFixture({
  pubkey = TEST_UPDATER_PUBKEY,
  endpoint = TEST_UPDATER_ENDPOINT,
  includePubkey = true,
  includeEndpoint = true,
} = {}) {
  const dir = createForkFixture();
  const lines = [
    'app_name = "AcmeForge"',
    'cli_name = "acmeforge"',
    'daemon_name = "acmeforged"',
    'bundle_identifier = "com.example.acmeforge"',
    'repo_url = "https://example.com/acmeforge"',
    'data_dir_name = "acmeforge"',
    "default_daemon_port = 48920",
  ];
  if (includeEndpoint) {
    lines.push(`updater_endpoint = ${JSON.stringify(endpoint)}`);
  }
  if (includePubkey) {
    lines.push(`updater_pubkey = ${JSON.stringify(pubkey)}`);
  }
  lines.push("");
  writeFile(dir, "branding/brand.toml", lines.join("\n"));
  return dir;
}

test("アップデータ未指定時は brand.toml に公開鍵があっても現行互換出力を維持する", () => {
  const dir = createUpdaterForkFixture();
  try {
    const res = runResolver(["--root", dir], { TAURI_SIGNING_PRIVATE_KEY: "dummy-signing-key" });
    assert.equal(res.status, 0, `stderr: ${res.stderr}`);
    const parsed = JSON.parse(res.stdout);
    assert.deepEqual(parsed, {
      productName: "AcmeForge",
      version: "1.0.0",
      identifier: "com.example.acmeforge",
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("--updater 指定時: 有効な公開鍵と HTTPS エンドポイントを bundle/plugins に合成出力する", () => {
  const dir = createUpdaterForkFixture();
  try {
    const res = runResolver([
      "--root",
      dir,
      "--external-bin",
      "binaries/acmeforged",
      "--updater",
    ]);
    assert.equal(res.status, 0, `stderr: ${res.stderr}`);
    const parsed = JSON.parse(res.stdout);
    assert.deepEqual(parsed, {
      productName: "AcmeForge",
      version: "1.0.0",
      identifier: "com.example.acmeforge",
      bundle: {
        externalBin: ["binaries/acmeforged"],
        createUpdaterArtifacts: true,
      },
      plugins: {
        updater: {
          pubkey: TEST_UPDATER_PUBKEY,
          endpoints: [TEST_UPDATER_ENDPOINT],
        },
      },
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("--updater 指定時: 公開鍵・エンドポイント欠落・空文字・非 HTTPS URL を非ゼロ終了で拒否する", () => {
  const cases = [
    { name: "pubkey 欠落", opts: { includePubkey: false }, pattern: /updater_pubkey/ },
    { name: "pubkey 空文字", opts: { pubkey: "   " }, pattern: /updater_pubkey/ },
    { name: "endpoint 欠落", opts: { includeEndpoint: false }, pattern: /updater_endpoint/ },
    { name: "endpoint 空文字", opts: { endpoint: "" }, pattern: /updater_endpoint/ },
    {
      name: "endpoint HTTP 非 HTTPS",
      opts: { endpoint: "http://example.com/latest.json" },
      pattern: /https:\/\//,
    },
    {
      name: "endpoint 不正 URL",
      opts: { endpoint: "not-a-valid-url" },
      pattern: /https:\/\//,
    },
  ];
  for (const tc of cases) {
    const dir = createUpdaterForkFixture(tc.opts);
    try {
      const res = runResolver(["--root", dir, "--updater"]);
      assert.notEqual(res.status, 0, `${tc.name} が通過してしまいました`);
      assert.match(res.stderr, tc.pattern);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

test("--updater=auto: 秘密鍵あり＋有効ブランド時のみ有効化し、未設定フォークや鍵なし時は安全スキップする", () => {
  // 1. 有効ブランド + 秘密鍵あり -> 有効化
  const validDir = createUpdaterForkFixture();
  try {
    const enabledRes = runResolver(["--root", validDir, "--updater=auto"], {
      TAURI_SIGNING_PRIVATE_KEY: "dummy-private-key-material",
    });
    assert.equal(enabledRes.status, 0, `stderr: ${enabledRes.stderr}`);
    const enabledParsed = JSON.parse(enabledRes.stdout);
    assert.equal(enabledParsed.bundle?.createUpdaterArtifacts, true);
    assert.deepEqual(enabledParsed.plugins?.updater, {
      pubkey: TEST_UPDATER_PUBKEY,
      endpoints: [TEST_UPDATER_ENDPOINT],
    });

    // 2. 有効ブランド + 秘密鍵未設定 -> 安全スキップ
    const noKeyRes = runResolver(["--root", validDir, "--updater=auto"]);
    assert.equal(noKeyRes.status, 0, `stderr: ${noKeyRes.stderr}`);
    const noKeyParsed = JSON.parse(noKeyRes.stdout);
    assert.equal("bundle" in noKeyParsed, false);
    assert.equal("plugins" in noKeyParsed, false);

    // 3. 有効ブランド + 秘密鍵空白のみ -> 安全スキップ
    const blankKeyRes = runResolver(["--root", validDir, "--updater=auto"], {
      TAURI_SIGNING_PRIVATE_KEY: "   \n\t ",
    });
    assert.equal(blankKeyRes.status, 0, `stderr: ${blankKeyRes.stderr}`);
    const blankKeyParsed = JSON.parse(blankKeyRes.stdout);
    assert.equal("bundle" in blankKeyParsed, false);
    assert.equal("plugins" in blankKeyParsed, false);
  } finally {
    rmSync(validDir, { recursive: true, force: true });
  }

  // 4. アップデータ未設定フォーク + 秘密鍵あり -> 安全スキップ
  const plainForkDir = createForkFixture();
  try {
    const skipRes = runResolver(["--root", plainForkDir, "--updater=auto"], {
      TAURI_SIGNING_PRIVATE_KEY: "dummy-private-key-material",
    });
    assert.equal(skipRes.status, 0, `stderr: ${skipRes.stderr}`);
    const skipParsed = JSON.parse(skipRes.stdout);
    assert.equal("bundle" in skipParsed, false);
    assert.equal("plugins" in skipParsed, false);
  } finally {
    rmSync(plainForkDir, { recursive: true, force: true });
  }

  // 5. 非 HTTPS エンドポイント + 秘密鍵あり -> 安全スキップ
  const httpDir = createUpdaterForkFixture({ endpoint: "http://example.com/latest.json" });
  try {
    const httpRes = runResolver(["--root", httpDir, "--updater=auto"], {
      TAURI_SIGNING_PRIVATE_KEY: "dummy-private-key-material",
    });
    assert.equal(httpRes.status, 0, `stderr: ${httpRes.stderr}`);
    const httpParsed = JSON.parse(httpRes.stdout);
    assert.equal("bundle" in httpParsed, false);
    assert.equal("plugins" in httpParsed, false);
  } finally {
    rmSync(httpDir, { recursive: true, force: true });
  }
});

test("--no-updater 指定時はアップデータ出力を無効化し、不正 --updater= 値はエラー終了する", () => {
  const dir = createUpdaterForkFixture();
  try {
    const offRes = runResolver(["--root", dir, "--updater", "--no-updater"], {
      TAURI_SIGNING_PRIVATE_KEY: "dummy-private-key-material",
    });
    assert.equal(offRes.status, 0, `stderr: ${offRes.stderr}`);
    const offParsed = JSON.parse(offRes.stdout);
    assert.equal("bundle" in offParsed, false);
    assert.equal("plugins" in offParsed, false);

    const badRes = runResolver(["--root", dir, "--updater=invalid"]);
    assert.notEqual(badRes.status, 0);
    assert.match(badRes.stderr, /--updater/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("APPLE_CERTIFICATE 非空かつ APPLE_SIGNING_IDENTITY 未指定/空のときのみ bundle.macOS.signingIdentity: null を出力する", () => {
  const dir = createUpdaterForkFixture();
  try {
    // 1. APPLE_CERTIFICATE のみ非空 -> signingIdentity: null を出力
    const certOnlyRes = runResolver(["--root", dir], {
      APPLE_CERTIFICATE: "base64-cert-payload",
    });
    assert.equal(certOnlyRes.status, 0, `stderr: ${certOnlyRes.stderr}`);
    assert.deepEqual(JSON.parse(certOnlyRes.stdout), {
      productName: "AcmeForge",
      version: "1.0.0",
      identifier: "com.example.acmeforge",
      bundle: {
        macOS: {
          signingIdentity: null,
        },
      },
    });

    // 2. APPLE_CERTIFICATE 非空 + APPLE_SIGNING_IDENTITY 空白のみ + externalBin + updater 合成
    const combinedRes = runResolver(
      ["--root", dir, "--external-bin", "binaries/acmeforged", "--updater"],
      {
        APPLE_CERTIFICATE: "base64-cert-payload",
        APPLE_SIGNING_IDENTITY: "   \t ",
      },
    );
    assert.equal(combinedRes.status, 0, `stderr: ${combinedRes.stderr}`);
    const combinedParsed = JSON.parse(combinedRes.stdout);
    assert.deepEqual(combinedParsed.bundle, {
      externalBin: ["binaries/acmeforged"],
      macOS: {
        signingIdentity: null,
      },
      createUpdaterArtifacts: true,
    });
    assert.deepEqual(combinedParsed.plugins?.updater, {
      pubkey: TEST_UPDATER_PUBKEY,
      endpoints: [TEST_UPDATER_ENDPOINT],
    });

    // 3. APPLE_CERTIFICATE 非空 + APPLE_SIGNING_IDENTITY 非空 -> macOS 上書きを出力しない
    const withIdentityRes = runResolver(["--root", dir], {
      APPLE_CERTIFICATE: "base64-cert-payload",
      APPLE_SIGNING_IDENTITY: "Developer ID Application: Acme Corp (TEAMID)",
    });
    assert.equal(withIdentityRes.status, 0, `stderr: ${withIdentityRes.stderr}`);
    assert.equal("bundle" in JSON.parse(withIdentityRes.stdout), false);

    // 4. APPLE_CERTIFICATE 空白のみ -> 現行出力を維持
    const blankCertRes = runResolver(["--root", dir], {
      APPLE_CERTIFICATE: "  \n ",
    });
    assert.equal(blankCertRes.status, 0, `stderr: ${blankCertRes.stderr}`);
    assert.equal("bundle" in JSON.parse(blankCertRes.stdout), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

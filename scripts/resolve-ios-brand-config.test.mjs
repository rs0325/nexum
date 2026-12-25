import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { resolveIosBrandConfig } from "./resolve-ios-brand-config.mjs";
import { fileURLToPath } from "node:url";

test("ブランド識別子と SimVer を iOS 設定へ反映する", () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "ios-brand-"));
  try {
    mkdirSync(path.join(root, "branding"));
    writeFileSync(path.join(root, "VERSION"), "1.2\n");
    const brand = path.join(root, "branding/brand.toml");
    writeFileSync(brand, 'app_name = "Example"\nbundle_identifier = "org.example.app"\n');
    assert.match(resolveIosBrandConfig(root), /NEXUM_IOS_BUNDLE_ID = org\.example\.app\.ios\n/);
    assert.match(resolveIosBrandConfig(root), /MARKETING_VERSION = 1\.2\.0\n/);
    writeFileSync(brand, 'app_name = "Example"\nbundle_identifier = "org.example.app"\nios_bundle_identifier = "org.example.viewer"\n');
    assert.match(resolveIosBrandConfig(root), /NEXUM_IOS_BUNDLE_ID = org\.example\.viewer\n/);
    writeFileSync(brand, 'app_name = "Example"\nbundle_identifier = "org.example.app"\nios_bundle_identifier = "bad/value"\n');
    assert.throws(() => resolveIosBrandConfig(root));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("生成後の --check は差分と欠落を検出する", () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "ios-brand-check-"));
  const script = fileURLToPath(new URL("./resolve-ios-brand-config.mjs", import.meta.url));
  const run = (...args) => spawnSync(process.execPath, [script, "--root", root, ...args], { encoding: "utf8" });
  try {
    mkdirSync(path.join(root, "branding"));
    writeFileSync(path.join(root, "branding/brand.toml"), 'app_name = "Example"\nbundle_identifier = "org.example.app"\n');
    writeFileSync(path.join(root, "VERSION"), "1.2\n");
    assert.notEqual(run("--check").status, 0);
    assert.equal(run().status, 0);
    assert.equal(run("--check").status, 0);
    writeFileSync(path.join(root, "VERSION"), "1.3\n");
    assert.notEqual(run("--check").status, 0);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

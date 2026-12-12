import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";

import {
  auditGeneratedHtml,
  collectPackageTexts,
  evaluateSpdxExpression,
  loadSpdxFallbackText,
  parseDenyToml,
  renderNoticesHtml,
  validateWebPackage,
} from "./generate-third-party-notices.mjs";

const SAMPLE_DENY_TOML = `
[licenses]
version = 2
allow = [
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-3-Clause",
    "Unicode-3.0",
]

[[licenses.exceptions]]
allow = ["MPL-2.0"]
crate = "selectors"
`;

describe("parseDenyToml & evaluateSpdxExpression", () => {
  it("MIT / OR / AND / 括弧 / WITH / レガシー / 式を正しく評価する", () => {
    const policy = parseDenyToml(SAMPLE_DENY_TOML);

    assert.equal(evaluateSpdxExpression("MIT", policy.allow).allowed, true);
    assert.equal(evaluateSpdxExpression("MIT OR Apache-2.0", policy.allow).allowed, true);
    assert.equal(evaluateSpdxExpression("MIT/Apache-2.0", policy.allow).allowed, true);
    assert.equal(
      evaluateSpdxExpression("(MIT OR Apache-2.0) AND Unicode-3.0", policy.allow).allowed,
      true,
    );
    assert.equal(
      evaluateSpdxExpression("Apache-2.0 WITH LLVM-exception OR MIT", policy.allow).allowed,
      true,
    );

    const gplResult = evaluateSpdxExpression("GPL-3.0-only", policy.allow);
    assert.equal(gplResult.allowed, false);
    assert.deepEqual(gplResult.rejectedIds, ["GPL-3.0-only"]);

    const mixedAnd = evaluateSpdxExpression("MIT AND GPL-3.0-only", policy.allow);
    assert.equal(mixedAnd.allowed, false);
  });

  it("MPL-2.0 は例外指定クレートのみ許可し、非例外クレートは拒否する", () => {
    const policy = parseDenyToml(SAMPLE_DENY_TOML);

    // 非例外クレートでは MPL-2.0 を拒否
    assert.equal(evaluateSpdxExpression("MPL-2.0", policy.allow).allowed, false);

    // 例外クレート (selectors) の許可セット合成では許可
    const selectorsAllowed = new Set([...policy.allow, ...(policy.exceptions.get("selectors") ?? [])]);
    const evalRes = evaluateSpdxExpression("MPL-2.0", selectorsAllowed);
    assert.equal(evalRes.allowed, true);
    assert.deepEqual(evalRes.chosenIds, ["MPL-2.0"]);
  });

  it("[[licenses.exceptions]] にバージョン指定が含まれる場合は明示エラーを送出する", () => {
    const withAtVersion = `
[licenses]
allow = ["MIT"]
[[licenses.exceptions]]
crate = "foo@1.2.3"
allow = ["MPL-2.0"]
`;
    assert.throws(() => parseDenyToml(withAtVersion), /バージョン指定付きクレート/);

    const withVersionKey = `
[licenses]
allow = ["MIT"]
[[licenses.exceptions]]
crate = "foo"
version = "=1.2.3"
allow = ["MPL-2.0"]
`;
    assert.throws(() => parseDenyToml(withVersionKey), /version 指定/);
  });
});

describe("collectPackageTexts & loadSpdxFallbackText", () => {
  it("pkgDir が存在しない場合は明示エラーを送出する", () => {
    const missingDir = path.join(os.tmpdir(), `nexum-missing-${Date.now()}`);
    assert.throws(
      () => collectPackageTexts(missingDir, null, ["MIT"], missingDir, "Rust:missing@0.1.0"),
      /パッケージディレクトリが存在しません/,
    );
  });

  it("explicitLicenseFile の先頭 ./ を正規化しルート走査の LICENSE と重複登録しない", () => {
    const tmpDir = mkdtempSync(path.join(os.tmpdir(), "nexum-notices-test-"));
    try {
      writeFileSync(path.join(tmpDir, "LICENSE"), "MIT License text\n", "utf8");
      const { licenseFiles } = collectPackageTexts(tmpDir, "./LICENSE", ["MIT"], tmpDir, "Rust:dup@0.1.0");
      assert.equal(licenseFiles.length, 1);
      assert.equal(licenseFiles[0].filename, "LICENSE");
    } finally {
      rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it("WITH 例外付き SPDX ID の完全一致ファイルが無い場合、基底ライセンスへ暗黙ダウングレードしない", () => {
    const tmpDir = mkdtempSync(path.join(os.tmpdir(), "nexum-spdx-test-"));
    try {
      writeFileSync(path.join(tmpDir, "Apache-2.0.txt"), "Apache 2.0 base\n", "utf8");
      assert.equal(loadSpdxFallbackText(tmpDir, "Apache-2.0 WITH LLVM-exception"), null);
      assert.throws(
        () => collectPackageTexts(null, null, ["Apache-2.0 WITH LLVM-exception"], tmpDir, "Rust:llvm@0.1.0"),
        /SPDX フォールバック \(Apache-2\.0 WITH LLVM-exception\.txt\) も存在しません/,
      );
    } finally {
      rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});

describe("validateWebPackage", () => {
  it("純 Permissive ライセンスの Web パッケージを許可する", () => {
    assert.equal(validateWebPackage("react", "19.3.1", "MIT").allowed, true);
    assert.equal(validateWebPackage("d3-color", "3.1.1", "ISC").allowed, true);
    assert.equal(validateWebPackage("d3-ease", "3.0.2", "BSD-3-Clause").allowed, true);
  });

  it("商用パッケージおよび未許可ライセンス（MPL-2.0 / GPL 等）を拒否する", () => {
    assert.throws(() => validateWebPackage("dockview-pro", "1.0.0", "MIT"), /商用・禁止/);
    assert.throws(() => validateWebPackage("@xyflow/pro", "1.0.0", "MIT"), /商用・禁止/);
    assert.throws(() => validateWebPackage("some-mpl-pkg", "1.0.0", "MPL-2.0"), /未許可の Web ライセンス/);
    assert.throws(() => validateWebPackage("some-gpl-pkg", "1.0.0", "GPL-3.0-only"), /未許可の Web ライセンス/);
    assert.throws(() => validateWebPackage("unlicensed-pkg", "1.0.0", "UNLICENSED"), /未許可の Web ライセンス/);
  });

  it("os または cpu 制約を持つプラットフォーム固有 Web パッケージを拒否する", () => {
    assert.throws(
      () => validateWebPackage("fsevents", "2.3.3", "MIT", { os: ["darwin"] }),
      /プラットフォーム固有の Web 本番依存/,
    );
    assert.throws(
      () => validateWebPackage("native-cpu-pkg", "1.0.0", "MIT", { cpu: ["x64"] }),
      /プラットフォーム固有の Web 本番依存/,
    );
    assert.equal(validateWebPackage("pure-js", "1.0.0", "MIT", { os: [], cpu: [] }).allowed, true);
  });
});

describe("renderNoticesHtml", () => {
  it("SHA-256 による完全一致本文の集約、固有著作権行の個別保持、HTML エスケープを行う", () => {
    const sharedApache = "Apache License\nVersion 2.0\n";
    const uniqueMitA = "Copyright (c) 2025 Alpha Author\nPermission is hereby granted...\n";
    const uniqueMitB = "Copyright (c) 2025 Beta Author <script>alert(1)</script>\nPermission is hereby granted...\n";

    const rustPackages = [
      {
        ecosystem: "rust",
        name: "crate-a",
        version: "1.0.0",
        licenseExpr: "MIT OR Apache-2.0",
        chosenSpdxIds: ["MIT"],
        repositoryUrl: "https://example.com/crate-a",
        sourceUrl: "https://crates.io/crates/crate-a/1.0.0",
        isMplException: false,
        licenseFiles: [
          { filename: "LICENSE-APACHE", text: sharedApache },
          { filename: "LICENSE-MIT", text: uniqueMitA },
        ],
        noticeFiles: [{ filename: "NOTICE", text: "Notice for crate-a\n" }],
      },
      {
        ecosystem: "rust",
        name: "crate-b",
        version: "2.0.0",
        licenseExpr: "MIT OR Apache-2.0",
        chosenSpdxIds: ["MIT"],
        repositoryUrl: "https://example.com/crate-b",
        sourceUrl: "https://crates.io/crates/crate-b/2.0.0",
        isMplException: false,
        licenseFiles: [
          { filename: "LICENSE-APACHE", text: sharedApache },
          { filename: "LICENSE-MIT", text: uniqueMitB },
        ],
        noticeFiles: [],
      },
    ];

    const { html, stats } = renderNoticesHtml({
      appName: "Nexum",
      version: "1.0",
      rustPackages,
      webPackages: [],
    });

    // 共通 Apache 本文は 1 ブロックに集約され、固有著作権 MIT 2 件は個別保持される => 計 3 ブロック
    assert.equal(stats.licenseBlockCount, 3);
    assert.ok(html.includes("Copyright (c) 2025 Alpha Author"));
    assert.ok(html.includes("Copyright (c) 2025 Beta Author &lt;script&gt;alert(1)&lt;/script&gt;"));
    assert.ok(html.includes("Notice for crate-a"));
    // 生の <script> タグが一切残らないこと
    assert.equal(/<script\b/i.test(html), false);
    // 自己監査を通過すること
    assert.doesNotThrow(() => auditGeneratedHtml(html));
  });

  it("同一入力（入力順が異なる場合も含む）から完全バイト一致の出力を決定論的に生成する", () => {
    const pkg1 = {
      ecosystem: "rust",
      name: "alpha",
      version: "0.1.0",
      licenseExpr: "MIT",
      chosenSpdxIds: ["MIT"],
      repositoryUrl: null,
      sourceUrl: "https://crates.io/crates/alpha/0.1.0",
      isMplException: false,
      licenseFiles: [{ filename: "LICENSE", text: "MIT alpha\n" }],
      noticeFiles: [],
    };
    const pkg2 = {
      ecosystem: "rust",
      name: "zeta",
      version: "0.2.0",
      licenseExpr: "MIT",
      chosenSpdxIds: ["MIT"],
      repositoryUrl: null,
      sourceUrl: "https://crates.io/crates/zeta/0.2.0",
      isMplException: false,
      licenseFiles: [{ filename: "LICENSE", text: "MIT zeta\n" }],
      noticeFiles: [],
    };

    const run1 = renderNoticesHtml({
      appName: "Nexum",
      version: "1.0",
      rustPackages: [pkg1, pkg2],
      webPackages: [],
    });
    const run2 = renderNoticesHtml({
      appName: "Nexum",
      version: "1.0",
      rustPackages: [pkg2, pkg1],
      webPackages: [],
    });

    assert.equal(Buffer.from(run1.html, "utf8").equals(Buffer.from(run2.html, "utf8")), true);
  });
});

describe("auditGeneratedHtml", () => {
  it("ローカルパスや禁止パターンを検出した場合にエラーを送出する", () => {
    const leakySamples = [
      "<p>C:\\Users\\alice\\project</p>",
      "<p>/Users/alice/project</p>",
      "<p>/home/alice/project</p>",
      "<p>.cargo/registry/src/crate</p>",
      "<p>apps/web/node_modules/react</p>",
      "<script>alert(1)</script>",
    ];

    for (const sample of leakySamples) {
      assert.throws(() => auditGeneratedHtml(sample), /自己監査に失敗しました/);
    }
  });

  it("クリーンな HTML は通過する", () => {
    assert.doesNotThrow(() =>
      auditGeneratedHtml("<!DOCTYPE html><html><body><p>Clean notices</p></body></html>"),
    );
  });
});

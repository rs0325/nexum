import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";

import {
  auditGeneratedHtml,
  collectPackageTexts,
  evaluateSpdxExpression,
  inferNpmLicenseFromBundledFile,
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

describe("v1.5 Web ライセンス拡張（Unlicense & 同梱標準 MIT LICENSE フォールバック）", () => {
  it("Unlicense を許可ライセンスとして受理する", () => {
    const res = validateWebPackage("robust-predicates", "3.0.3", "Unlicense", {});
    assert.equal(res.allowed, true);
    assert.deepEqual(res.chosenIds, ["Unlicense"]);
  });

  it("package.json に license がなくても標準 MIT LICENSE 本文が同梱されていれば MIT を推定し、非標準本文は拒否する", () => {
    const canonicalMit = [
      "The MIT License (MIT)",
      "",
      "Copyright (c) 2025 Example Author",
      "",
      "Permission is hereby granted, free of charge, to any person obtaining a copy",
      'of this software and associated documentation files (the "Software"), to deal',
      "in the Software without restriction, including without limitation the rights",
      "to use, copy, modify, merge, publish, distribute, sublicense, and/or sell",
      "copies of the Software, and to permit persons to whom the Software is",
      "furnished to do so, subject to the following conditions:",
      "",
      "The above copyright notice and this permission notice shall be included in all",
      "copies or substantial portions of the Software.",
      "",
      'THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR',
      "IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,",
      "FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE",
      "AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER",
      "LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,",
      "OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE",
      "SOFTWARE.",
    ].join("\n");

    const withTmpDir = (fn) => {
      const tmpDir = mkdtempSync(path.join(os.tmpdir(), "nexum-mit-infer-"));
      try {
        fn(tmpDir);
      } finally {
        rmSync(tmpDir, { recursive: true, force: true });
      }
    };

    // 正例: SPDX 標準 MIT 全文
    withTmpDir((tmpDir) => {
      writeFileSync(path.join(tmpDir, "LICENSE"), canonicalMit, "utf8");
      assert.equal(inferNpmLicenseFromBundledFile(tmpDir), "MIT");
    });

    // 負例 0: 非標準本文
    withTmpDir((tmpDir) => {
      writeFileSync(path.join(tmpDir, "LICENSE"), "Proprietary License - All rights reserved.\n", "utf8");
      assert.equal(inferNpmLicenseFromBundledFile(tmpDir), "");
    });

    // 負例 1: GPLv3 本文＋末尾 MIT 併記
    withTmpDir((tmpDir) => {
      const gplPlusMit = [
        "GNU GENERAL PUBLIC LICENSE",
        "Version 3, 29 June 2007",
        "This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License.",
        "",
        canonicalMit,
      ].join("\n");
      writeFileSync(path.join(tmpDir, "LICENSE"), gplPlusMit, "utf8");
      assert.equal(inferNpmLicenseFromBundledFile(tmpDir), "");
    });

    // 負例 2: JSON License（第 2・第 3 段落の間に "The Software shall be used for Good, not Evil." を挿入）
    withTmpDir((tmpDir) => {
      const jsonLicense = canonicalMit.replace(
        "copies or substantial portions of the Software.\n",
        "copies or substantial portions of the Software.\n\nThe Software shall be used for Good, not Evil.\n",
      );
      writeFileSync(path.join(tmpDir, "LICENSE"), jsonLicense, "utf8");
      assert.equal(inferNpmLicenseFromBundledFile(tmpDir), "");
    });

    // 負例 3: 独自制限追記
    withTmpDir((tmpDir) => {
      const customRestriction = `${canonicalMit}\n\nAdditional clause: except commercial use is prohibited.\n`;
      writeFileSync(path.join(tmpDir, "LICENSE"), customRestriction, "utf8");
      assert.equal(inferNpmLicenseFromBundledFile(tmpDir), "");
    });

    // 負例 4: 複数 LICENSE ファイル共存で片方が非 MIT
    withTmpDir((tmpDir) => {
      writeFileSync(path.join(tmpDir, "LICENSE"), canonicalMit, "utf8");
      writeFileSync(
        path.join(tmpDir, "LICENSE-GPL"),
        "GNU GENERAL PUBLIC LICENSE Version 3\n",
        "utf8",
      );
      assert.equal(inferNpmLicenseFromBundledFile(tmpDir), "");
    });
  });
});

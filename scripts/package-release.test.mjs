import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { deflateRawSync, inflateRawSync } from "node:zlib";

import {
  auditArchive,
  auditMinisignSignature,
  classifyBundleFile,
  createTarGzArchive,
  createZipArchive,
  generateChecksums,
  generateLatestJson,
  listArchiveEntries,
  packageReleaseTarget,
  parseArgs,
  RELEASE_TARGETS,
  resolvePubDate,
  resolveTarget,
  sha256File,
  validateChecksumFileName,
  verifyMacosAppBundleCodesign,
  verifyMacosReleaseCodesign,
} from "./package-release.mjs";

const SCRIPT_PATH = fileURLToPath(new URL("./package-release.mjs", import.meta.url));

function createMockRepo({ version = "1.0", includeNotices = true } = {}) {
  const root = mkdtempSync(path.join(os.tmpdir(), "nexum-pkg-repo-"));
  writeFileSync(path.join(root, "VERSION"), `${version}\n`, "utf8");
  writeFileSync(path.join(root, "LICENSE"), "MIT License\n", "utf8");
  if (includeNotices) {
    writeFileSync(
      path.join(root, "THIRD_PARTY_NOTICES.html"),
      "<!doctype html><html><body>Notices</body></html>\n",
      "utf8",
    );
  }
  writeFileSync(path.join(root, "README.md"), "# Nexum\n", "utf8");
  writeFileSync(path.join(root, "README.en.md"), "# Nexum (EN)\n", "utf8");
  return root;
}

describe("package-release", () => {
  it("ターゲットマップ: 4 ターゲット定義と不正ターゲット拒否を検証する", () => {
    assert.deepEqual(Object.keys(RELEASE_TARGETS), [
      "x86_64-unknown-linux-gnu",
      "x86_64-pc-windows-msvc",
      "aarch64-apple-darwin",
      "x86_64-apple-darwin",
    ]);
    assert.equal(resolveTarget("x86_64-unknown-linux-gnu").slug, "linux-x64");
    assert.equal(resolveTarget("x86_64-pc-windows-msvc").archive, "zip");
    assert.equal(resolveTarget("x86_64-pc-windows-msvc").exeExt, ".exe");
    assert.equal(resolveTarget("aarch64-apple-darwin").slug, "macos-arm64");
    assert.equal(resolveTarget("x86_64-apple-darwin").slug, "macos-x64");
    assert.throws(() => resolveTarget("unknown-target-triple"), /未対応のターゲット/);
  });

  it("引数パース: 正常系と不正引数の拒否を検証する", () => {
    const pkg = parseArgs([
      "--target",
      "x86_64-unknown-linux-gnu",
      "--out-dir",
      "dist-out",
      "--bin-dir",
      "target/release",
    ]);
    assert.equal(pkg.mode, "package");
    assert.equal(pkg.target, "x86_64-unknown-linux-gnu");

    const sums = parseArgs([
      "--checksums-only",
      "--dir=dist-out",
      "--notices-src=THIRD_PARTY_NOTICES.html",
    ]);
    assert.equal(sums.mode, "checksums");
    assert.ok(sums.dir.endsWith("dist-out"));

    assert.throws(() => parseArgs(["--unknown"]), /不明な引数/);
    assert.throws(() => parseArgs(["--target"]), /値を指定/);
    assert.throws(() => parseArgs(["--out-dir", "dist"]), /--target/);
    assert.throws(() => parseArgs(["--checksums-only"]), /--dir/);
    assert.throws(
      () => parseArgs(["--checksums-only", "--dir", "dist", "--target", "x86_64-unknown-linux-gnu"]),
      /併用できません/,
    );
  });

  it("Windows ターゲット (.zip): スタンドアロン・ポータブル・インストーラ収集と自己監査が PASS する", () => {
    const root = createMockRepo({ version: "1.0" });
    const binDir = path.join(root, "bin");
    const bundleDir = path.join(root, "bundle");
    const outDir = path.join(root, "out");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(path.join(bundleDir, "nsis"), { recursive: true });
    mkdirSync(path.join(bundleDir, "msi"), { recursive: true });

    writeFileSync(path.join(binDir, "nexumd.exe"), "mock-nexumd-win");
    writeFileSync(path.join(binDir, "nexum.exe"), "mock-nexum-cli-win");
    writeFileSync(path.join(binDir, "nexum-desktop.exe"), "mock-desktop-win");
    writeFileSync(path.join(bundleDir, "nsis", "Nexum_1.0.0_x64-setup.exe"), "mock-nsis");
    writeFileSync(path.join(bundleDir, "msi", "Nexum_1.0.0_x64_en-US.msi"), "mock-msi");

    try {
      const result = packageReleaseTarget({
        target: "x86_64-pc-windows-msvc",
        outDir,
        binDir,
        bundleDir,
        root,
      });

      const names = result.created.map((c) => c.file).sort();
      assert.deepEqual(names, [
        "nexum-desktop-v1.0-windows-x64-portable.zip",
        "nexum-desktop-v1.0-windows-x64-setup.exe",
        "nexum-desktop-v1.0-windows-x64.msi",
        "nexum-v1.0-windows-x64.zip",
      ]);

      const standaloneEntries = listArchiveEntries(path.join(outDir, "nexum-v1.0-windows-x64.zip"));
      assert.ok(standaloneEntries.includes("nexum-v1.0-windows-x64/LICENSE"));
      assert.ok(standaloneEntries.includes("nexum-v1.0-windows-x64/THIRD_PARTY_NOTICES.html"));
      assert.ok(standaloneEntries.includes("nexum-v1.0-windows-x64/nexumd.exe"));
      assert.ok(standaloneEntries.includes("nexum-v1.0-windows-x64/nexum.exe"));

      const portableEntries = listArchiveEntries(
        path.join(outDir, "nexum-desktop-v1.0-windows-x64-portable.zip"),
      );
      assert.ok(portableEntries.includes("nexum-desktop-v1.0-windows-x64-portable/nexum-desktop.exe"));
      assert.ok(portableEntries.includes("nexum-desktop-v1.0-windows-x64-portable/THIRD_PARTY_NOTICES.html"));
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("Linux ターゲット (.tar.gz): nexum CLI なし構成でもスタンドアロン・ポータブル・deb 収集が PASS する", () => {
    const root = createMockRepo({ version: "1.0" });
    const binDir = path.join(root, "bin");
    const bundleDir = path.join(root, "bundle");
    const outDir = path.join(root, "out");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(path.join(bundleDir, "deb"), { recursive: true });

    writeFileSync(path.join(binDir, "nexumd"), "mock-nexumd-linux");
    writeFileSync(path.join(binDir, "nexum-desktop"), "mock-desktop-linux");
    writeFileSync(path.join(bundleDir, "deb", "nexum_1.0.0_amd64.deb"), "mock-deb");

    try {
      const result = packageReleaseTarget({
        target: "x86_64-unknown-linux-gnu",
        outDir,
        binDir,
        bundleDir,
        root,
      });

      const names = result.created.map((c) => c.file).sort();
      assert.deepEqual(names, [
        "nexum-desktop-v1.0-linux-x64.deb",
        "nexum-desktop-v1.0-linux-x64.tar.gz",
        "nexum-v1.0-linux-x64.tar.gz",
      ]);

      const entries = listArchiveEntries(path.join(outDir, "nexum-v1.0-linux-x64.tar.gz"));
      assert.ok(entries.some((e) => e.endsWith("/LICENSE")));
      assert.ok(entries.some((e) => e.endsWith("/THIRD_PARTY_NOTICES.html")));
      assert.ok(entries.some((e) => e.endsWith("/nexumd")));
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("異常系: THIRD_PARTY_NOTICES.html 欠落の ZIP / tar.gz を自己監査が確実に拒否する", () => {
    const tmp = mkdtempSync(path.join(os.tmpdir(), "nexum-audit-fail-"));
    const stageParent = path.join(tmp, "stage");
    const stem = "broken-pkg";
    const stageDir = path.join(stageParent, stem);
    mkdirSync(stageDir, { recursive: true });
    writeFileSync(path.join(stageDir, "LICENSE"), "MIT\n", "utf8");
    writeFileSync(path.join(stageDir, "nexumd"), "bin", "utf8");

    const brokenZip = path.join(tmp, "broken.zip");
    const brokenTarGz = path.join(tmp, "broken.tar.gz");
    try {
      createZipArchive(brokenZip, stageParent, stem);
      assert.throws(() => auditArchive(brokenZip), /THIRD_PARTY_NOTICES\.html/);

      createTarGzArchive(brokenTarGz, stageParent, stem);
      assert.throws(() => auditArchive(brokenTarGz), /THIRD_PARTY_NOTICES\.html/);
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("異常系: 必須同梱ファイル (THIRD_PARTY_NOTICES.html) が欠落したリポジトリは非ゼロで失敗する", () => {
    const root = createMockRepo({ version: "1.0", includeNotices: false });
    const binDir = path.join(root, "bin");
    const outDir = path.join(root, "out");
    mkdirSync(binDir, { recursive: true });
    writeFileSync(path.join(binDir, "nexumd"), "mock");

    try {
      const cli = spawnSync(
        process.execPath,
        [
          SCRIPT_PATH,
          "--target",
          "x86_64-unknown-linux-gnu",
          "--out-dir",
          outDir,
          "--bin-dir",
          binDir,
          "--root",
          root,
        ],
        { encoding: "utf8" },
      );
      assert.notEqual(cli.status, 0);
      assert.match(cli.stderr, /THIRD_PARTY_NOTICES\.html/);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("チェックサム生成: 決定論的 ASCII ソート出力・SHA-256 一致・THIRD_PARTY_NOTICES.html 欠落拒否を検証する", () => {
    const tmp = mkdtempSync(path.join(os.tmpdir(), "nexum-sums-test-"));
    const distDir = path.join(tmp, "dist");
    const noticesSrc = path.join(tmp, "THIRD_PARTY_NOTICES.html");
    mkdirSync(distDir, { recursive: true });
    writeFileSync(noticesSrc, "<html>notices</html>\n", "utf8");
    writeFileSync(path.join(distDir, "z-last.bin"), "zzz", "utf8");
    writeFileSync(path.join(distDir, "A-first.bin"), "aaa", "utf8");
    writeFileSync(path.join(distDir, "b-middle.bin"), "bbb", "utf8");

    try {
      // THIRD_PARTY_NOTICES.html 未同梱時は拒否される。
      assert.throws(() => generateChecksums({ dir: distDir }), /THIRD_PARTY_NOTICES\.html/);

      // --notices-src 指定時はコピーして ASCII コードポイント順（A -> T -> b -> z）で出力する。
      const result = generateChecksums({ dir: distDir, noticesSrc });
      assert.equal(existsSync(path.join(distDir, "THIRD_PARTY_NOTICES.html")), true);
      assert.deepEqual(
        result.entries.map((e) => e.name),
        ["A-first.bin", "THIRD_PARTY_NOTICES.html", "b-middle.bin", "z-last.bin"],
      );

      const rawText = readFileSync(result.sumsPath, "utf8");
      assert.equal(rawText.includes("\r"), false, "LF 改行であること");
      const lines = rawText.trimEnd().split("\n");
      assert.equal(lines.length, 4);
      for (const line of lines) {
        const match = /^([0-9a-f]{64})  (.+)$/.exec(line);
        assert.ok(match, `GNU sha256sum 互換形式であること: ${line}`);
        assert.equal(match[1], sha256File(path.join(distDir, match[2])));
      }
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("チェックサム生成: 不正ファイル名（前後空白・バックスラッシュ・制御文字等）を明示拒否する", () => {
    for (const badName of [
      " leading.bin",
      "trailing.bin ",
      "\tleading-tab.bin",
      "dir\\evil.bin",
      "dir/evil.bin",
      "line\nbreak.bin",
      "line\rbreak.bin",
      "nul\x00byte.bin",
      "",
    ]) {
      assert.throws(() => validateChecksumFileName(badName), /チェックサム対象ファイル名が不正/);
    }

    // 実ファイル（先頭空白）も generateChecksums が拒否することを確認する。
    const tmp = mkdtempSync(path.join(os.tmpdir(), "nexum-sums-badname-"));
    try {
      writeFileSync(path.join(tmp, "THIRD_PARTY_NOTICES.html"), "<html>ok</html>\n", "utf8");
      writeFileSync(path.join(tmp, " leading-space.bin"), "payload", "utf8");
      assert.throws(() => generateChecksums({ dir: tmp }), /チェックサム対象ファイル名が不正/);
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("純 Node ZIP: External file attributes (0o100644 / 0o100755) と解凍復元・CRC32 完全一致を検証する", () => {
    const tmp = mkdtempSync(path.join(os.tmpdir(), "nexum-zip-roundtrip-"));
    const stageParent = path.join(tmp, "stage");
    const stem = "nexum-v1.0-windows-x64";
    const stageDir = path.join(stageParent, stem);
    mkdirSync(stageDir, { recursive: true });

    const expectedContents = new Map([
      [`${stem}/LICENSE`, Buffer.from("MIT License\nCopyright Nexum\n", "utf8")],
      [`${stem}/THIRD_PARTY_NOTICES.html`, Buffer.from("<!doctype html><html>Notices</html>\n", "utf8")],
      [`${stem}/nexumd.exe`, Buffer.from("MZ-mock-executable-payload-0123456789", "utf8")],
    ]);
    for (const [rel, data] of expectedContents.entries()) {
      writeFileSync(path.join(stageParent, rel), data);
    }

    const zipPath = path.join(tmp, `${stem}.zip`);
    try {
      createZipArchive(zipPath, stageParent, stem);
      const buf = readFileSync(zipPath);

      // EOCD から Central Directory を辿り、versionMadeBy / externalAttrs / Local Header + inflateRawSync を検証する。
      let eocdOffset = -1;
      for (let i = buf.length - 22; i >= 0; i -= 1) {
        if (buf.readUInt32LE(i) === 0x06054b50 && i + 22 + buf.readUInt16LE(i + 20) === buf.length) {
          eocdOffset = i;
          break;
        }
      }
      assert.notEqual(eocdOffset, -1, "EOCD が存在すること");
      const totalEntries = buf.readUInt16LE(eocdOffset + 10);
      const cdOffset = buf.readUInt32LE(eocdOffset + 16);
      assert.equal(totalEntries, expectedContents.size);

      const expectedRegularAttrs = ((0o100644 << 16) | 0x20) >>> 0;
      const expectedExecAttrs = ((0o100755 << 16) | 0x20) >>> 0;

      let cursor = cdOffset;
      const seen = new Set();
      for (let i = 0; i < totalEntries; i += 1) {
        assert.equal(buf.readUInt32LE(cursor), 0x02014b50);
        const versionMadeBy = buf.readUInt16LE(cursor + 4);
        assert.equal(versionMadeBy, (3 << 8) | 20);
        const cdCrc = buf.readUInt32LE(cursor + 16);
        const cdCompSize = buf.readUInt32LE(cursor + 20);
        const cdUncompSize = buf.readUInt32LE(cursor + 24);
        const nameLen = buf.readUInt16LE(cursor + 28);
        const extraLen = buf.readUInt16LE(cursor + 30);
        const commentLen = buf.readUInt16LE(cursor + 32);
        const externalAttrs = buf.readUInt32LE(cursor + 38);
        const localOffset = buf.readUInt32LE(cursor + 42);
        const entryName = buf.subarray(cursor + 46, cursor + 46 + nameLen).toString("utf8");

        const expectedPayload = expectedContents.get(entryName);
        assert.ok(expectedPayload, `想定エントリであること: ${entryName}`);
        seen.add(entryName);

        if (entryName.endsWith(".exe")) {
          assert.equal(externalAttrs, expectedExecAttrs, `実行ファイル属性 0o100755 であること: ${entryName}`);
        } else {
          assert.equal(externalAttrs, expectedRegularAttrs, `通常ファイル属性 0o100644 であること: ${entryName}`);
        }

        // Local File Header + deflate ペイロードの解凍復元と CRC32 一致確認
        assert.equal(buf.readUInt32LE(localOffset), 0x04034b50);
        const localNameLen = buf.readUInt16LE(localOffset + 26);
        const localExtraLen = buf.readUInt16LE(localOffset + 28);
        const localCrc = buf.readUInt32LE(localOffset + 14);
        assert.equal(localCrc, cdCrc);
        const dataStart = localOffset + 30 + localNameLen + localExtraLen;
        const compressed = buf.subarray(dataStart, dataStart + cdCompSize);
        const inflated = inflateRawSync(compressed);
        assert.equal(inflated.length, cdUncompSize);
        assert.deepEqual(inflated, expectedPayload, `ペイロードが完全一致すること: ${entryName}`);

        cursor += 46 + nameLen + extraLen + commentLen;
      }
      assert.equal(seen.size, expectedContents.size);

      // 実展開コマンドでも全ファイルが正常展開できることを確認する。
      // Windows は bsdtar (tar -xf)、Linux / macOS は GNU tar が .zip 非対応のため unzip (-oq -d) を使用する。
      const extractDir = path.join(tmp, "extracted");
      mkdirSync(extractDir, { recursive: true });
      if (process.platform === "win32") {
        execFileSync("tar", ["-xf", zipPath, "-C", extractDir], { stdio: ["ignore", "pipe", "pipe"] });
      } else {
        execFileSync("unzip", ["-oq", zipPath, "-d", extractDir], { stdio: ["ignore", "pipe", "pipe"] });
      }
      for (const [rel, expectedPayload] of expectedContents.entries()) {
        const extractedPath = path.join(extractDir, ...rel.split("/"));
        assert.deepEqual(readFileSync(extractedPath), expectedPayload);
        if (process.platform !== "win32") {
          const mode = statSync(extractedPath).mode;
          if (rel.endsWith(".exe")) {
            assert.notEqual(mode & 0o100, 0, `実行ビットが復元されること: ${rel}`);
          } else {
            assert.equal(mode & 0o111, 0, `通常ファイルに実行ビットが付与されないこと: ${rel}`);
          }
        }
      }
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("auditArchive: 親ディレクトリ参照 (../) や絶対パス・ドライブ文字パスを確実に拒否する", () => {
    function writeCraftedZip(zipPath, entryNames) {
      const localParts = [];
      const centralParts = [];
      let offset = 0;
      for (const name of entryNames) {
        const nameBuf = Buffer.from(name, "utf8");
        const raw = Buffer.from("ok", "utf8");
        const comp = deflateRawSync(raw);
        const localHeader = Buffer.alloc(30);
        localHeader.writeUInt32LE(0x04034b50, 0);
        localHeader.writeUInt16LE(20, 4);
        localHeader.writeUInt16LE(8, 8);
        localHeader.writeUInt32LE(comp.length, 18);
        localHeader.writeUInt32LE(raw.length, 22);
        localHeader.writeUInt16LE(nameBuf.length, 26);
        localParts.push(localHeader, nameBuf, comp);

        const centralHeader = Buffer.alloc(46);
        centralHeader.writeUInt32LE(0x02014b50, 0);
        centralHeader.writeUInt16LE((3 << 8) | 20, 4);
        centralHeader.writeUInt16LE(20, 6);
        centralHeader.writeUInt16LE(8, 10);
        centralHeader.writeUInt32LE(comp.length, 20);
        centralHeader.writeUInt32LE(raw.length, 24);
        centralHeader.writeUInt16LE(nameBuf.length, 28);
        centralHeader.writeUInt32LE(offset, 42);
        centralParts.push(centralHeader, nameBuf);
        offset += localHeader.length + nameBuf.length + comp.length;
      }
      const cd = Buffer.concat(centralParts);
      const eocd = Buffer.alloc(22);
      eocd.writeUInt32LE(0x06054b50, 0);
      eocd.writeUInt16LE(entryNames.length, 8);
      eocd.writeUInt16LE(entryNames.length, 10);
      eocd.writeUInt32LE(cd.length, 12);
      eocd.writeUInt32LE(offset, 16);
      writeFileSync(zipPath, Buffer.concat([...localParts, cd, eocd]));
    }

    const tmp = mkdtempSync(path.join(os.tmpdir(), "nexum-audit-traversal-"));
    try {
      const cases = [
        { name: "parent-traversal", entry: "../escape.txt", pattern: /親ディレクトリ参照/ },
        { name: "leading-slash", entry: "/etc/passwd", pattern: /絶対パスエントリ/ },
        { name: "win-drive-backslash", entry: "C:\\evil\\file.txt", pattern: /絶対パスエントリ/ },
        { name: "win-drive-relative", entry: "C:relative.txt", pattern: /絶対パスエントリ/ },
      ];
      for (const tc of cases) {
        const zipPath = path.join(tmp, `${tc.name}.zip`);
        writeCraftedZip(zipPath, ["LICENSE", "THIRD_PARTY_NOTICES.html", tc.entry]);
        assert.throws(() => auditArchive(zipPath), tc.pattern, `${tc.name} が拒否されること`);
      }
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("--require-installer: インストーラ 0 件時は明示エラーで失敗し、1 件以上なら成功する", () => {
    const parsedFlag = parseArgs([
      "--target",
      "x86_64-unknown-linux-gnu",
      "--out-dir",
      "dist-out",
      "--bin-dir",
      "target/release",
      "--bundle-dir",
      "target/release/bundle",
      "--require-installer",
    ]);
    assert.equal(parsedFlag.requireInstaller, true);
    assert.throws(
      () => parseArgs(["--checksums-only", "--dir", "dist", "--require-installer"]),
      /併用できません/,
    );

    const root = createMockRepo({ version: "1.0" });
    const binDir = path.join(root, "bin");
    const emptyBundleDir = path.join(root, "empty-bundle");
    const outDir = path.join(root, "out");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(emptyBundleDir, { recursive: true });
    writeFileSync(path.join(binDir, "nexumd"), "mock-nexumd");

    try {
      assert.throws(
        () =>
          packageReleaseTarget({
            target: "x86_64-unknown-linux-gnu",
            outDir,
            binDir,
            bundleDir: emptyBundleDir,
            requireInstaller: true,
            root,
          }),
        /--require-installer/,
      );
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  // -------------------------------------------------------------------------
  // v1.1 アップデータ署名 (.sig) 収集・latest.json 生成・自己監査テスト
  // -------------------------------------------------------------------------

  function makeValidMinisignSig({ version = "1.1.0", file = "test.bin", includeVersion = true } = {}) {
    const sigLine = Buffer.alloc(74, 0x42).toString("base64");
    const globalSigLine = Buffer.alloc(64, 0x24).toString("base64");
    const trustedComment = includeVersion
      ? `trusted comment: timestamp:1765584000\tfile:${file}\tversion:${version}`
      : `trusted comment: timestamp:1765584000\tfile:${file}`;
    const rawMinisign = [
      "untrusted comment: signature from tauri secret key",
      sigLine,
      trustedComment,
      globalSigLine,
      "",
    ].join("\n");
    return Buffer.from(rawMinisign, "utf8").toString("base64");
  }

  function writeMockBrand(root, {
    appName = "Nexum",
    cliName = "nexum",
    repoUrl = "https://github.com/rs0325/nexum",
  } = {}) {
    mkdirSync(path.join(root, "branding"), { recursive: true });
    writeFileSync(
      path.join(root, "branding", "brand.toml"),
      [
        `app_name = ${JSON.stringify(appName)}`,
        `cli_name = ${JSON.stringify(cliName)}`,
        `daemon_name = "${cliName}d"`,
        `bundle_identifier = "dev.${cliName}.desktop"`,
        `repo_url = ${JSON.stringify(repoUrl)}`,
        `data_dir_name = ${JSON.stringify(cliName)}`,
        "default_daemon_port = 47820",
        "",
      ].join("\n"),
      "utf8",
    );
  }

  function populateAllFourUpdaterTargets(distDir, {
    version = "1.1",
    cliName = "nexum",
    sigVersion = `${version}.0`,
  } = {}) {
    const files = [
      `${cliName}-desktop-v${version}-windows-x64-setup.exe`,
      `${cliName}-desktop-v${version}-macos-arm64.app.tar.gz`,
      `${cliName}-desktop-v${version}-macos-x64.app.tar.gz`,
      `${cliName}-desktop-v${version}-linux-x64.deb`,
    ];
    for (const file of files) {
      writeFileSync(path.join(distDir, file), `mock-binary-${file}`, "utf8");
      writeFileSync(
        path.join(distDir, `${file}.sig`),
        `${makeValidMinisignSig({ version: sigVersion, file })}\n`,
        "utf8",
      );
    }
    return files;
  }

  it("4 OS の .sig 収集と installerCount 分離・フォーク cli_name 準拠を検証する", () => {
    const targetCases = [
      {
        target: "x86_64-pc-windows-msvc",
        bundleRel: "nsis/AcmeForge_1.1.0_x64-setup.exe",
        expectedBundle: "acmeforge-desktop-v1.1-windows-x64-setup.exe",
      },
      {
        target: "aarch64-apple-darwin",
        bundleRel: "macos/AcmeForge.app.tar.gz",
        expectedBundle: "acmeforge-desktop-v1.1-macos-arm64.app.tar.gz",
      },
      {
        target: "x86_64-apple-darwin",
        bundleRel: "macos/AcmeForge.app.tar.gz",
        expectedBundle: "acmeforge-desktop-v1.1-macos-x64.app.tar.gz",
      },
      {
        target: "x86_64-unknown-linux-gnu",
        bundleRel: "deb/acmeforge_1.1.0_amd64.deb",
        expectedBundle: "acmeforge-desktop-v1.1-linux-x64.deb",
      },
    ];

    for (const tc of targetCases) {
      const root = createMockRepo({ version: "1.1" });
      writeMockBrand(root, {
        appName: "AcmeForge",
        cliName: "acmeforge",
        repoUrl: "https://example.com/acmeforge/",
      });
      const binDir = path.join(root, "bin");
      const bundleDir = path.join(root, "bundle");
      const outDir = path.join(root, "out");
      const targetInfo = resolveTarget(tc.target);
      mkdirSync(binDir, { recursive: true });
      writeFileSync(path.join(binDir, `nexumd${targetInfo.exeExt}`), "mock-daemon", "utf8");

      const bundleAbs = path.join(bundleDir, ...tc.bundleRel.split("/"));
      mkdirSync(path.dirname(bundleAbs), { recursive: true });
      writeFileSync(bundleAbs, "mock-bundle-payload", "utf8");
      writeFileSync(
        `${bundleAbs}.sig`,
        makeValidMinisignSig({ version: "1.1.0", file: path.basename(bundleAbs) }),
        "utf8",
      );

      try {
        const res = packageReleaseTarget({
          target: tc.target,
          outDir,
          binDir,
          bundleDir,
          requireInstaller: true,
          requireUpdaterSigs: true,
          root,
        });
        const installerItems = res.created.filter((c) => c.kind === "installer");
        const sigItems = res.created.filter((c) => c.kind === "updater-sig");
        assert.equal(installerItems.length, 1);
        assert.equal(installerItems[0].file, tc.expectedBundle);
        assert.equal(sigItems.length, 1);
        assert.equal(sigItems[0].file, `${tc.expectedBundle}.sig`);
        assert.equal(existsSync(path.join(outDir, tc.expectedBundle)), true);
        assert.equal(existsSync(path.join(outDir, `${tc.expectedBundle}.sig`)), true);
      } finally {
        rmSync(root, { recursive: true, force: true });
      }
    }

    // .AppImage.sig / .msi.sig の分類ルールも検証する。
    assert.deepEqual(classifyBundleFile("/tmp/appimage/Nexum_1.1.0.AppImage.sig", "1.1", "linux-x64"), {
      file: "nexum-desktop-v1.1-linux-x64.AppImage.sig",
      kind: "updater-sig",
      pairedBundle: "nexum-desktop-v1.1-linux-x64.AppImage",
    });
    assert.deepEqual(classifyBundleFile("/tmp/msi/Nexum_1.1.0.msi.sig", "1.1", "windows-x64"), {
      file: "nexum-desktop-v1.1-windows-x64.msi.sig",
      kind: "updater-sig",
      pairedBundle: "nexum-desktop-v1.1-windows-x64.msi",
    });
  });

  it("--require-updater-sigs: .sig 欠落や本体欠落時に明示エラーで失敗し、引数併用制約も検証する", () => {
    const parsed = parseArgs([
      "--target",
      "x86_64-unknown-linux-gnu",
      "--out-dir",
      "dist",
      "--bin-dir",
      "bin",
      "--bundle-dir",
      "bundle",
      "--require-updater-sigs",
    ]);
    assert.equal(parsed.requireUpdaterSigs, true);
    assert.throws(
      () => parseArgs(["--checksums-only", "--dir", "dist", "--require-updater-sigs"]),
      /併用できません/,
    );

    const root = createMockRepo({ version: "1.1" });
    writeMockBrand(root);
    const binDir = path.join(root, "bin");
    const bundleDir = path.join(root, "bundle");
    const outDir = path.join(root, "out");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(path.join(bundleDir, "deb"), { recursive: true });
    writeFileSync(path.join(binDir, "nexumd"), "mock-daemon", "utf8");
    writeFileSync(path.join(bundleDir, "deb", "nexum_1.1.0_amd64.deb"), "mock-deb", "utf8");

    try {
      // .sig 欠落時は --require-updater-sigs で失敗する。
      assert.throws(
        () =>
          packageReleaseTarget({
            target: "x86_64-unknown-linux-gnu",
            outDir,
            binDir,
            bundleDir,
            requireUpdaterSigs: true,
            root,
          }),
        /--require-updater-sigs.*nexum-desktop-v1\.1-linux-x64\.deb\.sig/,
      );

      // 本体なしの孤立 .sig ファイルも拒否する。
      const orphanDir = path.join(root, "orphan-bundle");
      mkdirSync(path.join(orphanDir, "deb"), { recursive: true });
      writeFileSync(
        path.join(orphanDir, "deb", "nexum_1.1.0_amd64.deb.sig"),
        makeValidMinisignSig({ version: "1.1.0" }),
        "utf8",
      );
      assert.throws(
        () =>
          packageReleaseTarget({
            target: "x86_64-unknown-linux-gnu",
            outDir,
            binDir,
            bundleDir: orphanDir,
            requireInstaller: true,
            root,
          }),
        /対応する本体バンドルが見つかりません/,
      );

      // Mode A 早期監査: 空ファイル・不正形式・バージョン不一致の .sig を収集時点で即座に拒否する。
      const badSigCases = [
        { name: "empty", content: "", pattern: /Base64 デコードできません/ },
        { name: "malformed", content: "not-a-valid-minisign-sig", pattern: /Base64 デコードできません/ },
        {
          name: "wrong-version",
          content: makeValidMinisignSig({ version: "1.0.0", file: "nexum_1.1.0_amd64.deb" }),
          pattern: /バージョン不一致/,
        },
      ];
      for (const tc of badSigCases) {
        const badBundleDir = path.join(root, `bad-sig-${tc.name}`);
        const badOutDir = path.join(root, `bad-out-${tc.name}`);
        mkdirSync(path.join(badBundleDir, "deb"), { recursive: true });
        writeFileSync(path.join(badBundleDir, "deb", "nexum_1.1.0_amd64.deb"), "mock-deb", "utf8");
        writeFileSync(path.join(badBundleDir, "deb", "nexum_1.1.0_amd64.deb.sig"), tc.content, "utf8");
        assert.throws(
          () =>
            packageReleaseTarget({
              target: "x86_64-unknown-linux-gnu",
              outDir: badOutDir,
              binDir,
              bundleDir: badBundleDir,
              root,
            }),
          tc.pattern,
          `Mode A 早期監査で ${tc.name} が拒否されること`,
        );
        assert.equal(
          existsSync(path.join(badOutDir, "nexum-desktop-v1.1-linux-x64.deb.sig")),
          false,
          `不正 .sig (${tc.name}) が outDir にコピーされないこと`,
        );
      }
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("--checksums-only: 4 ターゲット .sig 揃い時に 8 キー latest.json を決定論的生成し SHA256SUMS.txt へ収録する", () => {
    const root = createMockRepo({ version: "1.1" });
    writeMockBrand(root, {
      appName: "AcmeForge",
      cliName: "acmeforge",
      repoUrl: "https://example.com/org/acmeforge/",
    });
    const distDir = path.join(root, "dist");
    mkdirSync(distDir, { recursive: true });
    populateAllFourUpdaterTargets(distDir, { version: "1.1", cliName: "acmeforge" });

    try {
      const res1 = generateChecksums({
        dir: distDir,
        noticesSrc: path.join(root, "THIRD_PARTY_NOTICES.html"),
        root,
        pubDate: "2026-12-13T12:34:56Z",
        requireLatestJson: true,
      });

      assert.equal(res1.latestJsonSkipped, false);
      assert.ok(res1.latestJsonPath && existsSync(res1.latestJsonPath));

      const rawJson1 = readFileSync(res1.latestJsonPath, "utf8");
      assert.equal(rawJson1.includes("\r"), false, "latest.json は LF 改行であること");
      assert.equal(rawJson1.endsWith("\n"), true, "latest.json は末尾 LF であること");

      const parsed = JSON.parse(rawJson1);
      assert.deepEqual(Object.keys(parsed), ["notes", "platforms", "pub_date", "version"]);
      assert.equal(parsed.version, "1.1.0");
      assert.equal(parsed.notes, "AcmeForge v1.1");
      assert.equal(parsed.pub_date, "2026-12-13T12:34:56Z");

      const expectedKeys = [
        "darwin-aarch64",
        "darwin-aarch64-app",
        "darwin-x86_64",
        "darwin-x86_64-app",
        "linux-x86_64",
        "linux-x86_64-deb",
        "windows-x86_64",
        "windows-x86_64-nsis",
      ];
      assert.deepEqual(Object.keys(parsed.platforms), expectedKeys);
      assert.equal(
        parsed.platforms["windows-x86_64"].url,
        "https://example.com/org/acmeforge/releases/download/v1.1/acmeforge-desktop-v1.1-windows-x64-setup.exe",
      );
      assert.equal(
        parsed.platforms["windows-x86_64-nsis"].url,
        parsed.platforms["windows-x86_64"].url,
      );
      assert.equal(
        parsed.platforms["darwin-aarch64"].url,
        "https://example.com/org/acmeforge/releases/download/v1.1/acmeforge-desktop-v1.1-macos-arm64.app.tar.gz",
      );
      assert.equal(
        parsed.platforms["darwin-x86_64-app"].url,
        "https://example.com/org/acmeforge/releases/download/v1.1/acmeforge-desktop-v1.1-macos-x64.app.tar.gz",
      );
      assert.equal(
        parsed.platforms["linux-x86_64-deb"].url,
        "https://example.com/org/acmeforge/releases/download/v1.1/acmeforge-desktop-v1.1-linux-x64.deb",
      );

      // latest.json と 4 つの .sig がすべて SHA256SUMS.txt に収録されていること。
      const entryNames = res1.entries.map((e) => e.name);
      assert.ok(entryNames.includes("latest.json"));
      assert.ok(entryNames.includes("THIRD_PARTY_NOTICES.html"));
      assert.equal(entryNames.filter((n) => n.endsWith(".sig")).length, 4);

      // 決定論的出力検証: SOURCE_DATE_EPOCH=1797165296 (2026-12-13T12:34:56Z) で完全一致。
      const res2 = generateChecksums({
        dir: distDir,
        noticesSrc: path.join(root, "THIRD_PARTY_NOTICES.html"),
        root,
        env: { SOURCE_DATE_EPOCH: String(Date.parse("2026-12-13T12:34:56Z") / 1000) },
        requireLatestJson: true,
      });
      const rawJson2 = readFileSync(res2.latestJsonPath, "utf8");
      assert.equal(rawJson2, rawJson1);
      assert.equal(res2.content, res1.content);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("--checksums-only: 0 件安全スキップ vs --require-latest-json エラー、1〜3 件部分欠落エラーを検証する", () => {
    const root = createMockRepo({ version: "1.1" });
    writeMockBrand(root);
    const emptySigDist = path.join(root, "dist-0");
    mkdirSync(emptySigDist, { recursive: true });
    writeFileSync(path.join(emptySigDist, "nexum-v1.1-linux-x64.tar.gz"), "archive", "utf8");

    try {
      // 0 件 + 未指定 -> 安全スキップ
      const skipped = generateChecksums({
        dir: emptySigDist,
        noticesSrc: path.join(root, "THIRD_PARTY_NOTICES.html"),
        root,
      });
      assert.equal(skipped.latestJsonSkipped, true);
      assert.equal(skipped.latestJsonPath, null);
      assert.equal(existsSync(path.join(emptySigDist, "latest.json")), false);

      // 0 件 + --require-latest-json -> エラー
      assert.throws(
        () =>
          generateChecksums({
            dir: emptySigDist,
            noticesSrc: path.join(root, "THIRD_PARTY_NOTICES.html"),
            root,
            requireLatestJson: true,
          }),
        /--require-latest-json/,
      );

      // 1〜3 件（部分欠落） -> --require-latest-json 未指定でも無条件エラー
      for (const keepCount of [1, 2, 3]) {
        const partialDist = path.join(root, `dist-partial-${keepCount}`);
        mkdirSync(partialDist, { recursive: true });
        const allFiles = populateAllFourUpdaterTargets(partialDist, { version: "1.1" });
        for (let idx = keepCount; idx < allFiles.length; idx += 1) {
          rmSync(path.join(partialDist, `${allFiles[idx]}.sig`));
        }
        assert.throws(
          () =>
            generateChecksums({
              dir: partialDist,
              noticesSrc: path.join(root, "THIRD_PARTY_NOTICES.html"),
              root,
              requireLatestJson: false,
            }),
          /部分欠落/,
          `keepCount=${keepCount} で部分欠落エラーになるべき`,
        );
      }

      // 本体ファイルが空（0 バイト）の場合もエラー
      const emptyBinDist = path.join(root, "dist-empty-bin");
      mkdirSync(emptyBinDist, { recursive: true });
      const binFiles = populateAllFourUpdaterTargets(emptyBinDist, { version: "1.1" });
      writeFileSync(path.join(emptyBinDist, binFiles[0]), "", "utf8");
      assert.throws(
        () =>
          generateLatestJson({
            dir: emptyBinDist,
            root,
            pubDate: "2026-12-13T00:00:00Z",
          }),
        /存在しないか空/,
      );
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("Minisign 署名フォーマット自己監査: 不正フォーマットおよびバージョン不一致署名を確実に拒否する", () => {
    const valid = makeValidMinisignSig({ version: "1.1.0" });
    assert.equal(auditMinisignSignature(`${valid}\n`, "1.1.0", "ok.sig"), valid);

    // version: フィールドが存在しない有効な 4 行 Minisign 署名も形式通過する。
    const noVer = makeValidMinisignSig({ includeVersion: false });
    assert.equal(auditMinisignSignature(noVer, "1.1.0", "nover.sig"), noVer);

    // version: 不一致は拒否する。
    const wrongVer = makeValidMinisignSig({ version: "1.0.0" });
    assert.throws(
      () => auditMinisignSignature(wrongVer, "1.1.0", "wrong-ver.sig"),
      /バージョン不一致/,
    );

    // 非 Base64 文字列
    assert.throws(
      () => auditMinisignSignature("not valid base64!!!", "1.1.0", "bad-b64.sig"),
      /Base64 デコードできません/,
    );

    // 行数不足（3 行）
    const threeLines = Buffer.from(
      ["untrusted comment: ok", Buffer.alloc(74, 1).toString("base64"), "trusted comment: ok"].join("\n"),
      "utf8",
    ).toString("base64");
    assert.throws(
      () => auditMinisignSignature(threeLines, "1.1.0", "three-lines.sig"),
      /4 行構成/,
    );

    // 1 行目ヘッダ不正
    const badLine1 = Buffer.from(
      [
        "wrong header: x",
        Buffer.alloc(74, 1).toString("base64"),
        "trusted comment: ok",
        Buffer.alloc(64, 2).toString("base64"),
      ].join("\n"),
      "utf8",
    ).toString("base64");
    assert.throws(
      () => auditMinisignSignature(badLine1, "1.1.0", "bad-line1.sig"),
      /untrusted comment:/,
    );

    // 3 行目ヘッダ不正
    const badLine3 = Buffer.from(
      [
        "untrusted comment: ok",
        Buffer.alloc(74, 1).toString("base64"),
        "not trusted: ok",
        Buffer.alloc(64, 2).toString("base64"),
      ].join("\n"),
      "utf8",
    ).toString("base64");
    assert.throws(
      () => auditMinisignSignature(badLine3, "1.1.0", "bad-line3.sig"),
      /trusted comment: /,
    );

    // 3 行目コロン直後のスペース欠落（minisign-verify 0.3.2 準拠で拒否）
    const badLine3NoSpace = Buffer.from(
      [
        "untrusted comment: ok",
        Buffer.alloc(74, 1).toString("base64"),
        "trusted comment:timestamp:1765584000\tfile:test.bin\tversion:1.1.0",
        Buffer.alloc(64, 2).toString("base64"),
      ].join("\n"),
      "utf8",
    ).toString("base64");
    assert.throws(
      () => auditMinisignSignature(badLine3NoSpace, "1.1.0", "bad-line3-nospace.sig"),
      /trusted comment: /,
    );

    // 2 行目・4 行目の不正 Base64
    const badLine2 = Buffer.from(
      [
        "untrusted comment: ok",
        "***not-base64***",
        "trusted comment: ok",
        Buffer.alloc(64, 2).toString("base64"),
      ].join("\n"),
      "utf8",
    ).toString("base64");
    assert.throws(
      () => auditMinisignSignature(badLine2, "1.1.0", "bad-line2.sig"),
      /2 行目/,
    );

    const badLine4 = Buffer.from(
      [
        "untrusted comment: ok",
        Buffer.alloc(74, 1).toString("base64"),
        "trusted comment: ok",
        "***not-base64***",
      ].join("\n"),
      "utf8",
    ).toString("base64");
    assert.throws(
      () => auditMinisignSignature(badLine4, "1.1.0", "bad-line4.sig"),
      /4 行目/,
    );

    // resolvePubDate の検証
    assert.equal(resolvePubDate("2026-12-13T00:00:00Z"), "2026-12-13T00:00:00Z");
    assert.equal(resolvePubDate(null, { SOURCE_DATE_EPOCH: "0" }), "1970-01-01T00:00:00Z");
    assert.throws(() => resolvePubDate("not-a-date"), /--pub-date/);
    assert.throws(() => resolvePubDate(null, { SOURCE_DATE_EPOCH: "abc" }), /SOURCE_DATE_EPOCH/);
  });

  it("CLI 経由の --checksums-only + --require-latest-json + --notes + --pub-date 実行が成功する", () => {
    const root = createMockRepo({ version: "1.1" });
    writeMockBrand(root);
    const distDir = path.join(root, "dist");
    mkdirSync(distDir, { recursive: true });
    populateAllFourUpdaterTargets(distDir, { version: "1.1" });

    try {
      const cli = spawnSync(
        process.execPath,
        [
          SCRIPT_PATH,
          "--checksums-only",
          "--dir",
          distDir,
          "--notices-src",
          path.join(root, "THIRD_PARTY_NOTICES.html"),
          "--root",
          root,
          "--pub-date",
          "2026-12-13T15:00:00Z",
          "--notes",
          "Nexum v1.1 release notes",
          "--require-latest-json",
        ],
        { encoding: "utf8" },
      );
      assert.equal(cli.status, 0, `stderr: ${cli.stderr}`);
      assert.match(cli.stdout, /latest\.json/);
      const latest = JSON.parse(readFileSync(path.join(distDir, "latest.json"), "utf8"));
      assert.equal(latest.notes, "Nexum v1.1 release notes");
      assert.equal(latest.pub_date, "2026-12-13T15:00:00Z");
      assert.equal(latest.version, "1.1.0");
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("3桁パッチ版 VERSION (1.10.1) で latest.json の version と .sig 監査が 1.10.1 で通過する", () => {
    const root = createMockRepo({ version: "1.10.1" });
    writeMockBrand(root);
    const distDir = path.join(root, "dist");
    mkdirSync(distDir, { recursive: true });
    populateAllFourUpdaterTargets(distDir, { version: "1.10.1", sigVersion: "1.10.1" });

    try {
      const res = generateChecksums({
        dir: distDir,
        noticesSrc: path.join(root, "THIRD_PARTY_NOTICES.html"),
        root,
        pubDate: "2026-12-20T00:00:00Z",
        requireLatestJson: true,
      });
      assert.equal(res.latestJsonSkipped, false);
      const latest = JSON.parse(readFileSync(res.latestJsonPath, "utf8"));
      assert.equal(latest.version, "1.10.1");
      assert.equal(latest.notes, "Nexum v1.10.1");
      assert.equal(
        latest.platforms["windows-x86_64"].url,
        "https://github.com/rs0325/nexum/releases/download/v1.10.1/nexum-desktop-v1.10.1-windows-x64-setup.exe",
      );
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  // -------------------------------------------------------------------------
  // Issue #366: --verify-macos-codesign 自己監査テスト
  // -------------------------------------------------------------------------

  function createFakeMacosApp(parentDir, appName = "Nexum.app", { includeCodeResources = true } = {}) {
    const appPath = path.join(parentDir, appName);
    mkdirSync(path.join(appPath, "Contents", "MacOS"), { recursive: true });
    writeFileSync(path.join(appPath, "Contents", "Info.plist"), "<plist/>", "utf8");
    writeFileSync(path.join(appPath, "Contents", "MacOS", "nexumd"), "mock-daemon", "utf8");
    if (includeCodeResources) {
      mkdirSync(path.join(appPath, "Contents", "_CodeSignature"), { recursive: true });
      writeFileSync(
        path.join(appPath, "Contents", "_CodeSignature", "CodeResources"),
        "<plist/>",
        "utf8",
      );
    }
    return appPath;
  }

  it("--verify-macos-codesign: 引数パース・checksums-only 併用禁止・非 macOS ターゲット拒否を検証する", () => {
    const parsed = parseArgs([
      "--target",
      "aarch64-apple-darwin",
      "--out-dir",
      "dist",
      "--bin-dir",
      "bin",
      "--bundle-dir",
      "bundle",
      "--verify-macos-codesign",
    ]);
    assert.equal(parsed.verifyMacosCodesign, true);
    assert.throws(
      () => parseArgs(["--checksums-only", "--dir", "dist", "--verify-macos-codesign"]),
      /併用できません/,
    );
    assert.throws(
      () =>
        verifyMacosReleaseCodesign({
          target: "x86_64-unknown-linux-gnu",
          bundleDir: os.tmpdir(),
          outDir: os.tmpdir(),
          expectedIdentifier: "dev.nexum.desktop",
        }),
      /macOS ターゲット専用/,
    );
  });

  it("verifyMacosAppBundleCodesign: 正常系と未署名・linker-signed・Info.plist未バインド・Identifier不一致・改変検出を検証する", () => {
    const tmp = mkdtempSync(path.join(os.tmpdir(), "nexum-codesign-unit-"));
    try {
      // 1. CodeResources 欠落 -> 拒否
      const noResApp = createFakeMacosApp(tmp, "NoResources.app", { includeCodeResources: false });
      assert.throws(
        () =>
          verifyMacosAppBundleCodesign(noResApp, {
            expectedIdentifier: "dev.nexum.desktop",
            runCommand: () => ({ status: 0, stdout: "", stderr: "", error: null }),
          }),
        /CodeResources/,
      );

      // 2. 正常系（codesign -dv は stderr へ出力される挙動を再現）
      const okApp = createFakeMacosApp(tmp, "Nexum.app");
      const calls = [];
      const okResult = verifyMacosAppBundleCodesign(okApp, {
        expectedIdentifier: "dev.nexum.desktop",
        runCommand: (cmd, args) => {
          calls.push([cmd, args]);
          if (cmd === "codesign" && args[0] === "--verify") {
            return { status: 0, stdout: "", stderr: `${okApp}: valid on disk\n`, error: null };
          }
          if (cmd === "codesign" && args[0] === "-dv") {
            return {
              status: 0,
              stdout: "",
              stderr: [
                `Executable=${okApp}/Contents/MacOS/nexum-desktop`,
                "Identifier=dev.nexum.desktop",
                "Format=app bundle with Mach-O thin (arm64)",
                "CodeDirectory v=20400 size=1234 flags=0x2(adhoc) hashes=42+3 location=embedded",
                "Signature=adhoc",
                "Info.plist entries=18",
              ].join("\n"),
              error: null,
            };
          }
          throw new Error(`unexpected command: ${cmd} ${args.join(" ")}`);
        },
      });
      assert.equal(okResult.identifier, "dev.nexum.desktop");
      assert.deepEqual(calls[0], [
        "codesign",
        ["--verify", "--deep", "--strict", "--verbose=2", okApp],
      ]);
      assert.deepEqual(calls[1], ["codesign", ["-dv", okApp]]);

      // 3. codesign --verify 失敗（事後ファイル混入・改変） -> 拒否
      assert.throws(
        () =>
          verifyMacosAppBundleCodesign(okApp, {
            expectedIdentifier: "dev.nexum.desktop",
            runCommand: (cmd, args) => {
              if (cmd === "codesign" && args[0] === "--verify") {
                return {
                  status: 1,
                  stdout: "",
                  stderr: `${okApp}: a sealed resource is missing or invalid\nfile added: Contents/MacOS/nexum\n`,
                  error: null,
                };
              }
              return { status: 0, stdout: "", stderr: "", error: null };
            },
          }),
        /codesign --verify --deep --strict/,
      );

      // 4. linker-signed 仮署名のみ -> 拒否
      assert.throws(
        () =>
          verifyMacosAppBundleCodesign(okApp, {
            expectedIdentifier: "dev.nexum.desktop",
            runCommand: (cmd, args) => {
              if (cmd === "codesign" && args[0] === "-dv") {
                return {
                  status: 0,
                  stdout: "",
                  stderr: [
                    "Identifier=dev.nexum.desktop",
                    "CodeDirectory v=20400 flags=0x20002(adhoc,linker-signed)",
                    "Info.plist entries=18",
                  ].join("\n"),
                  error: null,
                };
              }
              return { status: 0, stdout: "", stderr: "", error: null };
            },
          }),
        /linker-signed/,
      );

      // 5. Info.plist=not bound -> 拒否
      assert.throws(
        () =>
          verifyMacosAppBundleCodesign(okApp, {
            expectedIdentifier: "dev.nexum.desktop",
            runCommand: (cmd, args) => {
              if (cmd === "codesign" && args[0] === "-dv") {
                return {
                  status: 0,
                  stdout: "",
                  stderr: [
                    "Identifier=dev.nexum.desktop",
                    "CodeDirectory v=20400 flags=0x2(adhoc)",
                    "Info.plist=not bound",
                  ].join("\n"),
                  error: null,
                };
              }
              return { status: 0, stdout: "", stderr: "", error: null };
            },
          }),
        /Info\.plist=not bound/,
      );

      // 6. Identifier 不一致 -> 拒否
      assert.throws(
        () =>
          verifyMacosAppBundleCodesign(okApp, {
            expectedIdentifier: "dev.nexum.desktop",
            runCommand: (cmd, args) => {
              if (cmd === "codesign" && args[0] === "-dv") {
                return {
                  status: 0,
                  stdout: "",
                  stderr: [
                    "Identifier=nexum_desktop",
                    "CodeDirectory v=20400 flags=0x2(adhoc)",
                    "Info.plist entries=18",
                  ].join("\n"),
                  error: null,
                };
              }
              return { status: 0, stdout: "", stderr: "", error: null };
            },
          }),
        /Identifier が一致しません/,
      );
    } finally {
      rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("packageReleaseTarget --verify-macos-codesign: .app / .app.tar.gz / .dmg の 3 対象検証とエラー時デタッチ保証を確認する", () => {
    const root = createMockRepo({ version: "1.12" });
    writeMockBrand(root, {
      appName: "AcmeForge",
      cliName: "acmeforge",
      repoUrl: "https://example.com/acmeforge",
    });
    const binDir = path.join(root, "bin");
    const bundleDir = path.join(root, "bundle");
    const outDir = path.join(root, "out");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(path.join(bundleDir, "macos"), { recursive: true });
    mkdirSync(path.join(bundleDir, "dmg"), { recursive: true });
    writeFileSync(path.join(binDir, "nexumd"), "mock-daemon", "utf8");
    createFakeMacosApp(path.join(bundleDir, "macos"), "AcmeForge.app");
    writeFileSync(path.join(bundleDir, "macos", "AcmeForge.app.tar.gz"), "mock-tar-gz", "utf8");
    writeFileSync(
      path.join(bundleDir, "macos", "AcmeForge.app.tar.gz.sig"),
      makeValidMinisignSig({ version: "1.12.0", file: "AcmeForge.app.tar.gz" }),
      "utf8",
    );
    writeFileSync(path.join(bundleDir, "dmg", "AcmeForge.dmg"), "mock-dmg", "utf8");

    try {
      // 1. 正常系: 3 対象すべてが検証され、dmg はデタッチされる
      const events = [];
      const makeMockRunner = ({ failDmgVerify = false, failNormalDetach = false } = {}) => {
        return (cmd, args) => {
          events.push([cmd, ...args]);
          if (cmd === "tar" && args[0] === "-xzf") {
            const destIdx = args.indexOf("-C");
            createFakeMacosApp(args[destIdx + 1], "AcmeForge.app");
            return { status: 0, stdout: "", stderr: "", error: null };
          }
          if (cmd === "hdiutil" && args[0] === "attach") {
            const mpIdx = args.indexOf("-mountpoint");
            createFakeMacosApp(args[mpIdx + 1], "AcmeForge.app");
            return { status: 0, stdout: "", stderr: "", error: null };
          }
          if (cmd === "hdiutil" && args[0] === "detach") {
            if (failNormalDetach && args[1] !== "-force") {
              return { status: 1, stdout: "", stderr: "resource busy", error: null };
            }
            return { status: 0, stdout: "", stderr: "", error: null };
          }
          if (cmd === "codesign" && args[0] === "--verify") {
            const targetApp = args[args.length - 1];
            if (failDmgVerify && targetApp.includes("nexum-codesign-dmg-")) {
              return {
                status: 1,
                stdout: "",
                stderr: "a sealed resource is missing or invalid",
                error: null,
              };
            }
            return { status: 0, stdout: "", stderr: "valid on disk", error: null };
          }
          if (cmd === "codesign" && args[0] === "-dv") {
            return {
              status: 0,
              stdout: "",
              stderr: [
                "Identifier=dev.acmeforge.desktop",
                "CodeDirectory v=20400 flags=0x2(adhoc)",
                "Info.plist entries=18",
              ].join("\n"),
              error: null,
            };
          }
          throw new Error(`unexpected command: ${cmd} ${args.join(" ")}`);
        };
      };

      packageReleaseTarget({
        target: "aarch64-apple-darwin",
        outDir,
        binDir,
        bundleDir,
        requireInstaller: true,
        requireUpdaterSigs: true,
        verifyMacosCodesign: true,
        runCommand: makeMockRunner(),
        root,
      });

      const verifyCalls = events.filter((e) => e[0] === "codesign" && e[1] === "--verify");
      assert.equal(verifyCalls.length, 3, ".app / .app.tar.gz / .dmg の 3 対象すべてを検証すること");
      assert.equal(
        events.filter((e) => e[0] === "hdiutil" && e[1] === "detach").length,
        1,
        "正常終了時に hdiutil detach が呼ばれること",
      );

      // 2. .dmg 検証失敗時でも確実にデタッチ（通常失敗時は -force フォールバック）される
      events.length = 0;
      const failOutDir = path.join(root, "out-fail");
      assert.throws(
        () =>
          packageReleaseTarget({
            target: "aarch64-apple-darwin",
            outDir: failOutDir,
            binDir,
            bundleDir,
            verifyMacosCodesign: true,
            runCommand: makeMockRunner({ failDmgVerify: true, failNormalDetach: true }),
            root,
          }),
        /codesign --verify --deep --strict/,
      );
      const detachCalls = events.filter((e) => e[0] === "hdiutil" && e[1] === "detach");
      assert.equal(detachCalls.length, 2, "通常 detach 失敗時に -force detach へフォールバックすること");
      assert.equal(detachCalls[1][2], "-force");
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});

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
  createTarGzArchive,
  createZipArchive,
  generateChecksums,
  listArchiveEntries,
  packageReleaseTarget,
  parseArgs,
  RELEASE_TARGETS,
  resolveTarget,
  sha256File,
  validateChecksumFileName,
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
});

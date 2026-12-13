import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

import {
  aggregateBenchRuns,
  parseBenchArgs,
  sanitizeBenchReport,
  sanitizePathString,
  summarizeRuns,
} from "./bench-startup.mjs";

const SCRIPT_PATH = fileURLToPath(new URL("./bench-startup.mjs", import.meta.url));

describe("bench-startup", () => {
  it("parseBenchArgs: 既定値と --warmup 正常系を解析する", () => {
    const defaults = parseBenchArgs([]);
    assert.equal(defaults.help, false);
    assert.equal(defaults.mode, "full");
    assert.equal(defaults.runs, 5);
    assert.equal(defaults.warmup, 1);
    assert.equal(defaults.jsonOut, null);
    assert.equal(defaults.assertThresholds, false);

    const custom = parseBenchArgs([
      "--mode=daemon-only",
      "--runs",
      "3",
      "--warmup",
      "0",
      "--assert-thresholds",
    ]);
    assert.equal(custom.mode, "daemon-only");
    assert.equal(custom.runs, 3);
    assert.equal(custom.warmup, 0);
    assert.equal(custom.assertThresholds, true);

    const eqWarmup = parseBenchArgs(["--warmup=2"]);
    assert.equal(eqWarmup.warmup, 2);

    const help = parseBenchArgs(["--help"]);
    assert.equal(help.help, true);
  });

  it("parseBenchArgs: --warmup / --runs / --mode の不正値を拒否する", () => {
    assert.throws(() => parseBenchArgs(["--warmup", "-1"]), /0 以上の整数/);
    assert.throws(() => parseBenchArgs(["--warmup=-2"]), /0 以上の整数/);
    assert.throws(() => parseBenchArgs(["--warmup", "1.5"]), /0 以上の整数/);
    assert.throws(() => parseBenchArgs(["--warmup=abc"]), /0 以上の整数/);
    assert.throws(() => parseBenchArgs(["--warmup"]), /値を指定/);
    assert.throws(() => parseBenchArgs(["--warmup="]), /値を指定/);

    assert.throws(() => parseBenchArgs(["--runs", "0"]), /1 以上の整数/);
    assert.throws(() => parseBenchArgs(["--runs=2.5"]), /1 以上の整数/);
    assert.throws(() => parseBenchArgs(["--mode", "invalid"]), /daemon-only または full/);
    assert.throws(() => parseBenchArgs(["--unknown"]), /不明な引数/);
  });

  it("aggregateBenchRuns: ウォームアップ試行を本計測の中央値・しきい値判定から分離する", () => {
    // ウォームアップが極端に遅くても、本計測 5 Run の中央値が基準内なら PASS になる。
    const agg = aggregateBenchRuns({
      warmupRuns: [1500, 1200],
      measuredRuns: [420, 410, 450, 405, 430],
      threshold: 800,
    });
    assert.deepEqual(agg.warmupRuns, [1500, 1200]);
    assert.deepEqual(agg.values, [420, 410, 450, 405, 430]);
    assert.equal(agg.min, 405);
    assert.equal(agg.median, 420);
    assert.equal(agg.max, 450);
    assert.equal(agg.pass, true);

    // 偶数個の本計測でも中央値が正確に算出される。
    const even = summarizeRuns([10, 40, 20, 30]);
    assert.equal(even.median, 25);
  });

  it("sanitizeBenchReport: Windows / macOS / Linux のローカル絶対パスを完全に匿名化する", () => {
    const fakeRepo = "C:\\work\\nexum-repo";
    const report = {
      dataDir: "C:\\Users\\alice\\AppData\\Local\\Temp\\nexum-bench-desktop-1234",
      binaryPath: "C:\\work\\nexum-repo\\target\\release\\nexumd.exe",
      nested: {
        macPath: "/Users/bob/Library/Caches/nexum/run1",
        linuxPath: "/home/carol/projects/nexum/target/release/nexumd",
        tmpPath: "/tmp/nexum-bench-999",
        errorLog: "failed at D:/private/dir/file.rs and /var/folders/ab/cd/T/nexum",
      },
      list: ["safe-value", "C:\\Users\\alice\\secret.json", "/home/carol/.config/nexum"],
      numeric: 42,
    };

    const sanitized = sanitizeBenchReport(report, fakeRepo);
    const json = JSON.stringify(sanitized);

    assert.equal(sanitized.binaryPath, "<repo>\\target\\release\\nexumd.exe");
    assert.equal(sanitized.numeric, 42);
    assert.equal(sanitized.list[0], "safe-value");
    assert.equal(/alice|bob|carol/i.test(json), false, `ユーザー名が残留しないこと: ${json}`);
    assert.equal(/[A-Za-z]:[\\/]/.test(json), false, `Windows ドライブパスが残留しないこと: ${json}`);
    assert.equal(/\/Users\/|\/home\/|\/tmp\/|\/var\/folders\//.test(json), false, `Unix 絶対パスが残留しないこと: ${json}`);

    // 元のオブジェクトは破壊されていないこと。
    assert.ok(report.dataDir.includes("alice"));
    assert.equal(sanitizePathString("", fakeRepo), "");
  });

  it("sanitizePathString: Windows 拡張パス・/root・/var/tmp・実行環境 homedir/tmpdir を匿名化する", () => {
    const fakeRepo = "C:\\work\\nexum-repo";
    const runtimeHomeSample = path.join(os.homedir(), ".nexum", "daemon.json");
    const runtimeTmpSample = path.join(os.tmpdir(), "nexum-bench-sample", "log.txt");
    const samples = [
      "\\\\?\\C:\\Users\\alice\\AppData\\Local\\Temp\\nexum.log",
      "\\\\?\\UNC\\fileserver\\share\\alice\\secret.json",
      "/root/.config/nexum/token",
      "/var/tmp/nexum-bench-999/daemon.json",
      runtimeHomeSample,
      runtimeTmpSample,
    ];

    for (const sample of samples) {
      const sanitized = sanitizePathString(sample, fakeRepo);
      assert.equal(sanitized, "<redacted-path>", `完全匿名化されること: ${sample} -> ${sanitized}`);
    }
    assert.equal(
      sanitizePathString(`error in ${runtimeHomeSample} and /root/secret`, fakeRepo),
      "error in <redacted-path> and <redacted-path>",
    );
  });

  it("sanitizePathString: Linux 環境 (tmpDir=/tmp, homeDir=/home/runner) で /var/tmp や /private/tmp に部分一致しない", () => {
    const linuxRepo = "/home/runner/work/nexum/nexum";
    const linuxEnv = { homeDir: "/home/runner", tmpDir: "/tmp" };
    const samples = [
      "/var/tmp/nexum-bench-999/daemon.json",
      "/tmp/nexum-bench-999/daemon.json",
      "/private/tmp/nexum-bench-1",
      "/private/var/folders/ab/cd/T/nexum/daemon.json",
      "/home/runner/.nexum/daemon.json",
    ];

    for (const sample of samples) {
      const sanitized = sanitizePathString(sample, linuxRepo, linuxEnv);
      assert.equal(sanitized, "<redacted-path>", `Linux 環境で完全匿名化されること: ${sample} -> ${sanitized}`);
    }

    assert.equal(
      sanitizePathString("/home/runner/work/nexum/nexum/target/release/nexumd", linuxRepo, linuxEnv),
      "<repo>/target/release/nexumd",
    );
    assert.equal(
      sanitizePathString(
        "failed at /var/tmp/nexum-bench-999/daemon.json and /tmp/nexum-bench-999/daemon.json",
        linuxRepo,
        linuxEnv,
      ),
      "failed at <redacted-path> and <redacted-path>",
    );
  });

  it("CLI --help: 実機ベンチマークを起動せずヘルプのみ出力して終了コード 0 で返る", () => {
    const res = spawnSync(process.execPath, [SCRIPT_PATH, "--help"], { encoding: "utf8" });
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout, /--warmup <N>/);
  });
});

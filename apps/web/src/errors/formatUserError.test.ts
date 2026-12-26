import { afterEach, describe, expect, it } from "vitest";
import { DaemonRpcError, DaemonUnauthorizedError } from "../daemon-client/http";
import i18n from "../i18n";
import {
  formatUserError,
  formatUserErrorMessage,
  isUnsafeInternalMessage,
  KNOWN_ERROR_CODES,
} from "./formatUserError";

describe("formatUserError", () => {
  afterEach(async () => {
    await i18n.changeLanguage("ja");
  });

  it("全 31 ErrorCode を安全に翻訳し、生 message / data を一切露出しない", () => {
    expect(KNOWN_ERROR_CODES).toHaveLength(31);
    for (const code of KNOWN_ERROR_CODES) {
      const secretMsg = `${code}: internal detail /Users/dev/secret.rs {"token":"sk-123"}`;
      const err = new DaemonRpcError({
        code,
        message: secretMsg,
        data: { raw_path: "C:\\secret\\file.db", stack: "panicked at src/main.rs:10" },
      });
      const result = formatUserError(err);
      const expected = i18n.t(`error.${code}`);
      expect(result.message).toBe(expected);
      expect(result.message).not.toContain(code);
      expect(result.message).not.toContain("secret");
      expect(result.message).not.toContain("sk-123");
      expect(result.message).not.toContain("C:\\");
      expect(result.message).not.toContain("/Users/");
    }
  });

  it("DaemonUnauthorizedError を error.unauthorized へ変換する", () => {
    const result = formatUserError(new DaemonUnauthorizedError());
    expect(result.message).toBe(i18n.t("error.unauthorized"));
  });

  it("汎用 RPC コード（invalid_params / internal_error）は fallbackKey を優先表示する", () => {
    const err = new DaemonRpcError({
      code: "invalid_params",
      message: "missing field `workspace_id` at line 1 column 2",
    });
    expect(formatUserErrorMessage(err, "browser.loadFailed")).toBe(i18n.t("browser.loadFailed"));

    const pathErr = new DaemonRpcError({
      code: "path_denied",
      message: "canonical path outside workspace root: /home/dev/etc",
    });
    expect(formatUserErrorMessage(pathErr, "browser.loadFailed")).toBe(i18n.t("error.path_denied"));
  });

  it("プレーンな JsonRpcError ライクオブジェクトもサニタイズする", () => {
    const result = formatUserError({
      code: "git_operation_failed",
      message: "fatal: /var/repos/app not a git repository",
    });
    expect(result.message).toBe(i18n.t("error.git_operation_failed"));
  });

  it("通信例外・キャンセル例外を専用メッセージへ変換する", () => {
    expect(formatUserErrorMessage(new TypeError("Failed to fetch"))).toBe(
      i18n.t("error.networkDisconnected"),
    );
    const abortErr = new Error("The operation was aborted");
    abortErr.name = "AbortError";
    expect(formatUserErrorMessage(abortErr)).toBe(i18n.t("error.operationCancelled"));
    expect(formatUserErrorMessage(new Error("HTTP 401"))).toBe(i18n.t("error.unauthorized"));
    expect(formatUserErrorMessage(new Error("HTTP 502"))).toBe(i18n.t("error.generic"));
  });

  it("ハードリダクション対象（snake_case 接頭辞・serde/SQLite/stack/HRESULT/os error・絶対パス・JSON・240文字超英語）をすべて遮断する", () => {
    const unsafeSamples = [
      "invalid_params: missing workspace_id",
      "unknown variant `foo`, expected one of `bar`, `baz`",
      "missing field `session_id` at line 1 column 42",
      "SQLITE_BUSY: database is locked",
      "sqlx::Error::Database returned error",
      "thread 'main' panicked at crates/nexumd/src/main.rs:99:5",
      "stack backtrace: 0: std::panicking::begin_panic",
      "WinRT failed with HRESULT 0x80045509",
      "Access denied (os error 5)",
      "cannot open C:\\Users\\example\\repo\\secret.txt",
      "failed reading /Users/example/project/config.toml",
      "failed reading /home/example/.config/nexum/token",
      "failed reading /var/lib/nexum/db.sqlite",
      "failed reading /tmp/nexum.sock",
      "failed reading /etc/passwd",
      "\\\\?\\C:\\Windows\\System32",
      '{"code":"internal_error","detail":"raw json"}',
      '[{"error":"array json"}]',
      "A".repeat(241),
    ];

    for (const sample of unsafeSamples) {
      expect(isUnsafeInternalMessage(sample), `should detect unsafe: ${sample}`).toBe(true);
      expect(formatUserErrorMessage(new Error(sample))).toBe(i18n.t("error.generic"));
      expect(formatUserErrorMessage(sample, "browser.loadFailed")).toBe(i18n.t("browser.loadFailed"));
    }
  });

  it("安全なユーザー向け翻訳済みメッセージはそのまま通過させる", () => {
    const safeJa = "ファイルを読み込めませんでした。";
    expect(isUnsafeInternalMessage(safeJa)).toBe(false);
    expect(formatUserErrorMessage(safeJa)).toBe(safeJa);
  });

  it("空値・未知オブジェクトは fallbackKey または error.generic にフォールバックする", () => {
    expect(formatUserErrorMessage(null)).toBe(i18n.t("error.generic"));
    expect(formatUserErrorMessage(undefined)).toBe(i18n.t("error.generic"));
    expect(formatUserErrorMessage("")).toBe(i18n.t("error.generic"));
    expect(formatUserErrorMessage({}, "browser.loadFailed")).toBe(i18n.t("browser.loadFailed"));
  });

  it("英語ロケール切替時も英語メッセージへ翻訳される", async () => {
    await i18n.changeLanguage("en");
    const err = new DaemonRpcError({ code: "path_denied", message: "raw internal path" });
    expect(formatUserErrorMessage(err)).toBe(i18n.t("error.path_denied"));
    expect(formatUserErrorMessage(new TypeError("Failed to fetch"))).toBe(
      i18n.t("error.networkDisconnected"),
    );
  });

  it("Tauri コマンドの permission_denied / path_denied / not_found 接頭辞と境界外エラーを翻訳する", async () => {
    expect(formatUserErrorMessage(new Error("permission_denied: session mismatch"))).toBe(
      i18n.t("error.permission_denied"),
    );
    expect(formatUserErrorMessage(new Error("path_denied: target path is outside registered workspace boundary"))).toBe(
      i18n.t("error.path_denied"),
    );
    expect(formatUserErrorMessage(new Error("not_found: editor 'VS Code' is not installed"))).toBe(
      i18n.t("error.not_found"),
    );
    expect(formatUserErrorMessage("target path is outside registered workspace boundary")).toBe(
      i18n.t("error.path_denied"),
    );
    expect(formatUserErrorMessage("access to paths inside nexum data directory is denied")).toBe(
      i18n.t("error.path_denied"),
    );

    await i18n.changeLanguage("en");
    expect(formatUserErrorMessage(new Error("path_denied: outside boundary"))).toBe(
      i18n.t("error.path_denied"),
    );
    expect(formatUserErrorMessage(new Error("not_found: file missing"))).toBe(
      i18n.t("error.not_found"),
    );
  });
});

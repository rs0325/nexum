import type { ErrorCode } from "@nexum/rpc-types";
import { DaemonRpcError, DaemonUnauthorizedError } from "../daemon-client/http";
import i18n from "../i18n";

export interface FormatUserErrorOptions {
  /** 種別特定不能時・汎用エラー時に使う翻訳キー（省略時は `"error.generic"`）。 */
  fallbackKey?: string;
}

export interface SanitizedUserError {
  /** ユーザーに表示する安全な翻訳済みメッセージ（内部値ゼロ）。 */
  message: string;
  /** 翻訳済みタイトル（バナー見出し等が必要な場合のみ）。 */
  title?: string;
}

/** `crates/nexum-contracts` の全 31 `ErrorCode` 一覧。 */
export const KNOWN_ERROR_CODES = [
  "unauthorized",
  "invalid_request",
  "method_not_found",
  "invalid_params",
  "internal_error",
  "not_found",
  "conflict",
  "path_denied",
  "driver_unavailable",
  "git_operation_failed",
  "pty_error",
  "unsupported_target",
  "secret_store_unavailable",
  "secret_not_configured",
  "auth_boundary_violation",
  "invalid_harness_config",
  "invalid_workflow_dag",
  "hook_execution_failed",
  "lease_fencing_rejected",
  "lease_conflict_blocked",
  "remote_connection_failed",
  "db_operation_failed",
  "pairing_expired_or_invalid",
  "webauthn_verification_failed",
  "passkey_clone_detected",
  "forbidden_origin",
  "ssrf_blocked",
  "import_parse_failed",
  "permission_denied",
  "peer_unavailable",
  "peer_invite_invalid",
] as const satisfies readonly ErrorCode[];

const KNOWN_ERROR_CODE_SET = new Set<string>(KNOWN_ERROR_CODES);

/** 呼び出し側文脈の `fallbackKey` を優先表示する汎用 RPC エラーコード。 */
const GENERIC_RPC_CODES = new Set<ErrorCode>(["invalid_params", "internal_error"]);

const SNAKE_PREFIX_RE = /^[a-z][a-z0-9_]{2,}:\s/i;
const DESKTOP_ERROR_PREFIX_RE = /^(permission_denied|path_denied|not_found):\s/i;
const BOUNDARY_DENIED_RE =
  /outside (?:registered|allowed) workspace boundary|inside nexum data directory is denied|access to daemon data directory is denied/i;
const INTERNAL_DIAGNOSTIC_RE =
  /unknown variant|missing field|expected one of|invalid type:|at line \d+ column \d+|SQLITE_|sqlx::|panicked at|stack backtrace|HRESULT|0x[0-9a-fA-F]{6,}|os error \d+|\bat\s+\S+:\d+:\d+/i;
const ABSOLUTE_PATH_RE = /[A-Za-z]:\\|\/Users\/|\/home\/|\/var\/|\/tmp\/|\/etc\/|\/opt\/|\/proc\/|\\\\\?\\/;
const JSON_FRAGMENT_RE = /^\s*[\[{]|["']\s*:\s*(?:["'{\[]|\d+|true|false|null)/;
const NETWORK_ERROR_RE =
  /failed to fetch|networkerror|load failed|network request failed|err_connection|econnrefused|econnreset|etimedout/i;
const HTTP_STATUS_RE = /^HTTP\s+(\d{3})\b/i;
const JAPANESE_CHAR_RE = /[\u3040-\u30ff\u3400-\u9fff]/;

const MAX_RAW_ENGLISH_MESSAGE_LEN = 240;

/**
 * 文字列に RPC 接頭辞・内部診断・絶対パス・JSON 断片・長大な生英語技術メッセージが
 * 含まれているかを判定する。該当する文字列は UI へ直接露出させない。
 */
export function isUnsafeInternalMessage(text: string): boolean {
  const trimmed = text.trim();
  if (!trimmed) return true;
  if (SNAKE_PREFIX_RE.test(trimmed)) return true;
  if (INTERNAL_DIAGNOSTIC_RE.test(trimmed)) return true;
  if (ABSOLUTE_PATH_RE.test(trimmed)) return true;
  if (JSON_FRAGMENT_RE.test(trimmed)) return true;
  if (trimmed.length > MAX_RAW_ENGLISH_MESSAGE_LEN && !JAPANESE_CHAR_RE.test(trimmed)) return true;
  return false;
}

function translateKey(key: string): string {
  return String(i18n.t(key));
}

function resolveFallback(options?: FormatUserErrorOptions): string {
  return translateKey(options?.fallbackKey ?? "error.generic");
}

function extractRpcCode(error: unknown): ErrorCode | null {
  if (error instanceof DaemonRpcError) {
    return KNOWN_ERROR_CODE_SET.has(error.rpcError.code) ? error.rpcError.code : null;
  }
  if (typeof error === "object" && error !== null && "code" in error) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "string" && KNOWN_ERROR_CODE_SET.has(code)) {
      return code as ErrorCode;
    }
  }
  return null;
}

function formatRpcCode(code: ErrorCode, options?: FormatUserErrorOptions): SanitizedUserError {
  if (options?.fallbackKey && GENERIC_RPC_CODES.has(code)) {
    return { message: translateKey(options.fallbackKey) };
  }
  return { message: translateKey(`error.${code}`) };
}

/**
 * 任意の例外・RPC エラー・文字列をユーザー表示用の安全な翻訳済みメッセージへ正規化する。
 * `DaemonRpcError` の `message` / `data` や内部パス・serde/SQLite 診断文言は絶対に返さない。
 */
export function formatUserError(error: unknown, options?: FormatUserErrorOptions): SanitizedUserError {
  if (error instanceof DaemonUnauthorizedError) {
    return { message: translateKey("error.unauthorized") };
  }

  const rpcCode = extractRpcCode(error);
  if (rpcCode !== null) {
    return formatRpcCode(rpcCode, options);
  }

  if (error instanceof Error && error.name === "AbortError") {
    return { message: translateKey("error.operationCancelled") };
  }

  if (typeof DOMException !== "undefined" && error instanceof DOMException && error.name === "AbortError") {
    return { message: translateKey("error.operationCancelled") };
  }

  const rawMessage =
    typeof error === "string"
      ? error.trim()
      : error instanceof Error
        ? error.message.trim()
        : "";

  if (!rawMessage) {
    return { message: resolveFallback(options) };
  }

  if (NETWORK_ERROR_RE.test(rawMessage)) {
    return { message: translateKey("error.networkDisconnected") };
  }

  const httpMatch = HTTP_STATUS_RE.exec(rawMessage);
  if (httpMatch) {
    if (httpMatch[1] === "401") {
      return { message: translateKey("error.unauthorized") };
    }
    return { message: resolveFallback(options) };
  }

  const desktopPrefixMatch = DESKTOP_ERROR_PREFIX_RE.exec(rawMessage);
  if (desktopPrefixMatch) {
    return { message: translateKey(`error.${desktopPrefixMatch[1].toLowerCase()}`) };
  }

  if (BOUNDARY_DENIED_RE.test(rawMessage)) {
    return { message: translateKey("error.path_denied") };
  }

  if (isUnsafeInternalMessage(rawMessage)) {
    return { message: resolveFallback(options) };
  }

  return { message: rawMessage };
}

/** `formatUserError(error, { fallbackKey }).message` の短縮ヘルパー。 */
export function formatUserErrorMessage(error: unknown, fallbackKey?: string): string {
  return formatUserError(error, fallbackKey ? { fallbackKey } : undefined).message;
}

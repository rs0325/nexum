import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { DaemonRpcError } from "../daemon-client/http";
import "../i18n";
import { useAction } from "./useAction";

async function fail(fallbackKey: string | undefined, failure: unknown) {
  const { result } = renderHook(() => useAction(fallbackKey));
  await act(async () => {
    expect(await result.current.run(() => Promise.reject(failure))).toBe(false);
  });
  return result.current;
}

describe("useAction", () => {
  it("DaemonRpcError の本文・付加情報を出さず、コードの翻訳文言だけを error に格納する", async () => {
    const failure = new DaemonRpcError({
      code: "path_denied",
      message: "canonical path outside workspace root: /home/dev/secret",
      data: { path: "/home/dev/secret" },
    });
    const action = await fail(undefined, failure);
    expect(action.failure).toBe(failure);
    expect(action.error).toBe("パスへのアクセスが拒否されました");
  });

  it("汎用 RPC コードと内部診断・パス付きの例外は fallbackKey の翻訳へ正規化する", async () => {
    const rpc = await fail(
      "canvas.reload",
      new DaemonRpcError({ code: "invalid_params", message: "missing field `workspace_id` at line 1 column 2" }),
    );
    expect(rpc.error).toBe("再読込");

    const local = await fail(undefined, new Error("failed to open C:\Users\dev\nexum\state.db: os error 5"));
    expect(local.error).toBe("処理に失敗しました。しばらく待ってから再度お試しください。");
    for (const error of [rpc.error, local.error]) {
      expect(error).not.toMatch(/invalid_params|missing field|workspace_id|Users|os error/);
    }
  });

  it("内部値を含まない短い文言はそのまま表示し、成功・clearError でエラーを消す", async () => {
    const { result } = renderHook(() => useAction());
    await act(async () => {
      await result.current.run(() => Promise.reject("接続先が見つかりません"));
    });
    expect(result.current.error).toBe("接続先が見つかりません");
    act(() => result.current.clearError());
    expect(result.current.error).toBeNull();
    await act(async () => {
      expect(await result.current.run(async () => {})).toBe(true);
    });
    expect(result.current.error).toBeNull();
  });
});

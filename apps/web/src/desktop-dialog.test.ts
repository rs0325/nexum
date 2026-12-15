import { afterEach, describe, expect, it, vi } from "vitest";
import {
  isDesktopDialogAvailable,
  isDesktopDialogUnavailableError,
  pickDesktopDirectory,
  pickDesktopFile,
} from "./desktop-dialog";

/** `this` を参照する invoke を持つブリッジ。切り離して呼ぶと失敗する。 */
function installBridge(result: unknown) {
  const calls: { cmd: string; args?: Record<string, unknown> }[] = [];
  const bridge = {
    calls,
    invoke(this: { calls: typeof calls }, cmd: string, args?: Record<string, unknown>) {
      this.calls.push({ cmd, args });
      return Promise.resolve(result);
    },
  };
  window.__TAURI_INTERNALS__ = bridge as unknown as TauriInternals;
  return calls;
}

describe("desktop-dialog", () => {
  afterEach(() => {
    delete window.__TAURI_INTERNALS__;
  });

  it("ブリッジが無い環境では利用不可と判定し、呼び出しは reject する", async () => {
    expect(isDesktopDialogAvailable()).toBe(false);
    await expect(pickDesktopDirectory()).rejects.toThrow("unavailable");
    await expect(pickDesktopFile()).rejects.toThrow("unavailable");
  });

  it("invoke が関数でないブリッジは利用不可と判定する", () => {
    window.__TAURI_INTERNALS__ = {} as TauriInternals;
    expect(isDesktopDialogAvailable()).toBe(false);
  });

  it("フォルダ選択は desktop_pick_directory を this を保ったまま呼び、結果をそのまま返す", async () => {
    const calls = installBridge({ canceled: false, path: "/home/me/repo" });
    expect(isDesktopDialogAvailable()).toBe(true);
    await expect(pickDesktopDirectory({ title: "フォルダを選択", defaultPath: "/home/me" })).resolves.toEqual({
      canceled: false,
      path: "/home/me/repo",
    });
    expect(calls).toEqual([{ cmd: "desktop_pick_directory", args: { title: "フォルダを選択", defaultPath: "/home/me" } }]);
  });

  it("ファイル選択は desktop_pick_file にフィルタを渡し、未指定なら空配列にする", async () => {
    const calls = installBridge({ canceled: true, path: null });
    const filters = [{ name: "SQLite Database", extensions: ["sqlite", "db"] }];
    await expect(pickDesktopFile({ defaultPath: "~/.ssh", filters })).resolves.toEqual({ canceled: true, path: null });
    await pickDesktopFile();
    expect(calls).toEqual([
      { cmd: "desktop_pick_file", args: { title: undefined, defaultPath: "~/.ssh", filters } },
      { cmd: "desktop_pick_file", args: { title: undefined, defaultPath: undefined, filters: [] } },
    ]);
  });

  it("コマンド未登録などの invoke 失敗はそのまま reject する", async () => {
    window.__TAURI_INTERNALS__ = {
      invoke: () => Promise.reject(new Error("Command desktop_pick_directory not found")),
    } as unknown as TauriInternals;
    await expect(pickDesktopDirectory()).rejects.toThrow("not found");
  });

  it("ダイアログ表示中の別要求は invoke せず即キャンセル扱いで返し、完了・失敗後は再び開ける", async () => {
    let finish!: (value: unknown) => void;
    const invoke = vi.fn((_cmd: string, _args?: Record<string, unknown>) => new Promise<unknown>((resolve) => (finish = resolve)));
    window.__TAURI_INTERNALS__ = { invoke } as unknown as TauriInternals;
    const first = pickDesktopDirectory();
    await expect(pickDesktopFile()).resolves.toEqual({ canceled: true, path: null });
    expect(invoke).toHaveBeenCalledTimes(1);
    finish({ canceled: false, path: "/w" });
    await expect(first).resolves.toEqual({ canceled: false, path: "/w" });
    invoke.mockImplementationOnce(() => Promise.reject(new Error("permission denied")));
    await expect(pickDesktopFile()).rejects.toThrow("permission denied");
    invoke.mockImplementationOnce(() => Promise.resolve({ canceled: true, path: null }));
    await expect(pickDesktopFile()).resolves.toEqual({ canceled: true, path: null });
    expect(invoke).toHaveBeenCalledTimes(3);
  });

  it("OS・Tauri の生エラー文言は内部値を除いた表示用文言に置き換えて reject する", async () => {
    window.__TAURI_INTERNALS__ = {
      invoke: () => Promise.reject("failed to open C:\Users\dev\secret: os error 5"),
    } as unknown as TauriInternals;
    const failure = await pickDesktopDirectory().catch((err: unknown) => err);
    expect(failure).toBeInstanceOf(Error);
    expect((failure as Error).message).toBe("処理に失敗しました。しばらく待ってから再度お試しください。");
    expect(isDesktopDialogUnavailableError(failure)).toBe(false);
  });

  it("Web への切替対象はブリッジ未定義とコマンド未登録だけに限る", () => {
    expect(isDesktopDialogUnavailableError(new Error("desktop dialog bridge unavailable"))).toBe(true);
    expect(isDesktopDialogUnavailableError(new Error("Command desktop_pick_file not found"))).toBe(true);
    expect(isDesktopDialogUnavailableError("unknown command desktop_pick_file")).toBe(true);
    expect(isDesktopDialogUnavailableError(new Error("another file dialog is already open"))).toBe(false);
    expect(isDesktopDialogUnavailableError(new Error("permission denied"))).toBe(false);
  });
});

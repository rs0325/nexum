import type { FsBrowseEntry, FsBrowseLocalParams, FsBrowseLocalResult } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import { useLatestRequest } from "../panels/remoteShared";
import { deferred, settle } from "../panels/remoteTestSupport";
import LocalPathBrowserModal, { breadcrumbs } from "./LocalPathBrowserModal";

const dir = (path: string): FsBrowseEntry => ({
  name: path.split("/").pop() ?? path,
  path,
  kind: "directory",
  is_hidden: false,
  is_symlink: false,
});
const file = (path: string): FsBrowseEntry => ({ ...dir(path), kind: "file" });

function listing(current: string, entries: FsBrowseEntry[], overrides: Partial<FsBrowseLocalResult> = {}): FsBrowseLocalResult {
  const parent = current.slice(0, current.lastIndexOf("/")) || "/";
  return {
    current_path: current,
    ...(current === "/" ? {} : { parent_path: parent }),
    entries,
    truncated: false,
    quick_roots: [
      { label: "Home", path: "/home/me", kind: "home" },
      { label: "/", path: "/", kind: "root" },
    ],
    ...overrides,
  };
}

async function mount(props: Partial<Parameters<typeof LocalPathBrowserModal>[0]> & { browse: (p: FsBrowseLocalParams) => Promise<FsBrowseLocalResult> }) {
  const onSelect = vi.fn();
  const onClose = vi.fn();
  render(
    <LocalPathBrowserModal mode="directory" title="フォルダを選択" initialPath="" onSelect={onSelect} onClose={onClose} {...props} />,
  );
  await settle();
  return { onSelect, onClose };
}

describe("breadcrumbs", () => {
  it("Unix と Windows の絶対パスを累積パス付きのパンくずへ分解する", () => {
    expect(breadcrumbs("/home/me")).toEqual([
      { label: "/", path: "/" },
      { label: "home", path: "/home" },
      { label: "me", path: "/home/me" },
    ]);
    expect(breadcrumbs("C:\\Users\\me")).toEqual([
      { label: "C:\\", path: "C:\\" },
      { label: "Users", path: "C:\\Users" },
      { label: "me", path: "C:\\Users\\me" },
    ]);
  });
});

describe("LocalPathBrowserModal", () => {
  afterEach(cleanup);

  it("body 直下へ署名付きでポータル描画し、フォルダの移動と現在フォルダの確定ができる", async () => {
    const browse = vi.fn(async (params: FsBrowseLocalParams) =>
      params.path === "/home/me/repo"
        ? listing("/home/me/repo", [dir("/home/me/repo/src")])
        : listing("/home/me", [dir("/home/me/repo"), dir("/home/me/docs")]),
    );
    const { onSelect } = await mount({ browse });

    const root = document.body.querySelector(":scope > [data-path-browser-modal-root='true']");
    expect(root).not.toBeNull();
    expect(browse).toHaveBeenLastCalledWith({ include_files: false, include_hidden: false });
    expect((screen.getByLabelText("現在のパス") as HTMLInputElement).value).toBe("/home/me");

    fireEvent.doubleClick(screen.getByRole("option", { name: "repo/" }));
    await settle();
    expect(browse).toHaveBeenLastCalledWith({ path: "/home/me/repo", include_files: false, include_hidden: false });
    expect(screen.getByRole("option", { name: "src/" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "このフォルダを選択" }));
    expect(onSelect).toHaveBeenCalledWith("/home/me/repo");
  });

  it("Enter・パンくず・親フォルダ・クイックルート・パス欄でフォルダを移動する", async () => {
    const browse = vi.fn(async (params: FsBrowseLocalParams) => listing(params.path ?? "/home/me", [dir(`${params.path ?? "/home/me"}/sub`)]));
    await mount({ browse, initialPath: "/home/me" });

    fireEvent.keyDown(screen.getByRole("option", { name: "sub/" }), { key: "Enter" });
    await settle();
    expect(browse).toHaveBeenLastCalledWith(expect.objectContaining({ path: "/home/me/sub" }));

    fireEvent.click(screen.getByRole("button", { name: "home" }));
    await settle();
    expect(browse).toHaveBeenLastCalledWith(expect.objectContaining({ path: "/home" }));

    fireEvent.click(screen.getByRole("button", { name: "親フォルダへ" }));
    await settle();
    expect(browse).toHaveBeenLastCalledWith(expect.objectContaining({ path: "/" }));
    expect((screen.getByRole("button", { name: "親フォルダへ" }) as HTMLButtonElement).disabled).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "デスクトップ" }));
    await settle();
    expect(browse).toHaveBeenLastCalledWith(expect.objectContaining({ path: "/home/me/Desktop" }));

    const pathInput = screen.getByLabelText("現在のパス");
    fireEvent.change(pathInput, { target: { value: "/srv/data " } });
    fireEvent.keyDown(pathInput, { key: "Enter" });
    await settle();
    expect(browse).toHaveBeenLastCalledWith(expect.objectContaining({ path: "/srv/data" }));
  });

  it("ファイルモードは拡張子フィルタと隠しファイルを切り替え、ファイル以外は確定できない", async () => {
    const browse = vi.fn(async () => listing("/home/me/.ssh", [dir("/home/me/.ssh/keys"), file("/home/me/.ssh/id_ed25519")]));
    const { onSelect } = await mount({
      browse,
      mode: "file",
      initialPath: "~/.ssh",
      filters: [{ name: "SQLite Database", extensions: ["sqlite", "db"] }],
    });
    // ドットで始まる区切りを含む初期位置では隠しファイルを表示して開く。
    expect(browse).toHaveBeenLastCalledWith({ path: "~/.ssh", include_files: true, include_hidden: true, extensions: ["sqlite", "db"] });

    fireEvent.click(screen.getByLabelText("SQLite Database (*.sqlite, *.db) のみ表示"));
    await settle();
    expect(browse).toHaveBeenLastCalledWith({ path: "/home/me/.ssh", include_files: true, include_hidden: true });
    fireEvent.click(screen.getByLabelText("隠しファイルを表示"));
    await settle();
    expect(browse).toHaveBeenLastCalledWith({ path: "/home/me/.ssh", include_files: true, include_hidden: false });

    const confirm = screen.getByRole("button", { name: "このファイルを選択" }) as HTMLButtonElement;
    fireEvent.click(screen.getByRole("option", { name: "keys/" }));
    expect(confirm.disabled).toBe(true);
    fireEvent.click(screen.getByRole("option", { name: "id_ed25519" }));
    expect(screen.getByRole("option", { name: "id_ed25519" }).getAttribute("aria-selected")).toBe("true");
    fireEvent.click(confirm);
    expect(onSelect).toHaveBeenCalledWith("/home/me/.ssh/id_ed25519");

    fireEvent.doubleClick(screen.getByRole("option", { name: "id_ed25519" }));
    expect(onSelect).toHaveBeenCalledTimes(2);
  });

  it("打ち切り通知とエラーを表示する", async () => {
    const browse = vi
      .fn<(params: FsBrowseLocalParams) => Promise<FsBrowseLocalResult>>()
      .mockResolvedValueOnce(listing("/big", [dir("/big/a"), dir("/big/b")], { truncated: true }))
      .mockRejectedValueOnce(new Error("permission_denied: /root"));
    await mount({ browse });
    expect(screen.getByText(/先頭 2 件を表示しています/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "再読込" }));
    await settle();
    const alertText = screen.getByRole("alert").textContent ?? "";
    expect(alertText).not.toContain("permission_denied");
    expect(alertText).not.toContain("/root");
    expect(alertText).toContain("フォルダを読み込めませんでした");
  });

  it("古い応答で一覧を巻き戻さない", async () => {
    const slow = deferred<FsBrowseLocalResult>();
    const browse = vi
      .fn<(params: FsBrowseLocalParams) => Promise<FsBrowseLocalResult>>()
      .mockReturnValueOnce(slow.promise)
      .mockResolvedValueOnce(listing("/fast", [dir("/fast/new")]));
    await mount({ browse });
    const pathInput = screen.getByLabelText("現在のパス");
    fireEvent.change(pathInput, { target: { value: "/fast" } });
    fireEvent.click(screen.getByRole("button", { name: "移動" }));
    await settle();
    await act(async () => slow.resolve(listing("/slow", [dir("/slow/old")])));
    expect(screen.getByRole("option", { name: "new/" })).toBeTruthy();
    expect(screen.queryByRole("option", { name: "old/" })).toBeNull();
  });

  it("Escape は capture 段階で止めて下層の購読者へ届けず、背景クリックとキャンセルでも閉じる", async () => {
    const parentEscape = vi.fn();
    const laterCapture = vi.fn();
    window.addEventListener("keydown", parentEscape);
    try {
      const { onClose } = await mount({ browse: async () => listing("/home/me", []) });
      window.addEventListener("keydown", laterCapture, { capture: true });
      const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
      document.body.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(true);
      expect(onClose).toHaveBeenCalledTimes(1);
      expect(parentEscape).not.toHaveBeenCalled();
      expect(laterCapture).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole("button", { name: "キャンセル" }));
      fireEvent.click(document.body.querySelector("[data-path-browser-modal-root]")!);
      fireEvent.click(screen.getByRole("dialog"));
      expect(onClose).toHaveBeenCalledTimes(3);
    } finally {
      window.removeEventListener("keydown", parentEscape);
      window.removeEventListener("keydown", laterCapture, { capture: true });
    }
  });

  it("読込失敗では表示中のフォルダを保ち、オプション切替で有効なフォルダを再読込する", async () => {
    const browse = vi
      .fn<(params: FsBrowseLocalParams) => Promise<FsBrowseLocalResult>>()
      .mockResolvedValueOnce(listing("/home/me", [dir("/home/me/a")]))
      .mockRejectedValueOnce(new Error("not_found: /missing"))
      .mockResolvedValueOnce(listing("/home/me", [dir("/home/me/a")]));
    await mount({ browse });
    fireEvent.change(screen.getByLabelText("現在のパス"), { target: { value: "/missing" } });
    fireEvent.click(screen.getByRole("button", { name: "移動" }));
    await settle();
    const alertText = screen.getByRole("alert").textContent ?? "";
    expect(alertText).not.toContain("not_found");
    expect(alertText).not.toContain("/missing");
    expect(alertText).toContain("フォルダを読み込めませんでした");
    fireEvent.click(screen.getByLabelText("隠しファイルを表示"));
    await settle();
    expect(browse).toHaveBeenLastCalledWith({ path: "/home/me", include_files: false, include_hidden: true });
  });

  it("フォルダモードではフィルタ指定があっても extensions を送らない", async () => {
    const browse = vi.fn(async () => listing("/home/me", []));
    await mount({ browse, filters: [{ name: "Log", extensions: ["jsonl"] }] });
    expect(browse).toHaveBeenLastCalledWith({ include_files: false, include_hidden: false });
  });

  it("読込中にアンマウントされたら応答を反映しない", async () => {
    const { result, unmount } = renderHook(() => useLatestRequest());
    const slow = deferred<string>();
    const apply = vi.fn();
    const run = result.current.run(() => slow.promise, apply);
    unmount();
    slow.resolve("late");
    await act(async () => run);
    expect(apply).not.toHaveBeenCalled();
  });

  it("送信ボタンを持たず、親フォームを送信しない", async () => {
    const submit = vi.fn((event: Event) => event.preventDefault());
    const browse = vi.fn(async () => listing("/home/me", [dir("/home/me/a")]));
    render(
      <form onSubmit={(e) => submit(e.nativeEvent)}>
        <LocalPathBrowserModal mode="directory" title="フォルダを選択" initialPath="" browse={browse} onSelect={vi.fn()} onClose={vi.fn()} />
      </form>,
    );
    await settle();
    const dialog = screen.getByRole("dialog");
    expect(dialog.querySelector("form")).toBeNull();
    for (const button of dialog.querySelectorAll("button")) expect(button.getAttribute("type")).toBe("button");
    fireEvent.keyDown(screen.getByLabelText("現在のパス"), { key: "Enter" });
    fireEvent.click(screen.getByRole("button", { name: "このフォルダを選択" }));
    expect(submit).not.toHaveBeenCalled();
  });
});

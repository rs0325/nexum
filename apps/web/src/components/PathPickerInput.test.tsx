import type { FsBrowseLocalResult } from "@nexum/rpc-types";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, type CoreStore } from "../core-store";
import type { DaemonConnection } from "../daemon-client";
import "../i18n";
import { deferred, settle } from "../panels/remoteTestSupport";
import { PathPickerInput, relativizePath, type PathPickerInputProps } from "./PathPickerInput";

const LISTING: FsBrowseLocalResult = {
  current_path: "/home/me/.ssh",
  parent_path: "/home/me",
  entries: [{ name: "id_ed25519", path: "/home/me/.ssh/id_ed25519", kind: "file", is_hidden: false, is_symlink: false }],
  truncated: false,
  quick_roots: [],
};

function installBridge(result: Promise<unknown>) {
  const invoke = vi.fn((_cmd: string, _args?: Record<string, unknown>) => result);
  window.__TAURI_INTERNALS__ = { invoke } as unknown as TauriInternals;
  return invoke;
}

function mount(props: Partial<PathPickerInputProps> = {}, initial = "") {
  const onChange = vi.fn();
  const callRpc = vi.fn(async () => LISTING);
  function Harness() {
    const [value, setValue] = useState(initial);
    return (
      <PathPickerInput
        label="秘密鍵のパス"
        mode="file"
        value={value}
        onChange={(next) => {
          onChange(next);
          setValue(next);
        }}
        {...props}
      />
    );
  }
  render(
    <CoreProvider value={{ store: {} as CoreStore, connection: { callRpc } as unknown as DaemonConnection }}>
      <Harness />
    </CoreProvider>,
  );
  const input = () => screen.getByLabelText("秘密鍵のパス") as HTMLInputElement;
  const browse = () => fireEvent.click(screen.getByRole("button", { name: "秘密鍵のパスを参照" }));
  return { onChange, callRpc, input, browse };
}

const modalRoot = () => document.body.querySelector("[data-path-browser-modal-root]");

describe("relativizePath", () => {
  it("区切り文字と Windows の大文字小文字を吸収して配下を相対化し、配下外は null を返す", () => {
    expect(relativizePath("/w/repo", "/w/repo/.nexum/prompts/base.md")).toBe(".nexum/prompts/base.md");
    expect(relativizePath("/w/repo/", "/w/repo/a.md")).toBe("a.md");
    expect(relativizePath("C:\\Work\\Repo", "c:/work/repo/Prompts\\Base.md")).toBe("Prompts/Base.md");
    expect(relativizePath("/w/repo", "/w/repo")).toBe(".");
    expect(relativizePath("/w/repo", "/w/repository/a.md")).toBeNull();
    expect(relativizePath("/w/Repo", "/w/repo/a.md")).toBeNull();
  });

  it("連続区切りを縮約し、`..` を含む結果は配下外として拒否する", () => {
    expect(relativizePath("/w//repo", "/w/repo//prompts///a.md")).toBe("prompts/a.md");
    expect(relativizePath("/w/repo", "/w/repo/../etc/passwd")).toBeNull();
    expect(relativizePath("C:\\Work\\Repo", "C:\\Work\\Repo\\a\\..\\..\\x")).toBeNull();
  });
});

describe("PathPickerInput", () => {
  afterEach(() => {
    cleanup();
    delete window.__TAURI_INTERNALS__;
  });

  it("ラベルを入力欄だけに紐付け、手入力をそのまま渡す", () => {
    const { input, onChange } = mount({ required: true, placeholder: "~/.ssh/id_ed25519" });
    expect(input().tagName).toBe("INPUT");
    expect(input().required).toBe(true);
    fireEvent.change(input(), { target: { value: "~/.ssh/id_rsa" } });
    expect(onChange).toHaveBeenCalledWith("~/.ssh/id_rsa");
    expect(screen.getByRole("button", { name: "秘密鍵のパスを参照" }).getAttribute("type")).toBe("button");
  });

  it("デスクトップでは OS ダイアログを開き、選択を反映して Web ブラウザを開かない", async () => {
    const invoke = installBridge(Promise.resolve({ canceled: false, path: "/home/me/.ssh/id_ed25519" }));
    const filters = [{ name: "Keys", extensions: ["pem"] }];
    const { onChange, callRpc, browse, input } = mount({ defaultPath: "~/.ssh", filters });
    browse();
    await settle();
    expect(invoke).toHaveBeenCalledWith("desktop_pick_file", { title: "ファイルを選択", defaultPath: "~/.ssh", filters });
    expect(onChange).toHaveBeenCalledWith("/home/me/.ssh/id_ed25519");
    expect(input().value).toBe("/home/me/.ssh/id_ed25519");
    expect(modalRoot()).toBeNull();
    expect(callRpc).not.toHaveBeenCalled();
  });

  it("デスクトップのキャンセルでは値を変えず、入力済みの値を初期位置に使う", async () => {
    const invoke = installBridge(Promise.resolve({ canceled: true, path: null }));
    const { onChange, browse, input } = mount({ mode: "directory", defaultPath: "~/.ssh" }, "/srv/keys");
    browse();
    await settle();
    expect(invoke).toHaveBeenCalledWith("desktop_pick_directory", { title: "フォルダを選択", defaultPath: "/srv/keys" });
    expect(onChange).not.toHaveBeenCalled();
    expect(input().value).toBe("/srv/keys");
  });

  it("ダイアログが失敗したら Web ブラウザへ切り替える", async () => {
    installBridge(Promise.reject(new Error("Command desktop_pick_file not found")));
    const { callRpc, browse } = mount({ defaultPath: "~/.ssh" });
    browse();
    await screen.findByRole("dialog");
    await settle();
    expect(modalRoot()).not.toBeNull();
    expect(callRpc).toHaveBeenCalledWith("fs.browse_local", { path: "~/.ssh", include_files: true, include_hidden: true });
  });

  it("多重起動（busy）などコマンド未登録以外の失敗では Web ブラウザを開かない", async () => {
    installBridge(Promise.reject(new Error("another file dialog is already open")));
    const { callRpc, browse, onChange } = mount({ defaultPath: "~/.ssh" });
    browse();
    await settle();
    await settle();
    expect(modalRoot()).toBeNull();
    expect(callRpc).not.toHaveBeenCalled();
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "秘密鍵のパスを参照" }).hasAttribute("disabled")).toBe(false);
  });

  it("ネイティブダイアログ待機中にアンマウントされても選択を反映しない", async () => {
    const pending = deferred<unknown>();
    installBridge(pending.promise);
    const { onChange, browse } = mount();
    browse();
    cleanup();
    pending.resolve({ canceled: false, path: "/home/me/.ssh/id_ed25519" });
    await settle();
    expect(onChange).not.toHaveBeenCalled();
  });

  it("secondaryAction は第 2 ボタンを並べ、独自のモード・タイトル・フィルタで開く", async () => {
    const invoke = installBridge(Promise.resolve({ canceled: false, path: "/logs/a.jsonl" }));
    const filters = [{ name: "Session log", extensions: ["jsonl", "json"] }];
    const { onChange } = mount({
      mode: "directory",
      browseLabel: "フォルダ…",
      dialogTitle: "ログフォルダ",
      defaultPath: "/logs",
      secondaryAction: { mode: "file", label: "ファイル…", title: "ログファイル", filters },
    });
    expect(screen.getByRole("button", { name: "秘密鍵のパスを参照" }).textContent).toBe("フォルダ…");
    fireEvent.click(screen.getByRole("button", { name: "ファイル…" }));
    await settle();
    expect(invoke).toHaveBeenCalledWith("desktop_pick_file", { title: "ログファイル", defaultPath: "/logs", filters });
    expect(onChange).toHaveBeenCalledWith("/logs/a.jsonl");
    fireEvent.click(screen.getByRole("button", { name: "秘密鍵のパスを参照" }));
    await settle();
    expect(invoke).toHaveBeenLastCalledWith("desktop_pick_directory", { title: "ログフォルダ", defaultPath: "/logs/a.jsonl" });
  });

  it("browseLocal 指定時は Web モーダルの一覧取得に使い、fs.browse_local を呼ばない", async () => {
    const browseLocal = vi.fn(async () => LISTING);
    const { callRpc, browse } = mount({ browseLocal });
    browse();
    await screen.findByRole("dialog");
    await settle();
    expect(browseLocal).toHaveBeenCalledWith({ include_files: true, include_hidden: false });
    expect(callRpc).not.toHaveBeenCalled();
  });

  it("ブラウザでは遅延ロードのモーダルで選ばせ、確定で閉じて値を反映する", async () => {
    const { onChange, callRpc, browse, input } = mount();
    browse();
    expect(await screen.findByRole("dialog", { name: "ファイルを選択" })).toBeTruthy();
    await settle();
    expect(callRpc).toHaveBeenCalledWith("fs.browse_local", { include_files: true, include_hidden: false });
    fireEvent.doubleClick(screen.getByRole("option", { name: "id_ed25519" }));
    expect(onChange).toHaveBeenCalledWith("/home/me/.ssh/id_ed25519");
    expect(input().value).toBe("/home/me/.ssh/id_ed25519");
    expect(modalRoot()).toBeNull();
  });

  it("ブラウザのキャンセルと Escape では値を変えず、親モーダルの Escape 購読や親フォーム送信を巻き込まない", async () => {
    const parentEscape = vi.fn();
    window.addEventListener("keydown", parentEscape);
    const submit = vi.fn();
    try {
      const callRpc = vi.fn(async () => LISTING);
      const onChange = vi.fn();
      render(
        <CoreProvider value={{ store: {} as CoreStore, connection: { callRpc } as unknown as DaemonConnection }}>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              submit();
            }}
          >
            <PathPickerInput label="探索パス" mode="directory" value="/w" onChange={onChange} />
          </form>
        </CoreProvider>,
      );
      fireEvent.click(screen.getByRole("button", { name: "探索パスを参照" }));
      await screen.findByRole("dialog");
      await settle();
      fireEvent.keyDown(screen.getByLabelText("現在のパス"), { key: "Enter" });
      fireEvent.keyDown(document.body, { key: "Escape" });
      expect(modalRoot()).toBeNull();
      expect(parentEscape).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole("button", { name: "探索パスを参照" }));
      await screen.findByRole("dialog");
      fireEvent.click(screen.getByRole("button", { name: "キャンセル" }));
      expect(modalRoot()).toBeNull();
      expect(onChange).not.toHaveBeenCalled();
      expect(submit).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener("keydown", parentEscape);
    }
  });

  it("relativeToRoot 配下の選択は相対パスへ変換し、相対値は root を補って初期位置にする", async () => {
    const invoke = installBridge(Promise.resolve({ canceled: false, path: "C:\\Work\\Repo\\.nexum\\prompts\\base.md" }));
    const { onChange, browse } = mount({ relativeToRoot: "C:\\work\\repo", requireWithinRoot: true }, "prompts/old.md");
    browse();
    await settle();
    expect(invoke).toHaveBeenCalledWith("desktop_pick_file", expect.objectContaining({ defaultPath: "C:\\work\\repo\\prompts\\old.md" }));
    expect(onChange).toHaveBeenCalledWith(".nexum/prompts/base.md");
  });

  it("requireWithinRoot なら配下外の選択を反映せず警告し、手入力で警告を消す", async () => {
    installBridge(Promise.resolve({ canceled: false, path: "/etc/prompt.md" }));
    const { onChange, browse, input } = mount({ relativeToRoot: "/w/repo", requireWithinRoot: true }, "a.md");
    browse();
    await settle();
    expect(onChange).not.toHaveBeenCalled();
    expect(input().value).toBe("a.md");
    expect(screen.getByRole("alert").textContent).toContain("/w/repo");
    fireEvent.change(input(), { target: { value: "b.md" } });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("requireWithinRoot でなければ配下外の選択は絶対パスのまま渡す", async () => {
    installBridge(Promise.resolve({ canceled: false, path: "/usr/local/bin/tool" }));
    const { onChange, browse } = mount({ relativeToRoot: "/w/repo" });
    browse();
    await settle();
    expect(onChange).toHaveBeenCalledWith("/usr/local/bin/tool");
  });
});

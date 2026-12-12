import type { SftpEntry } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { DaemonRpcError } from "../daemon-client/http";
import { deferred, lease, mountPanel, settle, target } from "./remoteTestSupport";
import SftpExplorerPanel, { SFTP_MAX_FILE_BYTES } from "./SftpExplorerPanel";

function utf8Base64(text: string): string {
  return btoa(String.fromCharCode(...new TextEncoder().encode(text)));
}

function fromUtf8Base64(base64: string): string {
  return new TextDecoder().decode(Uint8Array.from(atob(base64), (c) => c.charCodeAt(0)));
}

const entries: SftpEntry[] = [
  { name: "notes.txt", path: "/home/deploy/notes.txt", kind: "file", size_bytes: 15, modified_at_ms: 1 },
  { name: "huge.bin", path: "/home/deploy/huge.bin", kind: "file", size_bytes: SFTP_MAX_FILE_BYTES + 1 },
  { name: "app", path: "/home/deploy/app", kind: "directory", size_bytes: 0 },
];

function handlers(overrides: Record<string, (params: unknown) => unknown> = {}) {
  return {
    "remote.target.list": () => ({ targets: [target("t1")] }),
    "lease.list": () => ({ leases: [lease("l1")] }),
    "sftp.list_dir": (params: unknown) => {
      const { path } = params as { path: string };
      return path === "/home/deploy/app"
        ? { path, entries: [] }
        : { path: "/home/deploy", entries };
    },
    "sftp.read_file": (params: unknown) => ({
      path: (params as { path: string }).path,
      content_base64: utf8Base64("こんにちは"),
      bytes_read: 15,
      total_size_bytes: 15,
      eof: true,
    }),
    "sftp.write_file": (params: unknown) => ({ path: (params as { path: string }).path, bytes_written: 1 }),
    ...overrides,
  };
}

const editor = () => screen.getByLabelText("ファイル内容") as HTMLTextAreaElement;
const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;
type ListDirResult = { path: string; entries: SftpEntry[] };

describe("SftpExplorerPanel", () => {
  afterEach(cleanup);

  it("保持中リースでディレクトリを一覧し、パンくずで移動し、UTF-8 テキストを編集保存する", async () => {
    const { callsOf } = await mountPanel(handlers(), <SftpExplorerPanel workspaceId="w1" />);
    expect(callsOf("sftp.list_dir")[0]).toEqual({
      target_id: "t1",
      os_user: "deploy",
      scope: "*",
      lease_token: { lease_id: "l1", lease_epoch: 3 },
      path: ".",
    });
    const crumbs = screen.getByRole("navigation", { name: "パス" });
    expect(within(crumbs).getAllByRole("button").map((b) => b.textContent)).toEqual(["/", "home/", "deploy/"]);
    const names = screen.getAllByRole("button").map((b) => b.textContent);
    expect(names.indexOf("app/")).toBeLessThan(names.indexOf("notes.txt"));

    fireEvent.click(screen.getByRole("button", { name: "notes.txt" }));
    await settle();
    expect(editor().value).toBe("こんにちは");
    fireEvent.change(editor(), { target: { value: "さようなら" } });
    expect(screen.getByText(/未保存/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await settle();
    const [write] = callsOf("sftp.write_file") as { content_base64: string; atomic: boolean; lease_token: unknown }[];
    expect(fromUtf8Base64(write.content_base64)).toBe("さようなら");
    expect(write).toMatchObject({ atomic: true, lease_token: { lease_id: "l1", lease_epoch: 3 } });
    expect(screen.queryByText(/未保存/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "app/" }));
    await settle();
    expect(callsOf("sftp.list_dir").at(-1)).toMatchObject({ path: "/home/deploy/app" });
    expect(screen.getByText("空のディレクトリです")).toBeTruthy();
  });

  it("4 MiB を超えるファイルは読み込まずに上限を案内する", async () => {
    const { callsOf } = await mountPanel(handlers(), <SftpExplorerPanel workspaceId="w1" />);
    fireEvent.click(screen.getByRole("button", { name: "huge.bin" }));
    expect(screen.getByRole("alert").textContent).toContain("4.0 MiB を超えるファイルは開けません");
    expect(callsOf("sftp.read_file")).toEqual([]);
  });

  it("LeaseFencingRejected を受けたら警告バナーを出し、編集と保存を止める", async () => {
    await mountPanel(
      handlers({
        "sftp.write_file": () => {
          throw new DaemonRpcError({ code: "lease_fencing_rejected", message: "epoch 3 < 4" });
        },
      }),
      <SftpExplorerPanel workspaceId="w1" />,
    );
    fireEvent.click(screen.getByRole("button", { name: "notes.txt" }));
    await settle();
    fireEvent.change(editor(), { target: { value: "changed" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await settle();
    expect(document.querySelector("[data-fenced]")!.textContent).toContain("リースが失効または強制回収されました");
    expect(editor().readOnly).toBe(true);
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole("button", { name: "フォルダ作成" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("選択中リースの強制回収イベントで即座に警告する", async () => {
    const { emit } = await mountPanel(handlers(), <SftpExplorerPanel workspaceId="w1" />);
    expect(document.querySelector("[data-fenced]")).toBeNull();
    emit({ type: "lease_updated", lease: lease("l1", { state: "revoked", updated_at_ms: 9 }) });
    expect(document.querySelector("[data-fenced]")).toBeTruthy();
    const crumbs = screen.getByRole("navigation", { name: "パス" });
    expect((within(crumbs).getByRole("button", { name: "/" }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getAllByRole("button", { name: "名前変更" }).every((b) => (b as HTMLButtonElement).disabled)).toBe(true);
  });

  it("リースが無ければ lease.acquire で取得し、取得後に一覧を開く", async () => {
    const { callsOf } = await mountPanel(
      handlers({
        "lease.list": () => ({ leases: [] }),
        "lease.acquire": () => ({ lease: lease("l7"), token: { lease_id: "l7", lease_epoch: 3 } }),
      }),
      <SftpExplorerPanel workspaceId="w1" />,
    );
    expect(callsOf("sftp.list_dir")).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "リースを取得" }));
    await settle();
    expect(callsOf("lease.acquire")).toEqual([{ target_id: "t1", workspace_id: "w1", holder_label: "SFTP エクスプローラ" }]);
    expect(callsOf("sftp.list_dir")).toEqual([expect.objectContaining({ lease_token: { lease_id: "l7", lease_epoch: 3 } })]);
  });

  it("リース切替後に届いた旧リースの一覧応答・フェンシング拒否を破棄し、新リースの一覧をすぐ出す", async () => {
    const stale = deferred<ListDirResult>();
    const other: SftpEntry = { name: "other.txt", path: "/srv/other.txt", kind: "file", size_bytes: 1 };
    const { callsOf } = await mountPanel(
      handlers({
        "lease.list": () => ({ leases: [lease("l1"), lease("l2", { lease_epoch: 5 })] }),
        "sftp.list_dir": (params) =>
          (params as { lease_token: { lease_id: string } }).lease_token.lease_id === "l1"
            ? stale.promise
            : { path: "/srv", entries: [other] },
      }),
      <SftpExplorerPanel workspaceId="w1" />,
    );
    expect(callsOf("sftp.list_dir")).toHaveLength(1);
    fireEvent.change(screen.getAllByRole("combobox")[1], { target: { value: "l2" } });
    await settle();
    expect(callsOf("sftp.list_dir").at(-1)).toMatchObject({ lease_token: { lease_id: "l2", lease_epoch: 5 }, path: "." });
    expect(button("other.txt")).toBeTruthy();

    stale.reject(new DaemonRpcError({ code: "lease_fencing_rejected", message: "epoch 3 < 4" }));
    await settle();
    expect(document.querySelector("[data-fenced]")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(button("other.txt").disabled).toBe(false);
  });

  it("リース失効後は開く・名前変更の送信を受け付けない", async () => {
    const { emit, callsOf } = await mountPanel(handlers(), <SftpExplorerPanel workspaceId="w1" />);
    const notesRow = document.querySelector('[data-entry="notes.txt"]') as HTMLElement;
    fireEvent.click(within(notesRow).getByRole("button", { name: "名前変更" }));
    emit({ type: "lease_updated", lease: lease("l1", { state: "revoked", updated_at_ms: 9 }) });
    expect(button("app/").disabled).toBe(true);
    expect(button("huge.bin").disabled).toBe(true);
    const renameForm = screen.getByLabelText("新しい名前").closest("form")!;
    expect((within(renameForm).getByRole("button", { name: "名前変更" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("新しい名前"), { target: { value: "renamed" } });
    fireEvent.submit(renameForm);
    fireEvent.click(button("app/"));
    await settle();
    expect(callsOf("sftp.rename")).toEqual([]);
    expect(callsOf("sftp.list_dir")).toHaveLength(1);
  });

  it("区切り文字や .. を含む名前の変更・フォルダ作成は送信しない", async () => {
    const { callsOf } = await mountPanel(handlers(), <SftpExplorerPanel workspaceId="w1" />);
    const appRow = document.querySelector('[data-entry="app"]') as HTMLElement;
    fireEvent.click(within(appRow).getByRole("button", { name: "名前変更" }));
    fireEvent.change(screen.getByLabelText("新しい名前"), { target: { value: "../other" } });
    fireEvent.submit(screen.getByLabelText("新しい名前").closest("form")!);
    expect(within(appRow).getByRole("alert").textContent).toContain("名前に / や");

    fireEvent.change(screen.getByLabelText("新しいフォルダ名"), { target: { value: ".." } });
    fireEvent.click(button("フォルダ作成"));
    await settle();
    expect(callsOf("sftp.rename")).toEqual([]);
    expect(callsOf("sftp.mkdir")).toEqual([]);
    expect((screen.getByLabelText("新しいフォルダ名") as HTMLInputElement).value).toBe("..");
  });

  it("保存中に追記した内容は未保存として残し、上限超過の保存はエディタを残したままエラーにする", async () => {
    const write = deferred<{ path: string; bytes_written: number }>();
    const { callsOf } = await mountPanel(handlers({ "sftp.write_file": () => write.promise }), <SftpExplorerPanel workspaceId="w1" />);
    fireEvent.click(button("notes.txt"));
    await settle();
    fireEvent.change(editor(), { target: { value: "v1" } });
    fireEvent.click(button("保存"));
    fireEvent.change(editor(), { target: { value: "v1 + 追記" } });
    await act(async () => write.resolve({ path: "/home/deploy/notes.txt", bytes_written: 2 }));
    expect(callsOf("sftp.write_file")).toHaveLength(1);
    expect(editor().value).toBe("v1 + 追記");
    expect(screen.getByText(/未保存/)).toBeTruthy();

    fireEvent.change(editor(), { target: { value: "x".repeat(SFTP_MAX_FILE_BYTES + 1) } });
    fireEvent.click(button("保存"));
    expect(screen.getByRole("alert").textContent).toContain("4.0 MiB を超える内容は保存できません");
    expect(editor().value).toHaveLength(SFTP_MAX_FILE_BYTES + 1);
    expect(callsOf("sftp.write_file")).toHaveLength(1);
  });
});

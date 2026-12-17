import type { FsListDirEntry } from "@nexum/rpc-types";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RpcCaller } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import i18n from "../i18n";
import { FileTreePane } from "./FileTreePane";

const readme: FsListDirEntry = {
  name: "README.md",
  path: "/repo/README.md",
  relative_path: "README.md",
  kind: "file",
  byte_length: 1,
  is_hidden: false,
};

describe("FileTreePane", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ja");
  });
  afterEach(cleanup);

  it("ルートの読込失敗時は再試行ボタンで fs.list_dir を取り直す", async () => {
    let fail = true;
    const rpc = vi.fn(async (_method: string, params: { path: string }) => {
      if (fail) throw new DaemonRpcError({ code: "not_found", message: "gone" });
      return { root_path: "/repo", current_path: params.path, relative_path: "", entries: [readme], truncated: false };
    });
    render(
      <FileTreePane
        rpc={rpc as unknown as RpcCaller}
        workspaceId="w1"
        rootPath="/repo"
        activePath="/repo"
        revealRequest={null}
        onOpenFile={vi.fn()}
      />,
    );

    const alert = await screen.findByRole("alert");
    fail = false;
    fireEvent.click(within(alert).getByRole("button", { name: "再読み込み" }));

    expect(await screen.findByRole("treeitem", { name: "README.md" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(rpc.mock.calls.filter(([method, params]) => method === "fs.list_dir" && params.path === "/repo")).toHaveLength(2);
  });
});

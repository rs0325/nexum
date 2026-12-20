import type { WorktreeDiffParams, WorktreeDiffResult } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import { parseUnifiedDiff } from "./diffParser";
import DiffViewerPanel from "./DiffViewerPanel";

const DIFF = `diff --git a/src/app.ts b/src/app.ts
index 1111111..2222222 100644
--- a/src/app.ts
+++ b/src/app.ts
@@ -10,3 +10,4 @@ export function main() {
 const a = 1;
-const b = 2;
+const b = 3;
+const c = 4;
 return a;
\\ No newline at end of file
diff --git a/logo.png b/logo.png
Binary files a/logo.png and b/logo.png differ
`;

describe("parseUnifiedDiff", () => {
  it("ファイルごとに旧/新の行番号と追加・削除を割り当てる", () => {
    const [file, binary] = parseUnifiedDiff(DIFF);
    expect(file.path).toBe("src/app.ts");
    expect(file.rows.map(({ kind, oldLine, newLine, text }) => [kind, oldLine, newLine, text])).toEqual([
      ["hunk", undefined, undefined, "@@ -10,3 +10,4 @@ export function main() {"],
      ["context", 10, 10, "const a = 1;"],
      ["del", 11, undefined, "const b = 2;"],
      ["add", undefined, 11, "const b = 3;"],
      ["add", undefined, 12, "const c = 4;"],
      ["context", 12, 13, "return a;"],
      ["meta", undefined, undefined, "\\ No newline at end of file"],
    ]);
    expect(binary).toEqual({ path: "logo.png", rows: [{ kind: "meta", text: "Binary files a/logo.png and b/logo.png differ" }] });
  });

  it("CRLF の差分でも行末の \r を除いてパスと行を取り出す", () => {
    const [file, binary] = parseUnifiedDiff(DIFF.replace(/\n/g, "\r\n"));
    expect(file.path).toBe("src/app.ts");
    expect(file.rows.every((row) => !row.text.endsWith("\r"))).toBe(true);
    expect(binary.path).toBe("logo.png");
  });

  it("ハンクのない 100% rename をメタ行として返し、新しいパスを使う", () => {
    const [file] = parseUnifiedDiff(
      "diff --git a/old name.ts b/new name.ts\nsimilarity index 100%\nrename from old name.ts\nrename to new name.ts\n",
    );
    expect(file).toEqual({
      path: "new name.ts",
      rows: [
        { kind: "meta", text: "rename from old name.ts" },
        { kind: "meta", text: "rename to new name.ts" },
      ],
    });
  });

  it("クォートされたパス（空白・エスケープ・8 進 UTF-8）を復元する", () => {
    const [header, plus] = parseUnifiedDiff(
      [
        'diff --git "a/dir/a \\"q\\".txt" "b/dir/a \\"q\\".txt"',
        "Binary files differ",
        'diff --git "a/\\346\\227\\245.txt" "b/\\346\\227\\245.txt"',
        "--- /dev/null",
        '+++ "b/\\346\\227\\245.txt"',
        "@@ -0,0 +1 @@",
        "+x",
      ].join("\n"),
    );
    expect(header.path).toBe('dir/a "q".txt');
    expect(plus.path).toBe("日.txt");
  });
});

async function setup(respond: (params: WorktreeDiffParams) => WorktreeDiffResult) {
  const requests: WorktreeDiffParams[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    if (method !== "worktree.diff") throw new Error(`unexpected rpc ${method}`);
    requests.push(params as WorktreeDiffParams);
    return respond(params as WorktreeDiffParams);
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  render(
    <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
      <DiffViewerPanel workspaceId="w1" worktreePath="/work/feature" />
    </CoreProvider>,
  );
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  return requests;
}

/** ハイライト済み（トークン span 分割後）でも行テキストから差分行を引く。 */
function rowOf(text: string): HTMLTableRowElement {
  const row = [...document.querySelectorAll<HTMLTableRowElement>("tr.diff-row")].find(
    (tr) => tr.querySelector(".diff-code")?.textContent?.slice(1) === text,
  );
  if (!row) throw new Error(`差分行が見つかりません: ${text}`);
  return row;
}

function result(staged: boolean, overrides: Partial<WorktreeDiffResult> = {}): WorktreeDiffResult {
  return {
    worktree_path: "/work/feature",
    staged,
    diff_text: DIFF,
    truncated: false,
    total_bytes: DIFF.length,
    files: [
      { path: "src/app.ts", additions: 2, deletions: 1, is_binary: false },
      { path: "logo.png", additions: 0, deletions: 0, is_binary: true },
    ],
    ...overrides,
  };
}

describe("DiffViewerPanel", () => {
  afterEach(cleanup);

  it("ファイル統計と 2 列行番号付きの追加/削除行を表示し、Staged 切替と再読込で取り直す", async () => {
    const requests = await setup((params) => result(params.staged));
    expect(requests).toEqual([{ workspace_id: "w1", worktree_path: "/work/feature", staged: false }]);
    expect(screen.getAllByText("+2")).toHaveLength(2);
    expect(screen.getAllByText("-1")).toHaveLength(2);
    expect(screen.getByText("バイナリ")).toBeTruthy();
    const added = rowOf("const c = 4;");
    expect(added.dataset.kind).toBe("add");
    expect([...added.querySelectorAll(".diff-line-no")].map((cell) => cell.textContent)).toEqual(["", "12"]);
    expect(rowOf("const b = 2;").dataset.kind).toBe("del");
    expect(screen.queryByRole("status")).toBeNull();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Staged" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "再読込" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(requests.map((r) => r.staged)).toEqual([false, true, true]);
  });

  it("追加・削除・文脈行へ拡張子ベースのシンタックスハイライトを適用し、差分種別の背景を維持する", async () => {
    await setup((params) => result(params.staged));
    await waitFor(() => expect(document.querySelector(".diff-code .nx-tok-keyword")).toBeTruthy());
    for (const [text, kind] of [
      ["const a = 1;", "context"],
      ["const b = 2;", "del"],
      ["const c = 4;", "add"],
    ] as const) {
      const row = rowOf(text);
      expect(row.dataset.kind).toBe(kind);
      expect(row.querySelector(".nx-tok-keyword")?.textContent).toBe("const");
      expect(row.querySelector(".nx-tok-number")?.textContent).toMatch(/^\d$/);
    }
    const hunk = document.querySelector<HTMLTableRowElement>('tr.diff-row[data-kind="hunk"]')!;
    expect(hunk.querySelector("[class^='nx-tok-']")).toBeNull();
  });

  it("追加・削除行は太字の +/- 記号で示し、ファイルヘッダに追加・削除件数のバッジを出す", async () => {
    await setup((params) => result(params.staged));
    const sign = (text: string) => rowOf(text).querySelector<HTMLElement>(".diff-sign")!;
    expect(sign("const c = 4;").textContent).toBe("+");
    expect(sign("const b = 3;").textContent).toBe("+");
    expect(sign("const b = 2;").textContent).toBe("-");
    expect(sign("const a = 1;").textContent).toBe(" ");
    expect(sign("const c = 4;").getAttribute("aria-hidden")).toBe("true");

    const headers = [...document.querySelectorAll<HTMLElement>(".diff-file-header")];
    const app = headers.find((header) => header.textContent?.startsWith("src/app.ts"))!;
    expect(app.querySelector('.diff-count[data-kind="add"]')!.textContent).toBe("+2");
    expect(app.querySelector('.diff-count[data-kind="del"]')!.textContent).toBe("-1");
    const binary = headers.find((header) => header.textContent?.startsWith("logo.png"))!;
    expect(binary.querySelector(".diff-count")).toBeNull();
  });

  it("ファイル統計と差分ヘッダーのパスにファイル種別を付ける", async () => {
    await setup((params) => result(params.staged));
    for (const selector of [".diff-stat-path", ".diff-file-path"]) {
      const kinds = [...document.querySelectorAll(selector)].map((path) => path.getAttribute("data-file-kind"));
      expect(kinds).toEqual(["code-ts", "image"]);
    }
  });

  it("ハンクのない 100% rename をメタ行として表示する", async () => {
    const diffText = "diff --git a/old.ts b/new.ts\nsimilarity index 100%\nrename from old.ts\nrename to new.ts\n";
    await setup((params) =>
      result(params.staged, {
        diff_text: diffText,
        files: [{ path: "new.ts", additions: 0, deletions: 0, is_binary: false }],
      }),
    );
    expect(screen.getByText("rename from old.ts").closest("tr")!.dataset.kind).toBe("meta");
    expect(screen.getByText("rename to new.ts").closest("tr")!.dataset.kind).toBe("meta");
  });

  it("再読込に失敗したら古い切り詰めバナーを残さない", async () => {
    let fail = false;
    const requests: WorktreeDiffParams[] = [];
    const rpc = (async (_method: string, params?: unknown) => {
      requests.push(params as WorktreeDiffParams);
      if (fail) throw new Error("boom");
      return result(false, { truncated: true, total_bytes: 3 * 1024 * 1024 });
    }) as RpcCaller;
    render(
      <CoreProvider value={{ store: new CoreStore(rpc), connection: {} as DaemonConnection }}>
        <DiffViewerPanel workspaceId="w1" />
      </CoreProvider>,
    );
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(screen.getByRole("status")).toBeTruthy();
    fail = true;
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "再読込" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(requests).toHaveLength(2);
    expect(screen.getByRole("alert").textContent).toContain("boom");
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("512 KiB で切り詰められた差分は通知バナーを表示する", async () => {
    await setup((params) => result(params.staged, { truncated: true, total_bytes: 3 * 1024 * 1024 }));
    expect(screen.getByRole("status").textContent).toBe(
      "差分が大きいため先頭 512.0 KiB までを表示しています（全体 3.0 MiB）。",
    );
  });

  it("読込失敗時は再試行で取り直し、ディレクトリ消失中はワークスペースの再指定を促す", async () => {
    let fail = true;
    let requests = 0;
    const rpc = (async (method: string) => {
      if (method === "workspace.list") {
        return {
          workspaces: [
            {
              workspace_id: "w1",
              name: "w1",
              root_path: "/gone",
              is_git_repo: true,
              sort_order: 0,
              is_collapsed: false,
              root_missing: true,
              created_at_ms: 1,
              updated_at_ms: 1,
            },
          ],
        };
      }
      requests += 1;
      if (fail) throw new Error("boom");
      return result(false);
    }) as RpcCaller;
    const store = new CoreStore(rpc);
    await store.refreshWorkspaces();
    const onRebindWorkspace = vi.fn();
    render(
      <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
        <DiffViewerPanel workspaceId="w1" onRebindWorkspace={onRebindWorkspace} />
      </CoreProvider>,
    );
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const alert = screen.getByRole("alert");
    fireEvent.click(within(alert).getByRole("button", { name: "ディレクトリを再指定" }));
    expect(onRebindWorkspace).toHaveBeenCalledWith("w1");

    fail = false;
    await act(async () => {
      fireEvent.click(within(alert).getByRole("button", { name: "再読み込み" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(requests).toBe(2);
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

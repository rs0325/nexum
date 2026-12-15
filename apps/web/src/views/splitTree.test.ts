import { describe, expect, it } from "vitest";
import { dockPanelDescriptor } from "./dockTypes";
import {
  closePane,
  collectLeafIds,
  computeSplitGeometry,
  countLeaves,
  emptyWorkspaceLayout,
  findLeafById,
  findLeafByPanelId,
  MAX_SPLIT_RATIO,
  MIN_SPLIT_RATIO,
  openPanelInLayout,
  parseWorkspaceLayout,
  resizeBranch,
  serializeWorkspaceLayout,
  setPanePanel,
  splitPane,
  type WorkspaceSplitLayoutV2,
} from "./splitTree";

const session = (id: string) => dockPanelDescriptor({ kind: "session", sessionId: id });

function fourPanes(): WorkspaceSplitLayoutV2 {
  let layout = setPanePanel(emptyWorkspaceLayout(), "pane-1", session("a"));
  layout = splitPane(layout, "pane-1", "horizontal", session("b"));
  layout = splitPane(layout, "pane-2", "vertical", session("c"));
  return splitPane(layout, "pane-1", "vertical", session("d"));
}

function areaSum(layout: WorkspaceSplitLayoutV2): number {
  return computeSplitGeometry(layout.root).panes.reduce((sum, pane) => sum + pane.widthPct * pane.heightPct, 0);
}

describe("splitTree", () => {
  it("1→2→3→4 分割で新ペインをアクティブにし、5 枚目は拒否する", () => {
    const one = setPanePanel(emptyWorkspaceLayout(), "pane-1", session("a"));
    const two = splitPane(one, "pane-1", "horizontal");
    expect(collectLeafIds(two.root)).toEqual(["pane-1", "pane-2"]);
    expect(two.activePaneId).toBe("pane-2");
    expect(findLeafById(two.root, "pane-2")!.panel).toBeNull();
    expect(two.root.kind === "branch" && two.root.ratio).toBe(0.5);

    const four = fourPanes();
    expect(countLeaves(four.root)).toBe(4);
    expect(splitPane(four, four.activePaneId, "horizontal", session("e"))).toBe(four);
  });

  it("フラット座標はペイン ID 順で安定し、面積の合計が 100% になる", () => {
    const layout = fourPanes();
    const { panes, sashes } = computeSplitGeometry(layout.root);
    expect(panes.map((pane) => pane.paneId)).toEqual(["pane-1", "pane-2", "pane-3", "pane-4"]);
    expect(sashes).toHaveLength(3);
    expect(areaSum(layout)).toBeCloseTo(100 * 100);
    expect(panes.find((pane) => pane.panel?.id === "session:b")).toMatchObject({ leftPct: 50, topPct: 0, widthPct: 50, heightPct: 50 });

    const closed = closePane(layout, "pane-2");
    expect(computeSplitGeometry(closed.root).panes.map((pane) => pane.paneId)).toEqual(["pane-1", "pane-3", "pane-4"]);
    expect(areaSum(closed)).toBeCloseTo(100 * 100);
  });

  it("ペインを閉じると兄弟を昇格し、アクティブなら残存先頭へ移る。最後の 1 枚は閉じない", () => {
    const two = splitPane(setPanePanel(emptyWorkspaceLayout(), "pane-1", session("a")), "pane-1", "vertical", session("b"));
    const closed = closePane(two, "pane-2");
    expect(closed.root).toEqual({ kind: "leaf", id: "pane-1", panel: session("a") });
    expect(closed.activePaneId).toBe("pane-1");
    expect(closePane(closed, "pane-1")).toBe(closed);

    const keepActive = closePane({ ...two, activePaneId: "pane-1" }, "pane-2");
    expect(keepActive.activePaneId).toBe("pane-1");
  });

  it("同じパネルを重複させず既存ペインへフォーカスし、モードに応じて分割・差し替えする", () => {
    const two = splitPane(setPanePanel(emptyWorkspaceLayout(), "pane-1", session("a")), "pane-1", "horizontal");
    const focused = openPanelInLayout(two, session("a"), "split-right");
    expect(focused.activePaneId).toBe("pane-1");
    expect(countLeaves(focused.root)).toBe(2);
    expect(setPanePanel(two, "pane-2", session("a")).activePaneId).toBe("pane-1");
    expect(findLeafById(setPanePanel(two, "pane-2", session("a")).root, "pane-2")!.panel).toBeNull();

    const replaced = openPanelInLayout(two, session("b"));
    expect(findLeafById(replaced.root, "pane-2")!.panel).toEqual(session("b"));
    const split = openPanelInLayout(replaced, session("c"), "split-down");
    expect(countLeaves(split.root)).toBe(3);
    expect(findLeafByPanelId(split.root, "session:c")!.id).toBe(split.activePaneId);

    const full = fourPanes();
    const overflow = openPanelInLayout(full, session("e"), "split-right");
    expect(countLeaves(overflow.root)).toBe(4);
    expect(findLeafById(overflow.root, full.activePaneId)!.panel).toEqual(session("e"));
  });

  it("分岐比率を 0.15..0.85 へ丸め、非有限値は無視する", () => {
    const two = splitPane(emptyWorkspaceLayout(), "pane-1", "horizontal");
    const branchId = two.root.id;
    const ratio = (layout: WorkspaceSplitLayoutV2) => (layout.root.kind === "branch" ? layout.root.ratio : null);
    expect(ratio(resizeBranch(two, branchId, 0.01))).toBe(MIN_SPLIT_RATIO);
    expect(ratio(resizeBranch(two, branchId, 2))).toBe(MAX_SPLIT_RATIO);
    expect(ratio(resizeBranch(two, branchId, 0.3))).toBe(0.3);
    expect(resizeBranch(two, branchId, Number.NaN)).toBe(two);
    expect(resizeBranch(two, branchId, Number.POSITIVE_INFINITY)).toBe(two);
  });

  it("version 2 を往復でき、不正な比率・重複パネル・不明なアクティブ ID を修復する", () => {
    const layout = fourPanes();
    expect(parseWorkspaceLayout(serializeWorkspaceLayout(layout))).toEqual({ layout, issue: null });

    const broken = {
      version: 2,
      activePaneId: "nope",
      root: {
        kind: "branch",
        id: "split-1",
        direction: "horizontal",
        ratio: 9,
        first: { kind: "leaf", id: "pane-1", panel: { id: "x", ref: { kind: "session", sessionId: "a" } } },
        second: { kind: "leaf", id: "pane-2", panel: { id: "y", ref: { kind: "session", sessionId: "a" } } },
      },
    };
    const parsed = parseWorkspaceLayout(JSON.stringify(broken));
    expect(parsed.issue).toBe("repaired");
    expect(parsed.layout.activePaneId).toBe("pane-1");
    expect(parsed.layout.root.kind === "branch" && parsed.layout.root.ratio).toBe(MAX_SPLIT_RATIO);
    expect(findLeafById(parsed.layout.root, "pane-1")!.panel).toEqual(session("a"));
    expect(findLeafById(parsed.layout.root, "pane-2")!.panel).toBeNull();
  });

  it("非数値・非有限の比率と空文字 ID を修復対象として検知する", () => {
    const sessionLeaf = (id: string, sessionId: string) => ({ kind: "leaf", id, panel: { id: "", ref: { kind: "session", sessionId } } });
    const branchJson = (ratio: unknown) =>
      `{"version":2,"activePaneId":"pane-1","root":{"kind":"branch","id":"split-1","direction":"horizontal"${
        ratio === undefined ? "" : `,"ratio":${ratio}`
      },"first":${JSON.stringify(sessionLeaf("pane-1", "a"))},"second":${JSON.stringify(sessionLeaf("pane-2", "b"))}}}`;
    for (const ratio of ["null", '"abc"', undefined, "1e999"]) {
      const parsed = parseWorkspaceLayout(branchJson(ratio));
      expect(parsed.issue).toBe("repaired");
      expect(parsed.layout.root.kind === "branch" && parsed.layout.root.ratio).toBe(0.5);
    }

    const emptyId = parseWorkspaceLayout(
      JSON.stringify({
        version: 2,
        activePaneId: "pane-1",
        root: { kind: "branch", id: "split-1", direction: "horizontal", ratio: 0.5, first: sessionLeaf("pane-1", "a"), second: sessionLeaf("", "b") },
      }),
    );
    expect(emptyId.issue).toBe("repaired");
    expect(emptyId.layout.root).toEqual({ kind: "leaf", id: "pane-1", panel: session("a") });
  });

  it("__proto__ などの危険なキーを取り除き、修復対象として検知する", () => {
    const json =
      '{"version":2,"activePaneId":"pane-1","root":{"kind":"leaf","id":"pane-1","panel":{"id":"","ref":' +
      '{"kind":"extension","panelTypeId":"t","instanceId":"i","params":{"__proto__":"x","constructor":"y","prototype":"z","ok":"1"}}}}}';
    const parsed = parseWorkspaceLayout(json);
    expect(parsed.issue).toBe("repaired");
    const ref = findLeafById(parsed.layout.root, "pane-1")!.panel!.ref;
    expect(ref.kind === "extension" && Object.keys(ref.params ?? {})).toEqual(["ok"]);
    expect(({} as Record<string, unknown>).x).toBeUndefined();

    const v1 = parseWorkspaceLayout(
      '{"grid":{"root":{"type":"leaf","data":{"views":["__proto__"]}}},"panels":{"s":{"contentComponent":"session","params":{"sessionId":"a","__proto__":{"sessionId":"b"}}}}}',
    );
    expect(v1).toEqual({ layout: emptyWorkspaceLayout(), issue: "migrated" });
    const v1Fallback = parseWorkspaceLayout(
      '{"panels":{"s":{"contentComponent":"session","params":{"__proto__":{"sessionId":"b"}}}}}',
    );
    expect(v1Fallback.layout).toEqual(emptyWorkspaceLayout());
  });

  it("4 枚を超えるリーフや深すぎるツリーを安全に修復する", () => {
    const leaf = (n: number) => ({ kind: "leaf", id: `pane-${n}`, panel: { id: "", ref: { kind: "pty", ptyId: `p${n}` } } });
    let root: unknown = leaf(0);
    for (let n = 1; n <= 5; n++) root = { kind: "branch", id: `split-${n}`, direction: "vertical", ratio: 0.5, first: root, second: leaf(n) };
    const parsed = parseWorkspaceLayout(JSON.stringify({ version: 2, root, activePaneId: "pane-0" }));
    expect(parsed.issue).toBe("repaired");
    expect(countLeaves(parsed.layout.root)).toBe(4);

    let deep: unknown = leaf(0);
    for (let n = 1; n <= 40; n++) deep = { kind: "branch", id: `split-${n}`, direction: "vertical", ratio: 0.5, first: deep, second: leaf(n) };
    const deepParsed = parseWorkspaceLayout(JSON.stringify({ version: 2, root: deep, activePaneId: "pane-1" }));
    expect(countLeaves(deepParsed.layout.root)).toBeLessThanOrEqual(4);
  });

  it("旧 Dockview v1 JSON から各グループのアクティブパネルを最大 4 枚移行する", () => {
    const group = (views: string[], activeView?: string) => ({ type: "leaf", data: { views, activeView, id: views[0] } });
    const v1 = {
      grid: {
        root: {
          type: "branch",
          data: [
            group(["session:a", "pty:p1"], "pty:p1"),
            { type: "branch", data: [group(["session:b"]), group(["diff:"]), group(["session:c"]), group(["session:d"])] },
          ],
        },
        width: 100,
        height: 100,
        orientation: "HORIZONTAL",
      },
      panels: {
        "session:a": { id: "session:a", contentComponent: "session", params: { sessionId: "a" } },
        "pty:p1": { id: "pty:p1", contentComponent: "pty", params: { ptyId: "p1" } },
        "session:b": { id: "session:b", contentComponent: "session", params: { sessionId: "b" } },
        "diff:": { id: "diff:", contentComponent: "diff", params: { workspaceId: "w1" } },
        "session:c": { id: "session:c", contentComponent: "session", params: { sessionId: "c" } },
        "session:d": { id: "session:d", contentComponent: "session", params: { sessionId: "d" } },
      },
      activeGroup: "x",
    };
    const parsed = parseWorkspaceLayout(JSON.stringify(v1));
    expect(parsed.issue).toBe("migrated");
    expect(computeSplitGeometry(parsed.layout.root).panes.map((pane) => pane.panel?.id)).toEqual([
      "pty:p1",
      "session:b",
      "diff:",
      "session:c",
    ]);
    expect(parseWorkspaceLayout('{"grid":{"root":{}},"panels":{}}').layout).toEqual(emptyWorkspaceLayout());
  });

  it("壊れた JSON・未知形式は空レイアウトへフォールバックし、未保存は issue なしで開く", () => {
    for (const json of ["{broken", "null", "[]", '{"version":3}', '{"version":2,"root":{"kind":"leaf"}}']) {
      expect(parseWorkspaceLayout(json)).toEqual({ layout: emptyWorkspaceLayout(), issue: "invalid" });
    }
    expect(parseWorkspaceLayout(undefined)).toEqual({ layout: emptyWorkspaceLayout(), issue: null });
  });
});

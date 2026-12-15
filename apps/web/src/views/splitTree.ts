import { dockPanelDescriptor, type DockOpenMode, type DockPanelDescriptor, type DockPanelRef } from "./dockTypes";

/** `horizontal` は左右分割、`vertical` は上下分割。 */
export type SplitDirection = "horizontal" | "vertical";

/** `panel: null` は空ペイン（セッション選択ピッカーを表示する）。 */
export interface SplitLeafNode {
  kind: "leaf";
  id: string;
  panel: DockPanelDescriptor | null;
}

/** `ratio` は `first` が占める割合。 */
export interface SplitBranchNode {
  kind: "branch";
  id: string;
  direction: SplitDirection;
  ratio: number;
  first: SplitNode;
  second: SplitNode;
}

export type SplitNode = SplitLeafNode | SplitBranchNode;

export interface WorkspaceSplitLayoutV2 {
  version: 2;
  root: SplitNode;
  activePaneId: string;
}

export interface PaneRect {
  paneId: string;
  panel: DockPanelDescriptor | null;
  leftPct: number;
  topPct: number;
  widthPct: number;
  heightPct: number;
}

/** 分岐ノードの境界。`region*` は分岐ノード全体の領域、`positionPct` は境界線の位置（分割軸方向の %）。 */
export interface SashRect {
  branchId: string;
  direction: SplitDirection;
  ratio: number;
  positionPct: number;
  regionLeftPct: number;
  regionTopPct: number;
  regionWidthPct: number;
  regionHeightPct: number;
}

export interface SplitGeometry {
  panes: PaneRect[];
  sashes: SashRect[];
}

/** `issue` は復元時の扱い。`invalid` は空レイアウトへ戻したことを示す。 */
export interface ParsedWorkspaceLayout {
  layout: WorkspaceSplitLayoutV2;
  issue: null | "migrated" | "repaired" | "invalid";
}

export const MAX_SPLIT_PANES = 4;
export const MIN_SPLIT_RATIO = 0.15;
export const MAX_SPLIT_RATIO = 0.85;
const MAX_PARSE_DEPTH = 16;

function idNumber(id: string): number {
  const match = /-(\d+)$/.exec(id);
  return match ? Number(match[1]) : 0;
}

function collectNodeIds(node: SplitNode, out: string[] = []): string[] {
  out.push(node.id);
  if (node.kind === "branch") {
    collectNodeIds(node.first, out);
    collectNodeIds(node.second, out);
  }
  return out;
}

/** 既存 ID より大きい連番で採番する。新ペインが常にフラット配列の末尾へ並び、既存ペインの DOM が動かない。 */
function nextId(root: SplitNode, prefix: "pane" | "split"): string {
  const max = Math.max(0, ...collectNodeIds(root).map(idNumber));
  return `${prefix}-${max + 1}`;
}

function clampRatio(ratio: number): number {
  return Math.min(MAX_SPLIT_RATIO, Math.max(MIN_SPLIT_RATIO, ratio));
}

function leaf(id: string, panel: DockPanelDescriptor | null): SplitLeafNode {
  return { kind: "leaf", id, panel };
}

export function emptyWorkspaceLayout(): WorkspaceSplitLayoutV2 {
  return { version: 2, root: leaf("pane-1", null), activePaneId: "pane-1" };
}

export function collectLeafIds(root: SplitNode): string[] {
  return collectLeaves(root).map((node) => node.id);
}

function collectLeaves(node: SplitNode, out: SplitLeafNode[] = []): SplitLeafNode[] {
  if (node.kind === "leaf") out.push(node);
  else {
    collectLeaves(node.first, out);
    collectLeaves(node.second, out);
  }
  return out;
}

export function countLeaves(root: SplitNode): number {
  return collectLeaves(root).length;
}

export function findLeafById(root: SplitNode, paneId: string): SplitLeafNode | null {
  return collectLeaves(root).find((node) => node.id === paneId) ?? null;
}

export function findLeafByPanelId(root: SplitNode, panelId: string): SplitLeafNode | null {
  return collectLeaves(root).find((node) => node.panel?.id === panelId) ?? null;
}

function replaceNode(node: SplitNode, targetId: string, replace: (target: SplitNode) => SplitNode): SplitNode {
  if (node.id === targetId) return replace(node);
  if (node.kind === "leaf") return node;
  const first = replaceNode(node.first, targetId, replace);
  const second = replaceNode(node.second, targetId, replace);
  return first === node.first && second === node.second ? node : { ...node, first, second };
}

/** 対象ペインを 2 分割し、新ペインをアクティブにする。上限（4 ペイン）到達時・対象不在時は無変更。 */
export function splitPane(
  layout: WorkspaceSplitLayoutV2,
  targetPaneId: string,
  direction: SplitDirection,
  initialPanel: DockPanelDescriptor | null = null,
): WorkspaceSplitLayoutV2 {
  if (countLeaves(layout.root) >= MAX_SPLIT_PANES || !findLeafById(layout.root, targetPaneId)) return layout;
  if (initialPanel && findLeafByPanelId(layout.root, initialPanel.id)) return openPanelInLayout(layout, initialPanel);
  const paneId = nextId(layout.root, "pane");
  const branchId = nextId(layout.root, "split");
  const root = replaceNode(layout.root, targetPaneId, (target) => ({
    kind: "branch",
    id: branchId,
    direction,
    ratio: 0.5,
    first: target,
    second: leaf(paneId, initialPanel),
  }));
  return { ...layout, root, activePaneId: paneId };
}

function removeLeaf(node: SplitNode, paneId: string): SplitNode | null {
  if (node.kind === "leaf") return node.id === paneId ? null : node;
  const first = removeLeaf(node.first, paneId);
  const second = removeLeaf(node.second, paneId);
  if (!first) return second;
  if (!second) return first;
  return first === node.first && second === node.second ? node : { ...node, first, second };
}

/** ペインを閉じて兄弟ノードを親の位置へ昇格する。最後の 1 ペインは閉じない。 */
export function closePane(layout: WorkspaceSplitLayoutV2, targetPaneId: string): WorkspaceSplitLayoutV2 {
  if (countLeaves(layout.root) <= 1 || !findLeafById(layout.root, targetPaneId)) return layout;
  const root = removeLeaf(layout.root, targetPaneId)!;
  const activePaneId = layout.activePaneId === targetPaneId ? collectLeafIds(root)[0] : layout.activePaneId;
  return { ...layout, root, activePaneId };
}

/** アクティブペインを切り替える。存在しない ID は無視する。 */
export function focusPane(layout: WorkspaceSplitLayoutV2, paneId: string): WorkspaceSplitLayoutV2 {
  if (layout.activePaneId === paneId || !findLeafById(layout.root, paneId)) return layout;
  return { ...layout, activePaneId: paneId };
}

/**
 * ペインの表示パネルを差し替えてアクティブにする。
 * 同じパネルが別ペインに既にある場合は重複させず、そのペインへフォーカスを移す。
 */
export function setPanePanel(
  layout: WorkspaceSplitLayoutV2,
  targetPaneId: string,
  panel: DockPanelDescriptor | null,
): WorkspaceSplitLayoutV2 {
  if (!findLeafById(layout.root, targetPaneId)) return layout;
  const existing = panel ? findLeafByPanelId(layout.root, panel.id) : null;
  if (existing) return focusPane(layout, existing.id);
  const root = replaceNode(layout.root, targetPaneId, () => leaf(targetPaneId, panel));
  return { ...layout, root, activePaneId: targetPaneId };
}

/**
 * パネルを開く。既に開いていればそのペインへフォーカスする。
 * `split-*` は上限到達時にアクティブペインへの差し替えとして扱う。
 */
export function openPanelInLayout(
  layout: WorkspaceSplitLayoutV2,
  panel: DockPanelDescriptor,
  mode: DockOpenMode = "active",
): WorkspaceSplitLayoutV2 {
  const existing = findLeafByPanelId(layout.root, panel.id);
  if (existing) return focusPane(layout, existing.id);
  if (mode !== "active" && countLeaves(layout.root) < MAX_SPLIT_PANES) {
    return splitPane(layout, layout.activePaneId, mode === "split-right" ? "horizontal" : "vertical", panel);
  }
  return setPanePanel(layout, layout.activePaneId, panel);
}

/** 分岐の比率を `MIN_SPLIT_RATIO..MAX_SPLIT_RATIO` へ丸めて更新する。非有限値は無視する。 */
export function resizeBranch(layout: WorkspaceSplitLayoutV2, branchId: string, nextRatio: number): WorkspaceSplitLayoutV2 {
  if (!Number.isFinite(nextRatio)) return layout;
  const ratio = clampRatio(nextRatio);
  const root = replaceNode(layout.root, branchId, (node) =>
    node.kind === "branch" && node.ratio !== ratio ? { ...node, ratio } : node,
  );
  return root === layout.root ? layout : { ...layout, root };
}

/**
 * ツリーをフラットな絶対配置へ投影する。`panes` はペイン ID の採番順で安定して並ぶため、
 * 分割・閉鎖で既存ペインの React ツリー上の位置が変わらない。
 */
export function computeSplitGeometry(root: SplitNode): SplitGeometry {
  const panes: PaneRect[] = [];
  const sashes: SashRect[] = [];
  const walk = (node: SplitNode, left: number, top: number, width: number, height: number) => {
    if (node.kind === "leaf") {
      panes.push({ paneId: node.id, panel: node.panel, leftPct: left, topPct: top, widthPct: width, heightPct: height });
      return;
    }
    const region = { regionLeftPct: left, regionTopPct: top, regionWidthPct: width, regionHeightPct: height };
    if (node.direction === "horizontal") {
      const firstWidth = width * node.ratio;
      walk(node.first, left, top, firstWidth, height);
      walk(node.second, left + firstWidth, top, width - firstWidth, height);
      sashes.push({ branchId: node.id, direction: node.direction, ratio: node.ratio, positionPct: left + firstWidth, ...region });
    } else {
      const firstHeight = height * node.ratio;
      walk(node.first, left, top, width, firstHeight);
      walk(node.second, left, top + firstHeight, width, height - firstHeight);
      sashes.push({ branchId: node.id, direction: node.direction, ratio: node.ratio, positionPct: top + firstHeight, ...region });
    }
  };
  walk(root, 0, 0, 100, 100);
  const compareIds = (x: string, y: string) => idNumber(x) - idNumber(y) || x.localeCompare(y);
  panes.sort((a, b) => compareIds(a.paneId, b.paneId));
  sashes.sort((a, b) => compareIds(a.branchId, b.branchId));
  return { panes, sashes };
}

export function serializeWorkspaceLayout(layout: WorkspaceSplitLayoutV2): string {
  return JSON.stringify(layout);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);

function hasUnsafeKey(value: Record<string, unknown>): boolean {
  return Object.keys(value).some((key) => UNSAFE_KEYS.has(key));
}

function optionalString(value: unknown): value is string | undefined {
  return value === undefined || typeof value === "string";
}

/** 保存データからパネル参照を検証して取り出す。未知の種別・型不一致は `null`。 */
export function parseDockPanelRef(value: unknown): DockPanelRef | null {
  if (!isRecord(value)) return null;
  const v = value;
  switch (v.kind) {
    case "session":
      return typeof v.sessionId === "string" ? { kind: "session", sessionId: v.sessionId } : null;
    case "pty":
      return typeof v.ptyId === "string" ? { kind: "pty", ptyId: v.ptyId } : null;
    case "diff":
      if (typeof v.workspaceId !== "string" || !optionalString(v.worktreePath)) return null;
      return { kind: "diff", workspaceId: v.workspaceId, ...(v.worktreePath ? { worktreePath: v.worktreePath } : {}) };
    case "extension": {
      if (typeof v.panelTypeId !== "string" || typeof v.instanceId !== "string") return null;
      const params = isRecord(v.params)
        ? Object.fromEntries(
            Object.entries(v.params).filter(
              (entry): entry is [string, string] => !UNSAFE_KEYS.has(entry[0]) && typeof entry[1] === "string",
            ),
          )
        : undefined;
      return { kind: "extension", panelTypeId: v.panelTypeId, instanceId: v.instanceId, ...(params ? { params } : {}) };
    }
    case "lease-monitor":
      return optionalString(v.targetId) ? { kind: "lease-monitor", ...(v.targetId ? { targetId: v.targetId } : {}) } : null;
    case "sftp":
      if (!optionalString(v.targetId) || !optionalString(v.leaseId)) return null;
      return { kind: "sftp", ...(v.targetId ? { targetId: v.targetId } : {}), ...(v.leaseId ? { leaseId: v.leaseId } : {}) };
    case "db-inspector":
      return optionalString(v.profileId) ? { kind: "db-inspector", ...(v.profileId ? { profileId: v.profileId } : {}) } : null;
    default:
      return null;
  }
}

/** パネル列から 1〜4 ペインの既定配置を組み立てる（旧形式の移行・上限超過の修復用）。 */
function layoutFromPanels(panels: DockPanelDescriptor[]): WorkspaceSplitLayoutV2 {
  const [a, b, c, d] = panels.slice(0, MAX_SPLIT_PANES);
  let layout = emptyWorkspaceLayout();
  if (!a) return layout;
  layout = setPanePanel(layout, "pane-1", a);
  if (b) layout = splitPane(layout, "pane-1", "horizontal", b);
  if (c) layout = splitPane(layout, "pane-2", "vertical", c);
  if (d) layout = splitPane(layout, "pane-1", "vertical", d);
  return { ...layout, activePaneId: "pane-1" };
}

interface NodeParseState {
  ids: Set<string>;
  panelIds: Set<string>;
  repaired: boolean;
}

function parseNode(value: unknown, depth: number, state: NodeParseState): SplitNode | null {
  if (depth > MAX_PARSE_DEPTH || !isRecord(value) || typeof value.id !== "string" || value.id.length === 0 || state.ids.has(value.id)) {
    state.repaired = true;
    return null;
  }
  state.ids.add(value.id);
  if (value.kind === "leaf") {
    let panel: DockPanelDescriptor | null = null;
    if (value.panel !== null) {
      const rawRef = isRecord(value.panel) ? value.panel.ref : undefined;
      const ref = parseDockPanelRef(rawRef);
      panel = ref ? dockPanelDescriptor(ref) : null;
      if (panel && state.panelIds.has(panel.id)) panel = null;
      if (!panel || (isRecord(rawRef) && isRecord(rawRef.params) && hasUnsafeKey(rawRef.params))) state.repaired = true;
      else state.panelIds.add(panel.id);
    }
    return leaf(value.id, panel);
  }
  if (value.kind !== "branch" || (value.direction !== "horizontal" && value.direction !== "vertical")) {
    state.repaired = true;
    return null;
  }
  const first = parseNode(value.first, depth + 1, state);
  const second = parseNode(value.second, depth + 1, state);
  if (!first || !second) {
    state.repaired = true;
    return first ?? second;
  }
  let ratio = 0.5;
  if (typeof value.ratio !== "number" || !Number.isFinite(value.ratio)) state.repaired = true;
  else {
    ratio = clampRatio(value.ratio);
    if (ratio !== value.ratio) state.repaired = true;
  }
  return { kind: "branch", id: value.id, direction: value.direction, ratio, first, second };
}

function parseV2(value: Record<string, unknown>): ParsedWorkspaceLayout {
  const state: NodeParseState = { ids: new Set(), panelIds: new Set(), repaired: false };
  const root = parseNode(value.root, 0, state);
  if (!root) return { layout: emptyWorkspaceLayout(), issue: "invalid" };
  if (countLeaves(root) > MAX_SPLIT_PANES) {
    const panels = collectLeaves(root).flatMap((node) => (node.panel ? [node.panel] : []));
    return { layout: layoutFromPanels(panels), issue: "repaired" };
  }
  const leafIds = collectLeafIds(root);
  const activePaneId =
    typeof value.activePaneId === "string" && leafIds.includes(value.activePaneId) ? value.activePaneId : leafIds[0];
  const repaired = state.repaired || activePaneId !== value.activePaneId;
  return { layout: { version: 2, root, activePaneId }, issue: repaired ? "repaired" : null };
}

/** 旧 Dockview レイアウトから各グループのアクティブパネルを先頭から最大 4 枚取り出す。 */
function migrateDockviewV1(value: Record<string, unknown>): ParsedWorkspaceLayout {
  const panels = isRecord(value.panels) ? value.panels : {};
  const ids: string[] = [];
  const visit = (node: unknown, depth: number) => {
    if (depth > MAX_PARSE_DEPTH || !isRecord(node)) return;
    if (node.type === "leaf" && isRecord(node.data)) {
      const views = Array.isArray(node.data.views) ? node.data.views : [];
      const active = typeof node.data.activeView === "string" ? node.data.activeView : views[0];
      if (typeof active === "string") ids.push(active);
    } else if (node.type === "branch" && Array.isArray(node.data)) {
      for (const child of node.data) visit(child, depth + 1);
    }
  };
  visit(isRecord(value.grid) ? value.grid.root : undefined, 0);
  if (ids.length === 0) ids.push(...Object.keys(panels));
  const descriptors: DockPanelDescriptor[] = [];
  for (const id of ids) {
    const panel = Object.hasOwn(panels, id) ? panels[id] : undefined;
    if (!isRecord(panel) || typeof panel.contentComponent !== "string") continue;
    const params = isRecord(panel.params)
      ? Object.fromEntries(Object.entries(panel.params).filter(([key]) => !UNSAFE_KEYS.has(key)))
      : {};
    const ref = parseDockPanelRef({ ...params, kind: panel.contentComponent });
    const descriptor = ref ? dockPanelDescriptor(ref) : null;
    if (descriptor && !descriptors.some((d) => d.id === descriptor.id)) descriptors.push(descriptor);
  }
  return { layout: layoutFromPanels(descriptors), issue: "migrated" };
}

/**
 * 保存済みレイアウト JSON を復元する。`version: 2` は検証して修復し、旧 Dockview 形式は移行する。
 * 解釈できない JSON は空レイアウトと `issue: "invalid"` を返し、例外は投げない。
 */
export function parseWorkspaceLayout(json: string | null | undefined): ParsedWorkspaceLayout {
  if (!json) return { layout: emptyWorkspaceLayout(), issue: null };
  let value: unknown;
  try {
    value = JSON.parse(json);
  } catch {
    return { layout: emptyWorkspaceLayout(), issue: "invalid" };
  }
  if (!isRecord(value)) return { layout: emptyWorkspaceLayout(), issue: "invalid" };
  if (value.version === 2) return parseV2(value);
  if ("grid" in value || "panels" in value) return migrateDockviewV1(value);
  return { layout: emptyWorkspaceLayout(), issue: "invalid" };
}

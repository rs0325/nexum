import type { WorkflowNode, WorkflowNodeTone } from "@nexum/rpc-types";
import type { ComponentType } from "react";

export interface DockPanelExtensionProps {
  workspaceId: string;
  instanceId: string;
  params: Record<string, string>;
}

/** Dock に追加できるパネル型。`panelTypeId` は `DockPanelRef` の `extension` 参照で指定する。 */
export interface DockPanelExtension {
  panelTypeId: string;
  /** タブに表示する既定のタイトル。 */
  title: string;
  component: ComponentType<DockPanelExtensionProps>;
}

export interface CanvasNodeExtensionProps {
  node: WorkflowNode;
  tone: WorkflowNodeTone;
  selected: boolean;
}

/** Workflow Canvas のカスタムノード。`nodeType` が `WorkflowNode.node_type` と一致するノードを描画する。 */
export interface CanvasNodeExtension {
  nodeType: string;
  component: ComponentType<CanvasNodeExtensionProps>;
}

const dockPanels = new Map<string, DockPanelExtension>();
const canvasNodes = new Map<string, CanvasNodeExtension>();

/** 同じ `panelTypeId` を再登録した場合は後から登録したものに置き換える。 */
export function registerDockPanelExtension(extension: DockPanelExtension): void {
  dockPanels.set(extension.panelTypeId, extension);
}

export function getDockPanelExtension(panelTypeId: string): DockPanelExtension | undefined {
  return dockPanels.get(panelTypeId);
}

export function listDockPanelExtensions(): DockPanelExtension[] {
  return [...dockPanels.values()];
}

export function unregisterDockPanelExtension(panelTypeId: string): void {
  dockPanels.delete(panelTypeId);
}

/** 同じ `nodeType` を再登録した場合は後から登録したものに置き換える。 */
export function registerCanvasNodeExtension(extension: CanvasNodeExtension): void {
  canvasNodes.set(extension.nodeType, extension);
}

export function getCanvasNodeExtension(nodeType: string): CanvasNodeExtension | undefined {
  return canvasNodes.get(nodeType);
}

export function listCanvasNodeExtensions(): CanvasNodeExtension[] {
  return [...canvasNodes.values()];
}

export function unregisterCanvasNodeExtension(nodeType: string): void {
  canvasNodes.delete(nodeType);
}

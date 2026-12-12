// フォーク境界 #4: AcmeForge 追加 UI パネル・カスタム Canvas ノードの登録点。
// Dock と Canvas の遅延チャンクから読み込まれるため、初期バンドルには含まれない。
import { AcmeCustomNode, AcmeOpsPanel } from "./acmeExtensions";
import { registerCanvasNodeExtension, registerDockPanelExtension } from "./registry";

registerDockPanelExtension({
  panelTypeId: "ext:acme-panel",
  title: "Acme Ops Panel",
  component: AcmeOpsPanel,
});

registerCanvasNodeExtension({
  nodeType: "ext:acme-node",
  component: AcmeCustomNode,
});

export * from "./registry";

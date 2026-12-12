import type { CanvasNodeExtensionProps, DockPanelExtensionProps } from "./registry";

export function AcmeOpsPanel({ workspaceId, instanceId }: DockPanelExtensionProps) {
  return (
    <section
      data-acme-ops-panel="ext:acme-panel"
      data-workspace-id={workspaceId}
      data-instance-id={instanceId}
    >
      <h3>Acme Ops Panel</h3>
    </section>
  );
}

export function AcmeCustomNode({ node, tone, selected }: CanvasNodeExtensionProps) {
  return (
    <div
      data-acme-custom-node="ext:acme-node"
      data-node-id={node.node_id}
      data-tone={tone}
      data-selected={selected ? "true" : "false"}
    >
      <span>{node.title}</span>
    </div>
  );
}

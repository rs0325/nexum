import type { CanvasPosition, WorkflowEdge, WorkflowNode } from "@nexum/rpc-types";

const COLUMN_GAP = 280;
const ROW_GAP = 200;

/**
 * 位置未保存のノード向けに、エッジの階層深さを行・グラフ内の順序を列とする決定論的な配置を返す。
 * 循環があっても深さはノード数で打ち切る。
 */
export function autoLayout(nodes: WorkflowNode[], edges: WorkflowEdge[]): Record<string, CanvasPosition> {
  const ids = new Set(nodes.map((node) => node.node_id));
  const depth = new Map(nodes.map((node) => [node.node_id, 0]));
  const usable = edges.filter((edge) => ids.has(edge.source_node_id) && ids.has(edge.target_node_id));
  for (let pass = 0; pass < nodes.length; pass++) {
    let changed = false;
    for (const edge of usable) {
      const next = Math.min(depth.get(edge.source_node_id)! + 1, nodes.length);
      if (next > depth.get(edge.target_node_id)!) {
        depth.set(edge.target_node_id, next);
        changed = true;
      }
    }
    if (!changed) break;
  }
  const columns = new Map<number, number>();
  const positions: Record<string, CanvasPosition> = {};
  for (const node of nodes) {
    const row = depth.get(node.node_id)!;
    const column = columns.get(row) ?? 0;
    columns.set(row, column + 1);
    positions[node.node_id] = { x: column * COLUMN_GAP, y: row * ROW_GAP };
  }
  return positions;
}

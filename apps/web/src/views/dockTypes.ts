/** Dock に開くパネルの参照。パネル ID は `kind:id` 形式で一意にする。 */
export type DockPanelRef = { kind: "session"; sessionId: string } | { kind: "pty"; ptyId: string };

/** サイドバーから Dock へのパネル表示要求。`nonce` で同じ参照の再要求を区別する。 */
export interface DockOpenRequest {
  /** 要求先のワークスペース。別ワークスペースの Dock は消費しない。 */
  workspaceId: string;
  ref: DockPanelRef;
  nonce: number;
}

export function dockPanelId(ref: DockPanelRef): string {
  return ref.kind === "session" ? `session:${ref.sessionId}` : `pty:${ref.ptyId}`;
}

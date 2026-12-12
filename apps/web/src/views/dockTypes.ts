/** Dock に開くパネルの参照。パネル ID は `kind:id` 形式で一意にする。 */
export type DockPanelRef =
  | { kind: "session"; sessionId: string }
  | { kind: "pty"; ptyId: string }
  | { kind: "diff"; workspaceId: string; worktreePath?: string }
  | { kind: "extension"; panelTypeId: string; instanceId: string; params?: Record<string, string> }
  | { kind: "lease-monitor"; targetId?: string }
  | { kind: "sftp"; targetId?: string; leaseId?: string }
  | { kind: "db-inspector"; profileId?: string };

/** サイドバーから Dock へのパネル表示要求。`nonce` で同じ参照の再要求を区別する。 */
export interface DockOpenRequest {
  /** 要求先のワークスペース。別ワークスペースの Dock は消費しない。 */
  workspaceId: string;
  ref: DockPanelRef;
  nonce: number;
}

export function dockPanelId(ref: DockPanelRef): string {
  switch (ref.kind) {
    case "session":
      return `session:${ref.sessionId}`;
    case "pty":
      return `pty:${ref.ptyId}`;
    case "diff":
      return `diff:${ref.worktreePath ?? ""}`;
    case "extension":
      return `extension:${ref.panelTypeId}:${ref.instanceId}`;
    case "lease-monitor":
      return `lease-monitor:${ref.targetId ?? ""}`;
    case "sftp":
      return `sftp:${ref.targetId ?? ""}:${ref.leaseId ?? ""}`;
    case "db-inspector":
      return `db-inspector:${ref.profileId ?? ""}`;
  }
}

import type { FileLinkTarget } from "../file-viewer/fileLinkParser";
import type { SettingsGlossaryRequest } from "../settings/SettingsModal";

/** Dock に開くパネルの参照。パネル ID は `kind:id` 形式で一意にする。 */
export type DockPanelRef =
  | { kind: "session"; sessionId: string }
  | { kind: "pty"; ptyId: string }
  | { kind: "diff"; workspaceId: string; worktreePath?: string }
  | { kind: "extension"; panelTypeId: string; instanceId: string; params?: Record<string, string> }
  | { kind: "lease-monitor"; targetId?: string }
  | { kind: "sftp"; targetId?: string; leaseId?: string }
  | { kind: "db-inspector"; profileId?: string };

/** 分割ペインへ置くパネル。`id` は `dockPanelId(ref)` と一致させる。 */
export interface DockPanelDescriptor {
  id: string;
  ref: DockPanelRef;
}

/** 分割ペインがパネルのヘッダへ渡す閉鎖操作。分割はサイドバーの右クリックメニューからだけ行う。 */
export interface PaneActions {
  canClose: boolean;
  onClosePane: () => void;
}

/** パネルを開く位置。`active` はアクティブペインへ置き、`split-*` はアクティブペインを分割して新ペインへ置く。 */
export type DockOpenMode = "active" | "split-right" | "split-down";

/** サイドバーから Dock へのパネル表示要求。`nonce` で同じ参照の再要求を区別する。 */
export interface DockOpenRequest {
  /** 要求先のワークスペース。別ワークスペースの Dock は消費しない。 */
  workspaceId: string;
  ref: DockPanelRef;
  nonce: number;
  /** 省略時は `active`。 */
  mode?: DockOpenMode;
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

export function dockPanelDescriptor(ref: DockPanelRef): DockPanelDescriptor {
  return { id: dockPanelId(ref), ref };
}

/** セッションのファイル・URL 参照の表示先。相対パスは `workspaceRoot` 基準で解決する。 */
export interface SessionLinkScope {
  workspaceId: string;
  sessionId?: string;
  workspaceRoot?: string;
}

/** セッションパネルからアプリシェルのビューア・設定モーダルを開く操作。 */
export interface SessionShellActions {
  openFile: (target: FileLinkTarget, scope: SessionLinkScope) => void;
  openUrl: (url: string) => void;
  openLocalHtml: (target: FileLinkTarget, scope: SessionLinkScope) => void;
  registerGlossaryTerm: (request: SettingsGlossaryRequest) => void;
  /** 設定モーダルのプロバイダータブを開く。未指定ならモデルピッカーに導線を出さない。 */
  openProviderSettings?: () => void;
}

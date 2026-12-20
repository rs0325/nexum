import type {
  PtyCreateParams,
  PtyInfo,
  SessionSummary,
  WorkflowRunDetail,
  WorkspaceRecord,
  WorktreeCreateParams,
  WorktreeInfo,
} from "@nexum/rpc-types";
import type { SessionTimeline } from "../core-store";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import type { DockPanelRef } from "../views/dockTypes";

/** 右ペインに表示するターミナル。`exited` は `pty_exited` 受信後またはプロセス非生存時に `true`。 */
export interface RightPaneTerminal {
  info: PtyInfo;
  exited: boolean;
}

/**
 * 右ペイン等から新規セッション作成 UI を開く要求。`workspaceId` の `null` は「ワークスペースなし（Scratch）」、
 * `undefined` は未選択を表す。`worktreePath` と `title` は作成フォームの初期値。
 * `targetPeerId` 指定時はその接続先 PC 上に作成する。
 */
export interface NewSessionRequest {
  workspaceId?: string | null;
  worktreePath?: string;
  title?: string;
  targetPeerId?: string;
}

/**
 * 右ペインからの操作。状態の正本（CoreStore）を親が保持するため、変更系はすべて親経由で実行する。
 * Promise の reject はそれぞれのセクションにエラーとして表示する。
 */
export interface RightPaneActions {
  openPanel: (workspaceId: string, ref: DockPanelRef) => void;
  requestNewSession: (request: NewSessionRequest) => void;
  createWorktree: (params: WorktreeCreateParams) => Promise<unknown>;
  removeWorktree: (workspaceId: string, worktreePath: string) => Promise<unknown>;
  createTerminal: (params: PtyCreateParams) => Promise<PtyInfo>;
  killTerminal: (ptyId: string) => Promise<unknown>;
  /** `forceKill` は生存中のターミナルを停止してから削除する場合に `true`。 */
  deleteTerminal: (ptyId: string, forceKill: boolean) => Promise<unknown>;
  stopSession: (sessionId: string) => Promise<unknown>;
  cancelWorkflow: (workflowRunId: string) => Promise<unknown>;
}

/**
 * `RightInspectorPane` の入力。一覧系は選択中ワークスペースに絞り込み済みの値を渡す。
 * `rpc` は読み取り専用の `github.summary` / `usage.summary` 取得にだけ使う。
 */
export interface RightInspectorPaneProps {
  workspace: WorkspaceRecord | null;
  activeSessionId?: string | null;
  /** アクティブセッションの会話。タスク進捗とツール由来サブエージェントの抽出に使う。 */
  activeTimeline?: SessionTimeline;
  worktrees: WorktreeInfo[];
  terminals: RightPaneTerminal[];
  sessions: SessionSummary[];
  workflowRuns: WorkflowRunDetail[];
  rpc: RpcCaller;
  actions: RightPaneActions;
  onClose: () => void;
  /** 接続先 PC のセッションならその PC 名。ローカル専用のターミナル操作を出さない。 */
  peerName?: string | null;
}

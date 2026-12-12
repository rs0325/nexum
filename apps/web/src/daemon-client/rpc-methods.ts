import type {
  AttentionDismissParams,
  AttentionDismissResult,
  AttentionListParams,
  AttentionListResult,
  AttentionResolveParams,
  AttentionResolveResult,
  CanvasGetGraphParams,
  CanvasGetGraphResult,
  CanvasSaveLayoutParams,
  CanvasSaveLayoutResult,
  DriverListResult,
  PtyCreateParams,
  PtyInfo,
  PtyKillParams,
  PtyKillResult,
  PtyListParams,
  PtyListResult,
  PtyResizeParams,
  PtyResizeResult,
  SessionCancelTurnParams,
  SessionCancelTurnResult,
  SessionCreateParams,
  SessionEventsParams,
  SessionEventsResult,
  SessionListParams,
  SessionListResult,
  SessionSearchParams,
  SessionSearchResult,
  SessionSendTurnParams,
  SessionSendTurnResult,
  SessionStopParams,
  SessionStopResult,
  SessionSummary,
  SystemInfoResult,
  WorkspaceCreateParams,
  WorkspaceDeleteParams,
  WorkspaceDeleteResult,
  WorkspaceListResult,
  WorkspaceRecord,
  WorkspaceUpdateLayoutParams,
  WorkspaceUpdateLayoutResult,
  WorktreeCreateParams,
  WorktreeDiffParams,
  WorktreeDiffResult,
  WorktreeInfo,
  WorktreeListParams,
  WorktreeListResult,
  WorktreeRemoveParams,
  WorktreeRemoveResult,
} from "@nexum/rpc-types";

/** `nexumd` の JSON-RPC メソッド名と `[params, result]` の対応表。`params` が `undefined` のメソッドは引数なしで呼ぶ。 */
export interface RpcMethods {
  "system.info": [undefined, SystemInfoResult];
  "workspace.list": [undefined, WorkspaceListResult];
  "workspace.create": [WorkspaceCreateParams, WorkspaceRecord];
  "workspace.delete": [WorkspaceDeleteParams, WorkspaceDeleteResult];
  "workspace.update_layout": [WorkspaceUpdateLayoutParams, WorkspaceUpdateLayoutResult];
  "worktree.list": [WorktreeListParams, WorktreeListResult];
  "worktree.create": [WorktreeCreateParams, WorktreeInfo];
  "worktree.remove": [WorktreeRemoveParams, WorktreeRemoveResult];
  "worktree.diff": [WorktreeDiffParams, WorktreeDiffResult];
  "driver.list": [undefined, DriverListResult];
  "session.list": [SessionListParams, SessionListResult];
  "session.create": [SessionCreateParams, SessionSummary];
  "session.send_turn": [SessionSendTurnParams, SessionSendTurnResult];
  "session.cancel_turn": [SessionCancelTurnParams, SessionCancelTurnResult];
  "session.stop": [SessionStopParams, SessionStopResult];
  "session.events": [SessionEventsParams, SessionEventsResult];
  "session.search": [SessionSearchParams, SessionSearchResult];
  "pty.create": [PtyCreateParams, PtyInfo];
  "pty.list": [PtyListParams, PtyListResult];
  "pty.resize": [PtyResizeParams, PtyResizeResult];
  "pty.kill": [PtyKillParams, PtyKillResult];
  "attention.list": [AttentionListParams, AttentionListResult];
  "attention.resolve": [AttentionResolveParams, AttentionResolveResult];
  "attention.dismiss": [AttentionDismissParams, AttentionDismissResult];
  "canvas.get_graph": [CanvasGetGraphParams, CanvasGetGraphResult];
  "canvas.save_layout": [CanvasSaveLayoutParams, CanvasSaveLayoutResult];
}

export type RpcMethod = keyof RpcMethods;
export type RpcParams<M extends RpcMethod> = RpcMethods[M][0];
export type RpcResult<M extends RpcMethod> = RpcMethods[M][1];

/** 型付き RPC 呼び出し関数。引数なしメソッドは `params` を省略できる。 */
export type RpcCaller = <M extends RpcMethod>(
  method: M,
  ...params: RpcParams<M> extends undefined ? [] : [RpcParams<M>]
) => Promise<RpcResult<M>>;

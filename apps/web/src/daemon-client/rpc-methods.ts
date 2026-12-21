import type {
  AttentionCreateTaskParams,
  AttentionCreateTaskResult,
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
  CloudPresetListResult,
  DbClassifySqlParams,
  DbInspectSchemaParams,
  DbProfileCreateParams,
  DbProfileDeleteParams,
  DbProfileDeleteResult,
  DbProfileListParams,
  DbProfileListResult,
  DbProfileRecord,
  DbQueryOutcome,
  DbQueryParams,
  DbSchemaSnapshot,
  FsBrowseLocalParams,
  FsBrowseLocalResult,
  FsListDirParams,
  FsListDirResult,
  FsPreviewImageParams,
  FsPreviewImageResult,
  FsReadFileParams,
  FsReadFileResult,
  GithubSummaryParams,
  GithubSummaryResult,
  GlossaryImportScopeParams,
  GlossaryImportScopeResult,
  LeaseAcquireParams,
  LeaseAcquireResult,
  LeaseHeartbeatParams,
  LeaseListParams,
  LeaseListResult,
  LeaseQueueParams,
  LeaseQueueSnapshot,
  LeaseRecord,
  LeaseReleaseParams,
  LeaseRevokeParams,
  LeaseRevokeResult,
  RemoteAuditListParams,
  RemoteAuditListResult,
  RemoteExecParams,
  RemoteExecResult,
  RemotePresetListParams,
  RemoteTargetCreateParams,
  RemoteTargetDeleteParams,
  RemoteTargetDeleteResult,
  RemoteTargetListParams,
  RemoteTargetListResult,
  RemoteTargetRecord,
  RemoteTargetTestParams,
  RemoteTargetTestResult,
  RemoteTargetUpdateParams,
  SftpEntry,
  SftpListDirParams,
  SftpListDirResult,
  SftpMkdirParams,
  SftpMutationResult,
  SftpReadFileParams,
  SftpReadFileResult,
  SftpRemoveParams,
  SftpRenameParams,
  SftpStatParams,
  SftpWriteFileParams,
  SftpWriteFileResult,
  SqlClassification,
  GlossaryDeleteParams,
  GlossaryDeleteResult,
  GlossaryExplainParams,
  GlossaryExplainResult,
  GlossaryListParams,
  GlossaryListResult,
  GlossarySettings,
  GlossarySettingsUpdateParams,
  GlossaryUpsertParams,
  GlossaryUpsertResult,
  HarnessDeleteParams,
  HarnessDeleteResult,
  HarnessGetParams,
  HarnessGetResult,
  HarnessInspectPromptParams,
  HarnessInspectPromptResult,
  HarnessListParams,
  HarnessListResult,
  HarnessSaveParams,
  HarnessSaveResult,
  PtyCreateParams,
  PtyDeleteParams,
  PtyDeleteResult,
  PtyInfo,
  PtyKillParams,
  PtyKillResult,
  PtyListParams,
  PtyListResult,
  PtyResizeParams,
  PtyResizeResult,
  ProjectCreateParams,
  ProjectDeleteParams,
  ProjectDeleteResult,
  ProjectListResult,
  ProjectRecord,
  ProjectReorderParams,
  ProjectReorderResult,
  ProjectUpdateParams,
  ProviderCliUpdateParams,
  ProviderCliUpdateResult,
  ProviderConnectionsListResult,
  ProviderConnectionsRefreshParams,
  ProviderConnectionTestParams,
  ProviderConnectionTestResult,
  ProviderConnectionUpdateParams,
  ProviderConnectionView,
  SessionCancelTurnParams,
  SessionCancelTurnResult,
  SessionCompactionsParams,
  SessionCompactionsResult,
  SessionCompactParams,
  SessionCompactResult,
  SessionCreateParams,
  SessionDeleteParams,
  SessionDeleteResult,
  SessionEventsParams,
  SessionEventsResult,
  SessionListParams,
  SessionListResult,
  SessionReorderParams,
  SessionReorderResult,
  SessionRestartParams,
  SessionRestartResult,
  SessionSearchParams,
  SessionSearchResult,
  SessionSendTurnParams,
  SessionSendTurnResult,
  SessionSetCompletedParams,
  SessionSetCompletedResult,
  SessionStageAttachmentParams,
  SessionSteerParams,
  SessionSteerResult,
  SessionStopParams,
  SessionStopResult,
  SessionSummary,
  SessionUpdateParams,
  StagedAttachment,
  UsageSummaryParams,
  UsageSummaryResult,
  SecretDeleteProviderKeyParams,
  SecretDeleteProviderKeyResult,
  SecretListProviderKeysParams,
  SecretListProviderKeysResult,
  SecretSetProviderKeyParams,
  SecretSetProviderKeyResult,
  SystemInfoResult,
  SystemProcessTerminateParams,
  SystemProcessTerminateResult,
  SystemResourcesSnapshotParams,
  SystemResourcesSnapshotResult,
  SystemShutdownParams,
  SystemShutdownResult,
  WorkflowCancelParams,
  WorkflowCancelResult,
  WorkflowListParams,
  WorkflowListResult,
  WorkflowRunParams,
  WorkflowRunResult,
  WorkflowStatusParams,
  WorkflowStatusResult,
  WorkspaceCreateParams,
  WorkspaceDeleteParams,
  WorkspaceDeleteResult,
  WorkspaceListResult,
  WorkspaceListSkillsParams,
  WorkspaceListSkillsResult,
  WorkspaceRebindParams,
  WorkspaceRecord,
  WorkspaceReorderParams,
  WorkspaceReorderResult,
  WorkspaceSearchFilesParams,
  WorkspaceSearchFilesResult,
  WorkspaceUpdateLayoutParams,
  WorkspaceUpdateLayoutResult,
  WorkspaceUpdateParams,
  WorktreeCreateParams,
  WorktreeDiffParams,
  WorktreeDiffResult,
  WorktreeInfo,
  WorktreeListParams,
  WorktreeListResult,
  WorktreeRemoveParams,
  WorktreeRemoveResult,
  ImportDiscoverParams,
  ImportDiscoverResult,
  ImportExecuteParams,
  ImportExecuteResult,
  ImportPreviewParams,
  ImportPreviewResult,
  PushSubscribeParams,
  PushSubscriptionListResult,
  PushSubscriptionRecord,
  PushTestParams,
  PushTestResult,
  PushUnsubscribeParams,
  PushUnsubscribeResult,
  PushVapidPublicKeyResult,
  PushWebhookDeleteParams,
  PushWebhookDeleteResult,
  PushWebhookListResult,
  PushWebhookRecord,
  PushWebhookUpsertParams,
  RemoteAccessStatusResult,
  RemoteDeviceListResult,
  RemoteDeviceRevokeParams,
  RemoteDeviceRevokeResult,
  RemotePairingStartParams,
  RemotePairingStartResult,
  SessionForkParams,
  PeerGroupCreateInviteParams,
  PeerGroupCreateInviteResult,
  PeerGroupCreateParams,
  PeerGroupJoinParams,
  PeerGroupLeaveResult,
  PeerGroupRevokeMemberParams,
  PeerGroupStatusResult,
  PeerGroupUpdateSettingsParams,
} from "@nexum/rpc-types";

/** `nexumd` の JSON-RPC メソッド名と `[params, result]` の対応表。`params` が `undefined` のメソッドは引数なしで呼ぶ。 */
export interface RpcMethods {
  "system.info": [undefined, SystemInfoResult];
  "system.shutdown": [SystemShutdownParams | undefined, SystemShutdownResult];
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
  "session.steer": [SessionSteerParams, SessionSteerResult];
  "session.cancel_turn": [SessionCancelTurnParams, SessionCancelTurnResult];
  "session.stop": [SessionStopParams, SessionStopResult];
  "session.restart": [SessionRestartParams, SessionRestartResult];
  "session.events": [SessionEventsParams, SessionEventsResult];
  "session.search": [SessionSearchParams, SessionSearchResult];
  "pty.create": [PtyCreateParams, PtyInfo];
  "pty.list": [PtyListParams, PtyListResult];
  "pty.resize": [PtyResizeParams, PtyResizeResult];
  "pty.kill": [PtyKillParams, PtyKillResult];
  "attention.list": [AttentionListParams, AttentionListResult];
  "attention.resolve": [AttentionResolveParams, AttentionResolveResult];
  "attention.dismiss": [AttentionDismissParams, AttentionDismissResult];
  "attention.create_task": [AttentionCreateTaskParams, AttentionCreateTaskResult];
  "canvas.get_graph": [CanvasGetGraphParams, CanvasGetGraphResult];
  "canvas.save_layout": [CanvasSaveLayoutParams, CanvasSaveLayoutResult];
  "harness.list": [HarnessListParams, HarnessListResult];
  "harness.get": [HarnessGetParams, HarnessGetResult];
  "harness.save": [HarnessSaveParams, HarnessSaveResult];
  "harness.delete": [HarnessDeleteParams, HarnessDeleteResult];
  "harness.inspect_prompt": [HarnessInspectPromptParams, HarnessInspectPromptResult];
  "secret.set_provider_key": [SecretSetProviderKeyParams, SecretSetProviderKeyResult];
  "secret.list_provider_keys": [SecretListProviderKeysParams, SecretListProviderKeysResult];
  "secret.delete_provider_key": [SecretDeleteProviderKeyParams, SecretDeleteProviderKeyResult];
  "workflow.run": [WorkflowRunParams, WorkflowRunResult];
  "workflow.status": [WorkflowStatusParams, WorkflowStatusResult];
  "workflow.list": [WorkflowListParams, WorkflowListResult];
  "workflow.cancel": [WorkflowCancelParams, WorkflowCancelResult];
  "session.compact": [SessionCompactParams, SessionCompactResult];
  "session.compactions": [SessionCompactionsParams, SessionCompactionsResult];
  "remote.preset.list": [RemotePresetListParams, CloudPresetListResult];
  "remote.target.list": [RemoteTargetListParams, RemoteTargetListResult];
  "remote.target.create": [RemoteTargetCreateParams, RemoteTargetRecord];
  "remote.target.update": [RemoteTargetUpdateParams, RemoteTargetRecord];
  "remote.target.delete": [RemoteTargetDeleteParams, RemoteTargetDeleteResult];
  "remote.target.test": [RemoteTargetTestParams, RemoteTargetTestResult];
  "remote.exec": [RemoteExecParams, RemoteExecResult];
  "remote.audit.list": [RemoteAuditListParams, RemoteAuditListResult];
  "lease.acquire": [LeaseAcquireParams, LeaseAcquireResult];
  "lease.heartbeat": [LeaseHeartbeatParams, LeaseRecord];
  "lease.release": [LeaseReleaseParams, LeaseRecord];
  "lease.revoke": [LeaseRevokeParams, LeaseRevokeResult];
  "lease.list": [LeaseListParams, LeaseListResult];
  "lease.queue": [LeaseQueueParams, LeaseQueueSnapshot];
  "sftp.list_dir": [SftpListDirParams, SftpListDirResult];
  "sftp.stat": [SftpStatParams, SftpEntry];
  "sftp.read_file": [SftpReadFileParams, SftpReadFileResult];
  "sftp.write_file": [SftpWriteFileParams, SftpWriteFileResult];
  "sftp.mkdir": [SftpMkdirParams, SftpMutationResult];
  "sftp.remove": [SftpRemoveParams, SftpMutationResult];
  "sftp.rename": [SftpRenameParams, SftpMutationResult];
  "db.profile.list": [DbProfileListParams, DbProfileListResult];
  "db.profile.create": [DbProfileCreateParams, DbProfileRecord];
  "db.profile.delete": [DbProfileDeleteParams, DbProfileDeleteResult];
  "db.inspect_schema": [DbInspectSchemaParams, DbSchemaSnapshot];
  "db.classify_sql": [DbClassifySqlParams, SqlClassification];
  "db.query": [DbQueryParams, DbQueryOutcome];
  "remote_access.status": [undefined, RemoteAccessStatusResult];
  "remote_access.pairing.start": [RemotePairingStartParams, RemotePairingStartResult];
  "remote_access.device.list": [undefined, RemoteDeviceListResult];
  "remote_access.device.revoke": [RemoteDeviceRevokeParams, RemoteDeviceRevokeResult];
  "push.vapid.public_key": [undefined, PushVapidPublicKeyResult];
  "push.subscribe": [PushSubscribeParams, PushSubscriptionRecord];
  "push.unsubscribe": [PushUnsubscribeParams, PushUnsubscribeResult];
  "push.subscription.list": [undefined, PushSubscriptionListResult];
  "push.test": [PushTestParams, PushTestResult];
  "push.webhook.list": [undefined, PushWebhookListResult];
  "push.webhook.upsert": [PushWebhookUpsertParams, PushWebhookRecord];
  "push.webhook.delete": [PushWebhookDeleteParams, PushWebhookDeleteResult];
  "import.discover": [ImportDiscoverParams, ImportDiscoverResult];
  "import.preview": [ImportPreviewParams, ImportPreviewResult];
  "import.execute": [ImportExecuteParams, ImportExecuteResult];
  "session.fork": [SessionForkParams, SessionSummary];
  "system.resources.snapshot": [SystemResourcesSnapshotParams, SystemResourcesSnapshotResult];
  "system.process.terminate": [SystemProcessTerminateParams, SystemProcessTerminateResult];
  "glossary.list": [GlossaryListParams, GlossaryListResult];
  "glossary.upsert": [GlossaryUpsertParams, GlossaryUpsertResult];
  "glossary.delete": [GlossaryDeleteParams, GlossaryDeleteResult];
  "glossary.settings.get": [undefined, GlossarySettings];
  "glossary.settings.update": [GlossarySettingsUpdateParams, GlossarySettings];
  "glossary.explain": [GlossaryExplainParams, GlossaryExplainResult];
  "glossary.import_scope": [GlossaryImportScopeParams, GlossaryImportScopeResult];
  "fs.browse_local": [FsBrowseLocalParams, FsBrowseLocalResult];
  "fs.preview_image": [FsPreviewImageParams, FsPreviewImageResult];
  "fs.read_file": [FsReadFileParams, FsReadFileResult];
  "fs.list_dir": [FsListDirParams, FsListDirResult];
  "project.list": [undefined, ProjectListResult];
  "project.create": [ProjectCreateParams, ProjectRecord];
  "project.update": [ProjectUpdateParams, ProjectRecord];
  "project.delete": [ProjectDeleteParams, ProjectDeleteResult];
  "project.reorder": [ProjectReorderParams, ProjectReorderResult];
  "workspace.update": [WorkspaceUpdateParams, WorkspaceRecord];
  "workspace.rebind": [WorkspaceRebindParams, WorkspaceRecord];
  "workspace.reorder": [WorkspaceReorderParams, WorkspaceReorderResult];
  "workspace.search_files": [WorkspaceSearchFilesParams, WorkspaceSearchFilesResult];
  "workspace.list_skills": [WorkspaceListSkillsParams, WorkspaceListSkillsResult];
  "session.update": [SessionUpdateParams, SessionSummary];
  "session.delete": [SessionDeleteParams, SessionDeleteResult];
  "session.set_completed": [SessionSetCompletedParams, SessionSetCompletedResult];
  "session.reorder": [SessionReorderParams, SessionReorderResult];
  "session.stage_attachment": [SessionStageAttachmentParams, StagedAttachment];
  "pty.delete": [PtyDeleteParams, PtyDeleteResult];
  "github.summary": [GithubSummaryParams, GithubSummaryResult];
  "usage.summary": [UsageSummaryParams, UsageSummaryResult];
  "peer_group.status": [undefined, PeerGroupStatusResult];
  "peer_group.create": [PeerGroupCreateParams, PeerGroupStatusResult];
  "peer_group.update_settings": [PeerGroupUpdateSettingsParams, PeerGroupStatusResult];
  "peer_group.create_invite": [PeerGroupCreateInviteParams | undefined, PeerGroupCreateInviteResult];
  "peer_group.join": [PeerGroupJoinParams, PeerGroupStatusResult];
  "peer_group.leave": [undefined, PeerGroupLeaveResult];
  "peer_group.revoke_member": [PeerGroupRevokeMemberParams, PeerGroupStatusResult];
  "peer_group.reconnect": [undefined, PeerGroupStatusResult];
  "provider.connections.list": [undefined, ProviderConnectionsListResult];
  "provider.connections.refresh": [ProviderConnectionsRefreshParams | undefined, ProviderConnectionsListResult];
  "provider.connections.update": [ProviderConnectionUpdateParams, ProviderConnectionView];
  "provider.connections.test": [ProviderConnectionTestParams, ProviderConnectionTestResult];
  "provider.connections.update_cli": [ProviderCliUpdateParams, ProviderCliUpdateResult];
}

export type RpcMethod = keyof RpcMethods;
export type RpcParams<M extends RpcMethod> = RpcMethods[M][0];
export type RpcResult<M extends RpcMethod> = RpcMethods[M][1];

/** 型付き RPC 呼び出し関数。引数なしメソッドは `params` を省略できる。 */
export type RpcCaller = <M extends RpcMethod>(
  method: M,
  ...params: RpcParams<M> extends undefined
    ? []
    : undefined extends RpcParams<M>
      ? [params?: Exclude<RpcParams<M>, undefined>]
      : [RpcParams<M>]
) => Promise<RpcResult<M>>;

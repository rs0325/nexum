import Foundation

public struct JsonRpcError: Codable, Sendable, Equatable {
    public let code: String
    public let message: String
    public let data: PeerJSON?

    public init(code: String, message: String, data: PeerJSON? = nil) {
        self.code = code
        self.message = message
        self.data = data
    }
}

public struct WorkspaceSearchFilesResult: Codable, Sendable {
    public struct File: Codable, Sendable {
        public let relativePath: String
        public let isDir: Bool
        enum CodingKeys: String, CodingKey { case relativePath = "relative_path", isDir = "is_dir" }
    }
    public let files: [File]
    public let truncated: Bool
}

public struct WorkspaceListSkillsResult: Codable, Sendable {
    public struct Skill: Codable, Sendable {
        public let name: String
        public let description: String
        public let source: String
        public let path: String?
    }
    public let skills: [Skill]
}

public struct WorktreeInfo: Codable, Sendable {
    public let path: String
    public let branch: String?
    public let headCommit: String?
    public let isMain: Bool
    public let isBare: Bool
    public let isDetached: Bool
    enum CodingKeys: String, CodingKey {
        case path, branch, headCommit = "head_commit", isMain = "is_main", isBare = "is_bare", isDetached = "is_detached"
    }
}

public struct WorktreeListResult: Codable, Sendable { public let worktrees: [WorktreeInfo] }
public struct WorktreeRemoveResult: Codable, Sendable { public let removed: Bool }

public enum PromptAttachmentKind: String, Codable, Sendable {
    case image, textFile = "text_file", binaryFile = "binary_file", directory
}

public enum PromptAttachmentInput: Codable, Sendable {
    case staged(attachmentID: String)
    case hostPath(path: String, kind: PromptAttachmentKind)

    enum CodingKeys: String, CodingKey { case source, attachmentID = "attachment_id", path, kind }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .source) {
        case "staged": self = .staged(attachmentID: try c.decode(String.self, forKey: .attachmentID))
        case "host_path": self = .hostPath(path: try c.decode(String.self, forKey: .path), kind: try c.decode(PromptAttachmentKind.self, forKey: .kind))
        default: throw DecodingError.dataCorruptedError(forKey: .source, in: c, debugDescription: "添付元が不正です")
        }
    }
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .staged(let id): try c.encode("staged", forKey: .source); try c.encode(id, forKey: .attachmentID)
        case .hostPath(let path, let kind):
            try c.encode("host_path", forKey: .source); try c.encode(path, forKey: .path); try c.encode(kind, forKey: .kind)
        }
    }
}

public struct SessionSendTurnResult: Codable, Sendable {
    public let turnID: String
    public let acceptedSeqID: UInt64
    enum CodingKeys: String, CodingKey { case turnID = "turn_id", acceptedSeqID = "accepted_seq_id" }
}
public enum SessionSteerDelivery: String, Codable, Sendable { case steered, startedNewTurn = "started_new_turn" }
public struct SessionSteerResult: Codable, Sendable {
    public let turnID: String
    public let acceptedSeqID: UInt64
    public let delivery: SessionSteerDelivery
    enum CodingKeys: String, CodingKey { case turnID = "turn_id", acceptedSeqID = "accepted_seq_id", delivery }
}
public struct SessionCancelTurnResult: Codable, Sendable { public let cancelled: Bool }
public struct SessionStopResult: Codable, Sendable { public let stopped: Bool }
public struct SessionRestartResult: Codable, Sendable {
    public let session: ViewerSessionSummary
    public let restartedRuntime: Bool
    enum CodingKeys: String, CodingKey { case session, restartedRuntime = "restarted_runtime" }
}
public struct SessionSearchResult: Codable, Sendable {
    public struct Hit: Codable, Sendable {
        public let sessionID: String
        public let workspaceID: String
        public let sessionTitle: String
        public let turnID: String
        public let role: String
        public let snippet: String
        public let seqID: UInt64
        public let createdAtMs: UInt64
        enum CodingKeys: String, CodingKey {
            case sessionID = "session_id", workspaceID = "workspace_id", sessionTitle = "session_title", turnID = "turn_id"
            case role, snippet, seqID = "seq_id", createdAtMs = "created_at_ms"
        }
    }
    public let hits: [Hit]
}
public struct SessionDeleteResult: Codable, Sendable { public let deleted: Bool }
public struct SessionSetCompletedResult: Codable, Sendable { public let session: ViewerSessionSummary }
public enum PermissionMode: String, Codable, Sendable {
    case approvalRequired = "approval_required", autoEdit = "auto_edit", auto, fullAccess = "full_access", plan
}
public struct SessionCreateParams: Codable, Sendable {
    public var workspaceID: String?
    public var driverID: String
    public var title: String?
    public var workingDir: String?
    public var worktreePath: String?
    public var resumeExternalID: String?
    public var forkSession: Bool?
    public var modelOverride: String?
    public var reasoningEffort: String?
    public var permissionMode: PermissionMode?
    public var projectID: String?
    public var parentSessionID: String?
    public var harnessName: String?
    public var harnessRole: String?
    public var workflowRunID: String?
    public var workflowStageID: String?
    public init(driverID: String) { self.driverID = driverID }
    enum CodingKeys: String, CodingKey {
        case workspaceID = "workspace_id", driverID = "driver_id", title, workingDir = "working_dir", worktreePath = "worktree_path"
        case resumeExternalID = "resume_external_id", forkSession = "fork_session", modelOverride = "model_override"
        case reasoningEffort = "reasoning_effort", permissionMode = "permission_mode", projectID = "project_id"
        case parentSessionID = "parent_session_id", harnessName = "harness_name", harnessRole = "harness_role"
        case workflowRunID = "workflow_run_id", workflowStageID = "workflow_stage_id"
    }
}
public struct SessionEventsParams: Codable, Sendable {
    public var sessionID: String
    public var afterSeqID: UInt64?
    public var beforeSeqID: UInt64?
    public var tailItems: UInt32?
    public var limit: UInt32?
    public init(sessionID: String, afterSeqID: UInt64? = nil, beforeSeqID: UInt64? = nil,
                tailItems: UInt32? = nil, limit: UInt32? = nil) {
        self.sessionID = sessionID
        self.afterSeqID = afterSeqID
        self.beforeSeqID = beforeSeqID
        self.tailItems = tailItems
        self.limit = limit
    }
    enum CodingKeys: String, CodingKey {
        case sessionID = "session_id", afterSeqID = "after_seq_id", beforeSeqID = "before_seq_id", tailItems = "tail_items", limit
    }
}
public struct SessionUpdateParams: Codable, Sendable {
    public var sessionID: String
    public var title: String?
    public var updateProject = false
    public var projectID: String?
    public var updateModel = false
    public var modelOverride: String?
    public var updateReasoningEffort = false
    public var reasoningEffort: String?
    public var updatePermissionMode: Bool?
    public var permissionMode: PermissionMode?
    public var clearWorktreePath: Bool?
    public var driverID: String?
    public init(sessionID: String) { self.sessionID = sessionID }
    enum CodingKeys: String, CodingKey {
        case sessionID = "session_id", title, updateProject = "update_project", projectID = "project_id"
        case updateModel = "update_model", modelOverride = "model_override", updateReasoningEffort = "update_reasoning_effort"
        case reasoningEffort = "reasoning_effort", updatePermissionMode = "update_permission_mode", permissionMode = "permission_mode"
        case clearWorktreePath = "clear_worktree_path", driverID = "driver_id"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        sessionID = try c.decode(String.self, forKey: .sessionID)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        updateProject = try c.decodeIfPresent(Bool.self, forKey: .updateProject) ?? false
        projectID = try c.decodeIfPresent(String.self, forKey: .projectID)
        updateModel = try c.decodeIfPresent(Bool.self, forKey: .updateModel) ?? false
        modelOverride = try c.decodeIfPresent(String.self, forKey: .modelOverride)
        updateReasoningEffort = try c.decodeIfPresent(Bool.self, forKey: .updateReasoningEffort) ?? false
        reasoningEffort = try c.decodeIfPresent(String.self, forKey: .reasoningEffort)
        updatePermissionMode = try c.decodeIfPresent(Bool.self, forKey: .updatePermissionMode)
        permissionMode = try c.decodeIfPresent(PermissionMode.self, forKey: .permissionMode)
        clearWorktreePath = try c.decodeIfPresent(Bool.self, forKey: .clearWorktreePath)
        driverID = try c.decodeIfPresent(String.self, forKey: .driverID)
    }
}
public struct StagedAttachment: Codable, Sendable {
    public let attachmentID: String
    public let kind: PromptAttachmentKind
    public let displayName: String
    public let stagedPath: String
    public let mimeType: String?
    public let byteLength: UInt64
    enum CodingKeys: String, CodingKey {
        case attachmentID = "attachment_id", kind, displayName = "display_name", stagedPath = "staged_path"
        case mimeType = "mime_type", byteLength = "byte_length"
    }
}

public enum AttentionKind: String, Codable, Sendable {
    case toolApproval = "tool_approval", clarificationQuestion = "clarification_question", leaseConflict = "lease_conflict"
    case secretInput = "secret_input", stageOrBudgetGate = "stage_or_budget_gate", agentTask = "agent_task"
}
public enum AttentionStatus: String, Codable, Sendable { case pending, resolved, dismissed, expired }
public enum AttentionOptionTone: String, Codable, Sendable { case approveOnce = "approve_once", approveAlways = "approve_always", deny, neutral }
public struct AttentionOption: Codable, Sendable {
    public let optionID: String
    public let label: String
    public let description: String?
    public let tone: AttentionOptionTone
    enum CodingKeys: String, CodingKey { case optionID = "option_id", label, description, tone }
}
public struct AttentionItem: Codable, Sendable {
    public let attentionID: String
    public let workspaceID: String
    public let sessionID: String
    public let turnID: String?
    public let kind: AttentionKind
    public let status: AttentionStatus
    public let title: String
    public let description: String?
    public let payloadJSON: String?
    public let options: [AttentionOption]
    public let blockedDownstreamCount: UInt32
    public let resolutionSummary: String?
    public let createdAtMs: UInt64
    public let resolvedAtMs: UInt64?
    enum CodingKeys: String, CodingKey {
        case attentionID = "attention_id", workspaceID = "workspace_id", sessionID = "session_id", turnID = "turn_id"
        case kind, status, title, description, payloadJSON = "payload_json", options
        case blockedDownstreamCount = "blocked_downstream_count", resolutionSummary = "resolution_summary"
        case createdAtMs = "created_at_ms", resolvedAtMs = "resolved_at_ms"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        attentionID = try c.decode(String.self, forKey: .attentionID)
        workspaceID = try c.decode(String.self, forKey: .workspaceID)
        sessionID = try c.decode(String.self, forKey: .sessionID)
        turnID = try c.decodeIfPresent(String.self, forKey: .turnID)
        kind = try c.decode(AttentionKind.self, forKey: .kind)
        status = try c.decode(AttentionStatus.self, forKey: .status)
        title = try c.decode(String.self, forKey: .title)
        description = try c.decodeIfPresent(String.self, forKey: .description)
        payloadJSON = try c.decodeIfPresent(String.self, forKey: .payloadJSON)
        options = try c.decodeIfPresent([AttentionOption].self, forKey: .options) ?? []
        blockedDownstreamCount = try c.decode(UInt32.self, forKey: .blockedDownstreamCount)
        resolutionSummary = try c.decodeIfPresent(String.self, forKey: .resolutionSummary)
        createdAtMs = try c.decode(UInt64.self, forKey: .createdAtMs)
        resolvedAtMs = try c.decodeIfPresent(UInt64.self, forKey: .resolvedAtMs)
    }
}
public struct AttentionListResult: Codable, Sendable { public let items: [AttentionItem] }
public struct AttentionResult: Codable, Sendable { public let item: AttentionItem }
public enum DriverAuthLayer: String, Codable, Sendable { case planCli = "plan_cli", apiKeyOrIam = "api_key_or_iam", mock }
public struct DriverCapabilities: Codable, Sendable {
    public let supportsStreaming: Bool
    public let supportsNativeResume: Bool
    public let supportsForkSession: Bool
    public let supportsCancel: Bool
    public let supportsRemoteTarget: Bool
    public let supportsMidTurnSteer: Bool
    public let authLayer: DriverAuthLayer
    enum CodingKeys: String, CodingKey {
        case supportsStreaming = "supports_streaming", supportsNativeResume = "supports_native_resume"
        case supportsForkSession = "supports_fork_session", supportsCancel = "supports_cancel"
        case supportsRemoteTarget = "supports_remote_target", supportsMidTurnSteer = "supports_mid_turn_steer", authLayer = "auth_layer"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        supportsStreaming = try c.decode(Bool.self, forKey: .supportsStreaming)
        supportsNativeResume = try c.decode(Bool.self, forKey: .supportsNativeResume)
        supportsForkSession = try c.decode(Bool.self, forKey: .supportsForkSession)
        supportsCancel = try c.decode(Bool.self, forKey: .supportsCancel)
        supportsRemoteTarget = try c.decode(Bool.self, forKey: .supportsRemoteTarget)
        supportsMidTurnSteer = try c.decodeIfPresent(Bool.self, forKey: .supportsMidTurnSteer) ?? false
        authLayer = try c.decode(DriverAuthLayer.self, forKey: .authLayer)
    }
}
public struct DriverAvailability: Codable, Sendable {
    public let available: Bool
    public let resolvedCommand: String?
    public let reason: String?
    enum CodingKeys: String, CodingKey { case available, resolvedCommand = "resolved_command", reason }
}
public struct DriverDescriptor: Codable, Sendable {
    public let driverID: String
    public let displayName: String
    public let capabilities: DriverCapabilities
    public let availability: DriverAvailability
    enum CodingKeys: String, CodingKey { case driverID = "driver_id", displayName = "display_name", capabilities, availability }
}
public struct DriverListResult: Codable, Sendable { public let drivers: [DriverDescriptor] }
public enum AttentionDecision: Codable, Sendable {
    case approve, approveAlways, deny(reason: String?), selectOption(String), textResponse(String), secretResponse(String)
    enum CodingKeys: String, CodingKey { case kind, reason, optionID = "option_id", text, value }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .kind) {
        case "approve": self = .approve
        case "approve_always": self = .approveAlways
        case "deny": self = .deny(reason: try c.decodeIfPresent(String.self, forKey: .reason))
        case "select_option": self = .selectOption(try c.decode(String.self, forKey: .optionID))
        case "text_response": self = .textResponse(try c.decode(String.self, forKey: .text))
        case "secret_response": self = .secretResponse(try c.decode(String.self, forKey: .value))
        default: throw DecodingError.dataCorruptedError(forKey: .kind, in: c, debugDescription: "解決方法が不正です")
        }
    }
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .approve: try c.encode("approve", forKey: .kind)
        case .approveAlways: try c.encode("approve_always", forKey: .kind)
        case .deny(let reason): try c.encode("deny", forKey: .kind); try c.encodeIfPresent(reason, forKey: .reason)
        case .selectOption(let id): try c.encode("select_option", forKey: .kind); try c.encode(id, forKey: .optionID)
        case .textResponse(let text): try c.encode("text_response", forKey: .kind); try c.encode(text, forKey: .text)
        case .secretResponse(let value): try c.encode("secret_response", forKey: .kind); try c.encode(value, forKey: .value)
        }
    }
}

public struct WorktreeDiffResult: Codable, Sendable {
    public struct File: Codable, Sendable {
        public let path: String
        public let additions: UInt32
        public let deletions: UInt32
        public let isBinary: Bool
        enum CodingKeys: String, CodingKey { case path, additions, deletions, isBinary = "is_binary" }
    }
    public let worktreePath: String
    public let staged: Bool
    public let diffText: String
    public let truncated: Bool
    public let totalBytes: UInt64
    public let files: [File]
    enum CodingKeys: String, CodingKey {
        case worktreePath = "worktree_path", staged, diffText = "diff_text", truncated, totalBytes = "total_bytes", files
    }
}

public struct FsPreviewImageResult: Codable, Sendable {
    public let mimeType: String
    public let byteLength: UInt64
    public let dataBase64: String
    enum CodingKeys: String, CodingKey { case mimeType = "mime_type", byteLength = "byte_length", dataBase64 = "data_base64" }
}

public enum FsFileContentKind: String, Codable, Sendable { case utf8Text = "utf8_text", base64Binary = "base64_binary", metadataOnly = "metadata_only" }
public enum FsBrowseEntryKind: String, Codable, Sendable { case directory, file }

public struct FsReadFileResult: Codable, Sendable {
    public let resolvedPath: String
    public let relativePath: String
    public let rootPath: String
    public let fileName: String
    public let mimeType: String?
    public let byteLength: UInt64
    public let isBinary: Bool
    public let truncated: Bool
    public let contentKind: FsFileContentKind
    public let content: String?
    public let dataBase64: String?
    enum CodingKeys: String, CodingKey {
        case resolvedPath = "resolved_path", relativePath = "relative_path", rootPath = "root_path", fileName = "file_name"
        case mimeType = "mime_type", byteLength = "byte_length", isBinary = "is_binary", truncated
        case contentKind = "content_kind", content, dataBase64 = "data_base64"
    }
}

public struct FsListDirResult: Codable, Sendable {
    public struct Entry: Codable, Sendable {
        public let name: String
        public let path: String
        public let relativePath: String
        public let kind: FsBrowseEntryKind
        public let byteLength: UInt64
        public let isHidden: Bool
        enum CodingKeys: String, CodingKey {
            case name, path, relativePath = "relative_path", kind, byteLength = "byte_length", isHidden = "is_hidden"
        }
    }
    public let rootPath: String
    public let currentPath: String
    public let relativePath: String
    public let parentPath: String?
    public let entries: [Entry]
    public let truncated: Bool
    enum CodingKeys: String, CodingKey {
        case rootPath = "root_path", currentPath = "current_path", relativePath = "relative_path", parentPath = "parent_path", entries, truncated
    }
}

public enum PeerGroupRole: Sendable, Codable, Equatable {
    case owner, member, viewer
    case unknown(String)

    public init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer().decode(String.self)
        switch value {
        case "owner": self = .owner
        case "member": self = .member
        case "viewer": self = .viewer
        default: self = .unknown(value)
        }
    }

    public func encode(to encoder: Encoder) throws {
        let value: String
        switch self {
        case .owner: value = "owner"
        case .member: value = "member"
        case .viewer: value = "viewer"
        case .unknown(let other): value = other
        }
        var container = encoder.singleValueContainer()
        try container.encode(value)
    }
}

public struct PeerHealthResponse: Codable, Sendable {
    public let ok: Bool
    public let groupActive: Bool
    public let supportsViewerRole: Bool?
    public let supportsClientOnlyMember: Bool?
    public let ownerProof: String?
    public let inviteProof: String?

    enum CodingKeys: String, CodingKey {
        case ok, groupActive = "group_active", supportsViewerRole = "supports_viewer_role"
        case supportsClientOnlyMember = "supports_client_only_member"
        case ownerProof = "owner_proof", inviteProof = "invite_proof"
    }
}

public struct PeerJoinRequest: Codable, Sendable {
    public let inviteCode: String
    public let peerID: String
    public let displayName: String
    public let expectedRole: PeerGroupRole?
    public let clientOnly: Bool?

    public init(inviteCode: String, peerID: String, displayName: String, expectedRole: PeerGroupRole? = .viewer) {
        self.inviteCode = inviteCode
        self.peerID = peerID
        self.displayName = displayName
        self.expectedRole = expectedRole
        self.clientOnly = true
    }

    enum CodingKeys: String, CodingKey {
        case inviteCode = "invite_code", peerID = "peer_id", displayName = "display_name", expectedRole = "expected_role"
        case clientOnly = "client_only"
    }
}

public enum PeerJSON: Codable, Sendable, Equatable {
    case object([String: PeerJSON]), array([PeerJSON]), string(String), integer(Int64), unsigned(UInt64), number(Double), bool(Bool), null

    init(jsonObject: Any) throws {
        switch jsonObject {
        case let number as NSNumber:
            if CFGetTypeID(number) == CFBooleanGetTypeID() {
                self = .bool(number.boolValue)
            } else if CFNumberIsFloatType(number) {
                self = .number(number.doubleValue)
            } else if number.int64Value < 0 && number.compare(0) == .orderedDescending {
                self = .unsigned(number.uint64Value)
            } else {
                self = .integer(number.int64Value)
            }
        case let text as String: self = .string(text)
        case let values as [Any]: self = .array(try values.map(PeerJSON.init(jsonObject:)))
        case let fields as [String: Any]: self = .object(try fields.mapValues(PeerJSON.init(jsonObject:)))
        case is NSNull: self = .null
        default: throw CocoaError(.propertyListReadCorrupt)
        }
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() { self = .null }
        else if let value = try? container.decode(Bool.self) { self = .bool(value) }
        else if let value = try? container.decode(String.self) { self = .string(value) }
        else if let value = try? container.decode(Int64.self) { self = .integer(value) }
        else if let value = try? container.decode(UInt64.self) { self = .unsigned(value) }
        else if let value = try? container.decode(Double.self) { self = .number(value) }
        else if let value = try? container.decode([PeerJSON].self) { self = .array(value) }
        else { self = .object(try container.decode([String: PeerJSON].self)) }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .object(let value): try container.encode(value)
        case .array(let value): try container.encode(value)
        case .string(let value): try container.encode(value)
        case .integer(let value): try container.encode(value)
        case .unsigned(let value): try container.encode(value)
        case .number(let value): try container.encode(value)
        case .bool(let value): try container.encode(value)
        case .null: try container.encodeNil()
        }
    }

    public var string: String? { if case .string(let value) = self { value } else { nil } }
    public var uint64: UInt64? {
        switch self {
        case .unsigned(let value): value
        case .integer(let value) where value >= 0: UInt64(value)
        default: nil
        }
    }
}

public struct PeerMemberSummary: Codable, Sendable {
    public let peerID: String
    public let displayName: String
    public let role: PeerGroupRole
    public let isSelf: Bool
    public let status: String
    public let lastSeenAtMs: Int64?
    public let workspaceCount: Int
    public let sessionCount: Int
    public let drivers: [PeerJSON]
    public let clientOnly: Bool?
    enum CodingKeys: String, CodingKey {
        case peerID = "peer_id", displayName = "display_name", role, isSelf = "is_self", status
        case lastSeenAtMs = "last_seen_at_ms", workspaceCount = "workspace_count", sessionCount = "session_count", drivers
        case clientOnly = "client_only"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        peerID = try c.decode(String.self, forKey: .peerID)
        displayName = try c.decode(String.self, forKey: .displayName)
        role = try c.decode(PeerGroupRole.self, forKey: .role)
        isSelf = try c.decode(Bool.self, forKey: .isSelf)
        status = try c.decode(String.self, forKey: .status)
        lastSeenAtMs = try c.decodeIfPresent(Int64.self, forKey: .lastSeenAtMs)
        workspaceCount = try c.decode(Int.self, forKey: .workspaceCount)
        sessionCount = try c.decode(Int.self, forKey: .sessionCount)
        drivers = try c.decodeIfPresent([PeerJSON].self, forKey: .drivers) ?? []
        clientOnly = try c.decodeIfPresent(Bool.self, forKey: .clientOnly)
    }
}

public struct PeerJoinResponse: Codable, Sendable {
    public let groupID: String
    public let groupName: String
    public let ownerPeerID: String
    public let ownerDisplayName: String
    public let peerToken: String
    public let role: PeerGroupRole
    public let members: [PeerMemberSummary]
    public let candidateURLs: [String]
    enum CodingKeys: String, CodingKey {
        case groupID = "group_id", groupName = "group_name", ownerPeerID = "owner_peer_id"
        case ownerDisplayName = "owner_display_name", peerToken = "peer_token", role, members, candidateURLs = "candidate_urls"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        groupID = try c.decode(String.self, forKey: .groupID)
        groupName = try c.decode(String.self, forKey: .groupName)
        ownerPeerID = try c.decode(String.self, forKey: .ownerPeerID)
        ownerDisplayName = try c.decode(String.self, forKey: .ownerDisplayName)
        peerToken = try c.decode(String.self, forKey: .peerToken)
        role = try c.decode(PeerGroupRole.self, forKey: .role)
        guard role == .member || role == .viewer else {
            throw DecodingError.dataCorruptedError(forKey: .role, in: c, debugDescription: "参加ロールが不正です")
        }
        members = try c.decode([PeerMemberSummary].self, forKey: .members)
        candidateURLs = try c.decodeIfPresent([String].self, forKey: .candidateURLs) ?? []
    }
}

/// 未知のフィールドや種類も保持するワイヤメッセージ。
public struct PeerWireFrame: Codable, Sendable, Equatable {
    public let fields: [String: PeerJSON]
    public var kind: String? { fields["kind"]?.string }
    public init(fields: [String: PeerJSON]) { self.fields = fields }
    /// WebSocket の JSON オブジェクトを読み込み、配列などの不正なフレームは拒否する。
    public static func decode(from data: Data) throws -> Self {
        guard let fields = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "フレームがオブジェクトではありません"))
        }
        return Self(fields: try fields.mapValues(PeerJSON.init(jsonObject:)))
    }
    public init(from decoder: Decoder) throws { fields = try [String: PeerJSON](from: decoder) }
    public func encode(to encoder: Encoder) throws { try fields.encode(to: encoder) }
}

public struct ViewerWorkspaceSummary: Codable, Sendable {
    public let workspaceID: String
    public let name: String
    public let rootPath: String
    public let isGitRepo: Bool
    public let sortOrder: Int
    public let isCollapsed: Bool
    public let createdAtMs: Int64
    public let updatedAtMs: Int64
    public let dockLayoutJSON: String?
    public let isScratch: Bool?
    public let rootMissing: Bool?
    enum CodingKeys: String, CodingKey {
        case workspaceID = "workspace_id", name, rootPath = "root_path", isGitRepo = "is_git_repo"
        case sortOrder = "sort_order", isCollapsed = "is_collapsed", createdAtMs = "created_at_ms", updatedAtMs = "updated_at_ms"
        case dockLayoutJSON = "dock_layout_json", isScratch = "is_scratch", rootMissing = "root_missing"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        workspaceID = try c.decode(String.self, forKey: .workspaceID)
        name = try c.decode(String.self, forKey: .name)
        rootPath = try c.decode(String.self, forKey: .rootPath)
        isGitRepo = try c.decode(Bool.self, forKey: .isGitRepo)
        sortOrder = try c.decodeIfPresent(Int.self, forKey: .sortOrder) ?? 0
        isCollapsed = try c.decodeIfPresent(Bool.self, forKey: .isCollapsed) ?? false
        createdAtMs = try c.decode(Int64.self, forKey: .createdAtMs)
        updatedAtMs = try c.decode(Int64.self, forKey: .updatedAtMs)
        dockLayoutJSON = try c.decodeIfPresent(String.self, forKey: .dockLayoutJSON)
        isScratch = try c.decodeIfPresent(Bool.self, forKey: .isScratch)
        rootMissing = try c.decodeIfPresent(Bool.self, forKey: .rootMissing)
    }
}

public struct ViewerSessionSummary: Codable, Sendable, Equatable {
    public let sessionID: String
    public let workspaceID: String
    public let driverID: String
    public let title: String
    public let status: String
    public let target: PeerJSON
    public let sortOrder: Int
    public let projectSortOrder: Int
    public let createdAtMs: Int64
    public let updatedAtMs: Int64
    public let externalSessionID: String?
    public let parentSessionID: String?
    public let worktreePath: String?
    public let modelOverride: String?
    public let reasoningEffort: String?
    public let permissionMode: String?
    public let projectID: String?
    public let completedAtMs: Int64?
    public let lastTurnStartedAtMs: Int64?
    public let lastOutputAtMs: Int64?
    public let harnessName: String?
    public let harnessRole: String?
    public let workflowRunID: String?
    public let workflowStageID: String?
    public let lastError: String?
    enum CodingKeys: String, CodingKey {
        case sessionID = "session_id", workspaceID = "workspace_id", driverID = "driver_id", title, status, target
        case sortOrder = "sort_order", projectSortOrder = "project_sort_order", createdAtMs = "created_at_ms", updatedAtMs = "updated_at_ms"
        case externalSessionID = "external_session_id", parentSessionID = "parent_session_id", worktreePath = "worktree_path"
        case modelOverride = "model_override", reasoningEffort = "reasoning_effort", permissionMode = "permission_mode", projectID = "project_id"
        case completedAtMs = "completed_at_ms", lastTurnStartedAtMs = "last_turn_started_at_ms", lastOutputAtMs = "last_output_at_ms"
        case harnessName = "harness_name", harnessRole = "harness_role", workflowRunID = "workflow_run_id", workflowStageID = "workflow_stage_id", lastError = "last_error"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        sessionID = try c.decode(String.self, forKey: .sessionID)
        workspaceID = try c.decode(String.self, forKey: .workspaceID)
        driverID = try c.decode(String.self, forKey: .driverID)
        title = try c.decode(String.self, forKey: .title)
        status = try c.decode(String.self, forKey: .status)
        target = try c.decode(PeerJSON.self, forKey: .target)
        sortOrder = try c.decodeIfPresent(Int.self, forKey: .sortOrder) ?? 0
        projectSortOrder = try c.decodeIfPresent(Int.self, forKey: .projectSortOrder) ?? 0
        createdAtMs = try c.decode(Int64.self, forKey: .createdAtMs)
        updatedAtMs = try c.decode(Int64.self, forKey: .updatedAtMs)
        externalSessionID = try c.decodeIfPresent(String.self, forKey: .externalSessionID)
        parentSessionID = try c.decodeIfPresent(String.self, forKey: .parentSessionID)
        worktreePath = try c.decodeIfPresent(String.self, forKey: .worktreePath)
        modelOverride = try c.decodeIfPresent(String.self, forKey: .modelOverride)
        reasoningEffort = try c.decodeIfPresent(String.self, forKey: .reasoningEffort)
        permissionMode = try c.decodeIfPresent(String.self, forKey: .permissionMode)
        projectID = try c.decodeIfPresent(String.self, forKey: .projectID)
        completedAtMs = try c.decodeIfPresent(Int64.self, forKey: .completedAtMs)
        lastTurnStartedAtMs = try c.decodeIfPresent(Int64.self, forKey: .lastTurnStartedAtMs)
        lastOutputAtMs = try c.decodeIfPresent(Int64.self, forKey: .lastOutputAtMs)
        harnessName = try c.decodeIfPresent(String.self, forKey: .harnessName)
        harnessRole = try c.decodeIfPresent(String.self, forKey: .harnessRole)
        workflowRunID = try c.decodeIfPresent(String.self, forKey: .workflowRunID)
        workflowStageID = try c.decodeIfPresent(String.self, forKey: .workflowStageID)
        lastError = try c.decodeIfPresent(String.self, forKey: .lastError)
    }
}

public struct ViewerAgentEvent: Codable, Sendable {
    public let seqID: UInt64
    public let sessionID: String
    public let turnID: String?
    public let event: PeerJSON
    public let createdAtMs: Int64
    enum CodingKeys: String, CodingKey {
        case seqID = "seq_id", sessionID = "session_id", turnID = "turn_id", event, createdAtMs = "created_at_ms"
    }
}

public struct ViewerSessionEventsResult: Codable, Sendable {
    public let events: [ViewerAgentEvent]
    public let hasMore: Bool
    public let oldestSeqID: UInt64?
    public let olderItemCount: UInt64?
    public let nextAfterSeqID: UInt64?
    public init(
        events: [ViewerAgentEvent],
        hasMore: Bool,
        oldestSeqID: UInt64? = nil,
        olderItemCount: UInt64? = nil,
        nextAfterSeqID: UInt64? = nil
    ) {
        self.events = events
        self.hasMore = hasMore
        self.oldestSeqID = oldestSeqID
        self.olderItemCount = olderItemCount
        self.nextAfterSeqID = nextAfterSeqID
    }
    enum CodingKeys: String, CodingKey {
        case events, hasMore = "has_more", oldestSeqID = "oldest_seq_id",
             olderItemCount = "older_item_count", nextAfterSeqID = "next_after_seq_id"
    }
}

extension ViewerAgentEvent {
    init(_ value: PeerJSON) throws {
        guard case .object(let fields) = value,
              let seqID = fields["seq_id"]?.uint64,
              let sessionID = fields["session_id"]?.string,
              let event = fields["event"] else { throw PeerClientError.invalidResponse }
        let createdAtMs: Int64
        switch fields["created_at_ms"] {
        case .integer(let time): createdAtMs = time
        case .unsigned(let time) where time <= Int64.max: createdAtMs = Int64(time)
        default: throw PeerClientError.invalidResponse
        }
        let turnID: String?
        switch fields["turn_id"] {
        case nil, .null: turnID = nil
        case .string(let id): turnID = id
        default: throw PeerClientError.invalidResponse
        }
        self.init(seqID: seqID, sessionID: sessionID, turnID: turnID, event: event, createdAtMs: createdAtMs)
    }
}

extension ViewerSessionEventsResult {
    init(_ value: PeerJSON) throws {
        guard case .object(let fields) = value, case .array(let rows) = fields["events"],
              case .bool(let hasMore) = fields["has_more"] else { throw PeerClientError.invalidResponse }
        func cursor(_ key: String) throws -> UInt64? {
            guard let value = fields[key], value != .null else { return nil }
            guard let number = value.uint64 else { throw PeerClientError.invalidResponse }
            return number
        }
        try self.init(events: rows.map(ViewerAgentEvent.init), hasMore: hasMore,
                      oldestSeqID: cursor("oldest_seq_id"), olderItemCount: cursor("older_item_count"),
                      nextAfterSeqID: cursor("next_after_seq_id"))
    }
}
public struct PeerSnapshot: Codable, Sendable {
    public let kind: String
    public let peerID: String
    public let peerName: String
    public let workspaces: [ViewerWorkspaceSummary]
    public let sessions: [ViewerSessionSummary]
    public let drivers: [PeerJSON]
    public let attentions: [PeerJSON]
    public let providerConnections: [PeerJSON]?
    enum CodingKeys: String, CodingKey {
        case kind, peerID = "peer_id", peerName = "peer_name", workspaces, sessions, drivers, attentions
        case providerConnections = "provider_connections"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(String.self, forKey: .kind)
        peerID = try c.decode(String.self, forKey: .peerID)
        peerName = try c.decode(String.self, forKey: .peerName)
        workspaces = try c.decodeIfPresent([ViewerWorkspaceSummary].self, forKey: .workspaces) ?? []
        sessions = try c.decodeIfPresent([ViewerSessionSummary].self, forKey: .sessions) ?? []
        drivers = try c.decodeIfPresent([PeerJSON].self, forKey: .drivers) ?? []
        attentions = try c.decodeIfPresent([PeerJSON].self, forKey: .attentions) ?? []
        providerConnections = try c.decodeIfPresent([PeerJSON].self, forKey: .providerConnections)
    }
}

public struct PeerForwardEvent: Codable, Sendable, Equatable {
    public let fields: [String: PeerJSON]
    public var kind: String? { fields["event_kind"]?.string }
    public init(from decoder: Decoder) throws { fields = try [String: PeerJSON](from: decoder) }
    public func encode(to encoder: Encoder) throws { try fields.encode(to: encoder) }
}

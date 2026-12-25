import Foundation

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
    public let ownerProof: String?
    public let inviteProof: String?

    enum CodingKeys: String, CodingKey {
        case ok, groupActive = "group_active", supportsViewerRole = "supports_viewer_role"
        case ownerProof = "owner_proof", inviteProof = "invite_proof"
    }
}

public struct PeerJoinRequest: Codable, Sendable {
    public let inviteCode: String
    public let peerID: String
    public let displayName: String
    public let expectedRole: PeerGroupRole?

    public init(inviteCode: String, peerID: String, displayName: String) {
        self.inviteCode = inviteCode
        self.peerID = peerID
        self.displayName = displayName
        self.expectedRole = .viewer
    }

    enum CodingKeys: String, CodingKey {
        case inviteCode = "invite_code", peerID = "peer_id", displayName = "display_name", expectedRole = "expected_role"
    }
}

public enum PeerJSON: Codable, Sendable, Equatable {
    case object([String: PeerJSON]), array([PeerJSON]), string(String), integer(Int64), unsigned(UInt64), number(Double), bool(Bool), null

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
    enum CodingKeys: String, CodingKey {
        case peerID = "peer_id", displayName = "display_name", role, isSelf = "is_self", status
        case lastSeenAtMs = "last_seen_at_ms", workspaceCount = "workspace_count", sessionCount = "session_count", drivers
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
        role = try c.decodeIfPresent(PeerGroupRole.self, forKey: .role) ?? .member
        members = try c.decode([PeerMemberSummary].self, forKey: .members)
        candidateURLs = try c.decodeIfPresent([String].self, forKey: .candidateURLs) ?? []
    }
}

/// 未知のフィールドや種類も保持するワイヤメッセージ。
public struct PeerWireFrame: Codable, Sendable, Equatable {
    public let fields: [String: PeerJSON]
    public var kind: String? { fields["kind"]?.string }
    public init(fields: [String: PeerJSON]) { self.fields = fields }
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

public struct ViewerSessionSummary: Codable, Sendable {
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

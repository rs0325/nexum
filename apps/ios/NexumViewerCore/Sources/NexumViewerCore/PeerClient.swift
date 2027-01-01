import Foundation

private let maxPeerMessageBytes = 4 * 1024 * 1024

public protocol PeerSocket: Sendable {
    func send(_ data: Data) async throws
    func receive() async throws -> Data
    func ping() async throws
    func close() async
    func closeCode() async -> Int
    func httpStatus() async -> Int?
    func revocationProof() async -> String?
}

public protocol PeerTransport: Sendable {
    func request(_ request: URLRequest) async throws -> (Data, Int)
    func socket(_ request: URLRequest) async throws -> any PeerSocket
}

private final class SessionSocket: PeerSocket, @unchecked Sendable {
    let task: URLSessionWebSocketTask
    init(_ task: URLSessionWebSocketTask) { self.task = task }
    func send(_ data: Data) async throws {
        guard let text = String(data: data, encoding: .utf8) else { throw PeerClientError.invalidResponse }
        try await task.send(.string(text))
    }
    func receive() async throws -> Data {
        switch try await task.receive() {
        case .data(let data): return data
        case .string(let value): return Data(value.utf8)
        @unknown default: throw PeerClientError.invalidResponse
        }
    }
    func ping() async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, any Error>) in
            task.sendPing { error in
                if let error { continuation.resume(throwing: error) } else { continuation.resume() }
            }
        }
    }
    func close() async { task.cancel(with: .goingAway, reason: nil) }
    func closeCode() async -> Int { task.closeCode.rawValue }
    func httpStatus() async -> Int? { (task.response as? HTTPURLResponse)?.statusCode }
    func revocationProof() async -> String? {
        (task.response as? HTTPURLResponse)?.value(forHTTPHeaderField: "x-nexum-peer-proof")
    }
}

public final class URLSessionPeerTransport: PeerTransport, @unchecked Sendable {
    private let session: URLSession
    public init() {
        session = URLSession(configuration: .ephemeral, delegate: PeerRedirectDelegate(), delegateQueue: nil)
    }
    public func request(_ request: URLRequest) async throws -> (Data, Int) {
        let (data, response) = try await session.data(for: request)
        guard let response = response as? HTTPURLResponse else { throw PeerClientError.invalidResponse }
        return (data, response.statusCode)
    }
    public func socket(_ request: URLRequest) async throws -> any PeerSocket {
        let task = makeSocketTask(request)
        task.resume()
        return SessionSocket(task)
    }
    func makeSocketTask(_ request: URLRequest) -> URLSessionWebSocketTask {
        let task = session.webSocketTask(with: request)
        task.maximumMessageSize = maxPeerMessageBytes
        return task
    }
}

public enum PeerClientError: Error, Sendable {
    case invalidResponse, noVerifiedCandidate, wrongRole, revoked, disconnected, rpcTimeout
    case rpcFailure(JsonRpcError)
    case unsupportedHub, memberRequiresUpdatedHub, frameTooLarge, expiredInvite, httpsRequired
}

public struct PeerConnection: Codable, Sendable {
    public let groupID: String
    public let ownerPeerID: String
    public let peerID: String
    public let candidateURLs: [String]
    public let httpsRequired: Bool
    public let groupName: String?
    public let ownerDisplayName: String?
    public let role: PeerGroupRole

    public init(groupID: String, ownerPeerID: String, peerID: String, candidateURLs: [String], httpsRequired: Bool,
                groupName: String? = nil, ownerDisplayName: String? = nil, role: PeerGroupRole = .viewer) {
        self.groupName = groupName
        self.ownerDisplayName = ownerDisplayName
        self.groupID = groupID
        self.ownerPeerID = ownerPeerID
        self.peerID = peerID
        self.candidateURLs = candidateURLs
        self.httpsRequired = httpsRequired
        self.role = role
    }

    enum CodingKeys: String, CodingKey {
        case groupID, ownerPeerID, peerID, candidateURLs, httpsRequired, groupName, ownerDisplayName, role
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        groupID = try c.decode(String.self, forKey: .groupID)
        ownerPeerID = try c.decode(String.self, forKey: .ownerPeerID)
        peerID = try c.decode(String.self, forKey: .peerID)
        candidateURLs = try c.decode([String].self, forKey: .candidateURLs)
        httpsRequired = try c.decode(Bool.self, forKey: .httpsRequired)
        groupName = try c.decodeIfPresent(String.self, forKey: .groupName)
        ownerDisplayName = try c.decodeIfPresent(String.self, forKey: .ownerDisplayName)
        role = c.contains(.role) ? try c.decode(PeerGroupRole.self, forKey: .role) : .viewer
    }
}

public actor PeerClient {
    public enum State: Sendable, Equatable { case disconnected, connecting, connected, reconnecting, revoked, revocationFailed }
    public private(set) var state: State = .disconnected
    public private(set) var connection: PeerConnection?
    private let transport: any PeerTransport
    private let store: any PeerTokenStore
    private let connections: any PeerConnectionStore
    private var socket: (any PeerSocket)?
    private var activeScheme: String?
    private var socketGeneration: UUID?
    private var connectedNotice: Task<Void, Never>?
    private var runner: Task<Void, Never>?
    private var pending: [String: (peer: String, reply: CheckedContinuation<PeerJSON, any Error>)] = [:]
    enum Update: Sendable {
        case members([PeerMemberSummary]), connected(https: Bool), retry(Int), frame(PeerWireFrame), ended(State), unsupportedMemberHub
    }
    private var notify: (@MainActor @Sendable (Update) -> Void)?

    func observe(_ handler: @escaping @MainActor @Sendable (Update) -> Void) {
        notify = handler
    }

    public init(store: any PeerTokenStore, connections: any PeerConnectionStore = UserDefaultsPeerConnectionStore(),
                transport: any PeerTransport = URLSessionPeerTransport()) {
        self.store = store
        self.connections = connections
        self.transport = transport
    }

    private func health(_ url: URL, invite: Bool, proof: (String) -> String) async throws -> PeerHealthResponse? {
        let nonce = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        var request = URLRequest(url: url.appendingPathComponent("api/peer/health"))
        request.timeoutInterval = 5
        request.setValue(nonce, forHTTPHeaderField: "x-nexum-peer-challenge")
        let (data, status) = try await transport.request(request)
        guard status == 200 else { return nil }
        let response = try JSONDecoder().decode(PeerHealthResponse.self, from: data)
        guard response.ok, response.groupActive else { return nil }
        guard response.supportsViewerRole == true else { throw PeerClientError.unsupportedHub }
        if invite && response.inviteProof == nil { throw PeerClientError.expiredInvite }
        return proof(nonce) == (invite ? response.inviteProof : response.ownerProof) ? response : nil
    }

    private func verifiedCandidate(_ urls: [URL], invite: PeerInvite? = nil, group: PeerConnection? = nil) async throws -> (URL, PeerHealthResponse) {
        var failure = PeerClientError.noVerifiedCandidate
        func priority(_ error: PeerClientError) -> Int {
            switch error {
            case .memberRequiresUpdatedHub: 3
            case .expiredInvite: 2
            case .unsupportedHub: 1
            default: 0
            }
        }
        for scheme in ["https", "http"] {
            let tier = urls.filter { $0.scheme?.lowercased() == scheme }
            let result: (URL?, PeerHealthResponse?, PeerClientError?) = await withTaskGroup(of: (URL, PeerHealthResponse?, PeerClientError?).self) { tasks in
                for url in tier {
                    tasks.addTask {
                        do {
                            let response = try await self.health(url, invite: invite != nil) { nonce in
                                if let invite { return PeerTransportPolicy.inviteProof(code: invite.inviteCode, nonce: nonce) }
                                return PeerTransportPolicy.ownerProof(groupID: group!.groupID, nonce: nonce)
                            }
                            if let response, group?.role == .member && response.supportsClientOnlyMember != true {
                                return (url, nil, .memberRequiresUpdatedHub)
                            }
                            return (url, response, nil)
                        } catch let error as PeerClientError { return (url, nil, error) }
                        catch { return (url, nil, nil) }
                    }
                }
                var error: PeerClientError?
                for await (url, response, currentError) in tasks {
                    if let response { tasks.cancelAll(); return (url, response, error) }
                    if let currentError, error == nil || priority(currentError) > priority(error!) { error = currentError }
                }
                return (nil, nil, error)
            }
            if let url = result.0, let response = result.1 { return (url, response) }
            if let error = result.2, priority(error) > priority(failure) { failure = error }
        }
        throw failure
    }

    public func join(invite: PeerInvite, peerID: String, displayName: String) async throws -> PeerConnection {
        let httpsRequired = try await connections.hasHTTPSConnection() || connection?.httpsRequired == true
        let urls = PeerTransportPolicy.candidates([invite.joinURL] + invite.candidateURLs, httpsRequired: httpsRequired)
        if urls.isEmpty && httpsRequired { throw PeerClientError.httpsRequired }
        let (url, healthResponse) = try await verifiedCandidate(urls, invite: invite)
        let supportsMember = healthResponse.supportsClientOnlyMember == true
        do {
            var request = URLRequest(url: url.appendingPathComponent("api/peer/join"))
            request.timeoutInterval = 15
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(PeerJoinRequest(inviteCode: invite.inviteCode, peerID: peerID, displayName: displayName, expectedRole: supportsMember ? nil : .viewer))
            let (data, status) = try await transport.request(request)
            if status == 403 { throw PeerClientError.wrongRole }
            if status == 401 { throw PeerClientError.expiredInvite }
            guard status == 200 else { throw PeerClientError.invalidResponse }
            let response = try JSONDecoder().decode(PeerJoinResponse.self, from: data)
            guard supportsMember || response.role == .viewer else { throw PeerClientError.wrongRole }
            let existing = try await connections.load(groupID: response.groupID)
            guard existing?.httpsRequired != true || url.scheme?.lowercased() == "https" else {
                throw PeerClientError.httpsRequired
            }
            try await store.save(response.peerToken, for: response.groupID)
            let group = PeerConnection(groupID: response.groupID, ownerPeerID: response.ownerPeerID, peerID: peerID,
                                       candidateURLs: [url.absoluteString] + response.candidateURLs,
                                       httpsRequired: existing?.httpsRequired == true || url.scheme?.lowercased() == "https",
                                       groupName: response.groupName, ownerDisplayName: response.ownerDisplayName, role: response.role)
            do { try await connections.save(group) }
            catch { try? await store.delete(for: response.groupID); throw error }
            connection = group
            await notify?(.members(response.members))
            return group
        }
    }

    public func restore(groupID: String) async throws -> PeerConnection? {
        try await connections.load(groupID: groupID)
    }

    func restoreCurrent() async throws -> PeerConnection? {
        guard let group = try await connections.current(),
              try await store.token(for: group.groupID) != nil else { return nil }
        return group
    }

    func leave(_ groupID: String) async throws {
        await disconnect()
        try await clear(groupID)
    }

    private func clear(_ groupID: String) async throws {
        try await store.delete(for: groupID)
        try await connections.delete(groupID: groupID)
        connection = nil
    }

    public func connect(_ group: PeerConnection) async throws {
        await disconnect()
        try await beginConnection(group)
    }

    func reconnect() async throws {
        await disconnect()
        // 切断待ちの間に失効した接続を再開しない。
        guard let connection else { return }
        try await beginConnection(connection)
    }

    private func beginConnection(_ group: PeerConnection) async throws {
        try Task.checkCancellation()
        let saved = try await connections.load(groupID: group.groupID)
        try Task.checkCancellation()
        connection = PeerConnection(groupID: group.groupID, ownerPeerID: group.ownerPeerID, peerID: group.peerID,
                                    candidateURLs: group.candidateURLs,
                                    httpsRequired: group.httpsRequired || saved?.httpsRequired == true,
                                    groupName: group.groupName, ownerDisplayName: group.ownerDisplayName, role: group.role)
        state = .connecting
        runner = Task { await run() }
    }

    public func disconnect() async {
        activeScheme = nil
        socketGeneration = nil
        connectedNotice?.cancel()
        let previous = runner
        previous?.cancel()
        runner = nil
        failPending()
        await socket?.close()
        await previous?.value
        socket = nil
        failPending()
        state = .disconnected
    }

    private func ping(_ socket: any PeerSocket, timeout: Duration) async -> Bool {
        await withTaskGroup(of: Bool.self) { tasks in
            tasks.addTask {
                do { try await socket.ping(); return true } catch { return false }
            }
            tasks.addTask {
                do { try await Task.sleep(for: timeout) } catch { return false }
                await socket.close()
                return false
            }
            let success = await tasks.next() ?? false
            if !success { await socket.close() }
            tasks.cancelAll()
            return success
        }
    }

    public func verifyActiveConnection() async {
        guard state == .connected, let socket else { return }
        if !(await ping(socket, timeout: .seconds(3))) { await socket.close() }
    }

    private func revoke(_ groupID: String) async {
        let deleted: Bool
        do { try await clear(groupID); deleted = true }
        catch { deleted = false }
        await socket?.close()
        socket = nil
        failPending()
        state = deleted ? .revoked : .revocationFailed
        await notify?(.ended(state))
    }

    private func failPending() {
        let waiting = pending
        pending.removeAll()
        for item in waiting.values { item.reply.resume(throwing: PeerClientError.disconnected) }
    }

    private func verifiedRevocation(_ socket: any PeerSocket, groupID: String, nonce: String) async -> Bool {
        guard await socket.httpStatus() == 401, let raw = await socket.revocationProof() else { return false }
        let actual = Array(raw.trimmingCharacters(in: .whitespacesAndNewlines).utf8)
        let expected = Array(PeerTransportPolicy.revokedProof(groupID: groupID, nonce: nonce).utf8)
        guard actual.count == expected.count else { return false }
        return zip(actual, expected).reduce(UInt8(0)) { $0 | ($1.0 ^ $1.1) } == 0
    }

    private func markConnected(_ generation: UUID, scheme: String?) async {
        guard socketGeneration == generation, !Task.isCancelled else { return }
        if connectedNotice == nil {
            activeScheme = scheme
            state = .connected
            let handler = notify
            connectedNotice = Task { @MainActor in
                if !Task.isCancelled { handler?(.connected(https: scheme == "wss")) }
            }
        }
        await connectedNotice?.value
    }

    private func run() async {
        var attempt = 0
        while !Task.isCancelled, let group = connection {
            var retryImmediately = false
            do {
                let token = try await store.token(for: group.groupID)
                try Task.checkCancellation()
                guard let token else {
                    state = .disconnected
                    await notify?(.ended(state))
                    return
                }
                let urls = PeerTransportPolicy.candidates(group.candidateURLs, httpsRequired: group.httpsRequired)
                let (url, _) = try await verifiedCandidate(urls, group: group)
                try Task.checkCancellation()
                let httpsRequired = group.httpsRequired || url.scheme?.lowercased() == "https"
                let candidateURLs = Array(PeerTransportPolicy.candidates([url.absoluteString] + group.candidateURLs,
                                                                          httpsRequired: httpsRequired).prefix(16)).map(\.absoluteString)
                if candidateURLs != group.candidateURLs || httpsRequired != group.httpsRequired {
                    let upgraded = PeerConnection(groupID: group.groupID, ownerPeerID: group.ownerPeerID, peerID: group.peerID,
                                                  candidateURLs: candidateURLs, httpsRequired: httpsRequired,
                                                  groupName: group.groupName, ownerDisplayName: group.ownerDisplayName, role: group.role)
                    try await connections.save(upgraded)
                    connection = upgraded
                }
                var parts = URLComponents(url: url.appendingPathComponent("ws/peer"), resolvingAgainstBaseURL: false)!
                parts.scheme = url.scheme?.lowercased() == "https" ? "wss" : "ws"
                guard let wsURL = parts.url else { throw PeerClientError.invalidResponse }
                var request = URLRequest(url: wsURL)
                request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                let nonce = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
                request.setValue(nonce, forHTTPHeaderField: "x-nexum-peer-challenge")
                try Task.checkCancellation()
                let active = try await transport.socket(request)
                socket = active
                try Task.checkCancellation()
                let generation = UUID()
                socketGeneration = generation
                connectedNotice = nil
                let ping = Task {
                    do {
                        guard await self.ping(active, timeout: .seconds(10)) else { throw PeerClientError.disconnected }
                        await markConnected(generation, scheme: wsURL.scheme)
                        while !Task.isCancelled {
                            try await Task.sleep(for: .seconds(20))
                            guard await self.ping(active, timeout: .seconds(10)) else { throw PeerClientError.disconnected }
                        }
                    } catch {
                        if !Task.isCancelled { await active.close() }
                    }
                }
                defer { ping.cancel() }
                do {
                    while !Task.isCancelled {
                        let data = try await active.receive()
                        try Task.checkCancellation()
                        await markConnected(generation, scheme: wsURL.scheme)
                        let frame = try PeerWireFrame.decode(from: data)
                        if frame.kind == "rpc_request" {
                            guard frame.fields["target_peer_id"]?.string == group.peerID,
                                  let id = frame.fields["request_id"]?.string,
                                  let sender = frame.fields["from_peer_id"]?.string else { continue }
                            let response = PeerWireFrame(fields: [
                                "kind": .string("rpc_response"), "request_id": .string(id),
                                "from_peer_id": .string(group.peerID), "target_peer_id": .string(sender),
                                "error": .object(["code": .string("permission_denied"),
                                                  "message": .string("この端末では RPC を受け付けません")])
                            ])
                            let encoded = try JSONEncoder().encode(response)
                            guard encoded.count <= maxPeerMessageBytes else { continue }
                            try await active.send(encoded)
                            continue
                        }
                        if frame.kind == "members_sync", case .object(let info) = frame.fields["group"], let current = connection {
                            var urls = current.candidateURLs
                            if case .array(let values) = info["candidate_urls"] {
                                urls = Array(PeerTransportPolicy.candidates([url.absoluteString] + values.compactMap(\.string) + urls,
                                                                            httpsRequired: current.httpsRequired).prefix(16)).map(\.absoluteString)
                            }
                            let members = frame.fields["members"].flatMap { try? decode([PeerMemberSummary].self, value: $0) }
                            let role = members?.first { $0.peerID == current.peerID }?.role ?? current.role
                            let updated = PeerConnection(groupID: current.groupID, ownerPeerID: current.ownerPeerID,
                                                         peerID: current.peerID, candidateURLs: urls,
                                                         httpsRequired: current.httpsRequired, groupName: current.groupName,
                                                         ownerDisplayName: current.ownerDisplayName, role: role)
                            if role != current.role {
                                connection = updated
                                do { try await connections.save(updated) }
                                catch {
                                    if !Task.isCancelled { await notify?(.frame(frame)) }
                                    throw error
                                }
                                try Task.checkCancellation()
                            } else if urls != current.candidateURLs {
                                try await connections.save(updated)
                                connection = updated
                            }
                        }
                        if frame.kind != "rpc_response" {
                            await notify?(.frame(frame))
                            continue
                        }
                        guard frame.fields["target_peer_id"]?.string == group.peerID,
                              let id = frame.fields["request_id"]?.string, let item = pending[id],
                              let sender = frame.fields["from_peer_id"]?.string,
                              sender == item.peer || (sender == group.ownerPeerID && frame.fields["error"] != nil)
                        else { continue }
                        pending[id] = nil
                        if let error = frame.fields["error"] {
                            do { item.reply.resume(throwing: PeerClientError.rpcFailure(try decode(JsonRpcError.self, value: error))) }
                            catch { item.reply.resume(throwing: PeerClientError.invalidResponse) }
                        } else { item.reply.resume(returning: frame.fields["result"] ?? .null) }
                    }
                } catch {
                    socketGeneration = nil
                    connectedNotice?.cancel()
                    activeScheme = nil
                    try Task.checkCancellation()
                    if state == .connected { attempt = 0; retryImmediately = true }
                    let code = await active.closeCode()
                    if await verifiedRevocation(active, groupID: group.groupID, nonce: nonce) { throw PeerClientError.revoked }
                    let status = await active.httpStatus()
                    if code == 4401 && status != 401 { throw PeerClientError.revoked }
                    throw error
                }
            } catch PeerClientError.revoked {
                await revoke(group.groupID)
                return
            } catch {
                if case PeerClientError.memberRequiresUpdatedHub = error { await notify?(.unsupportedMemberHub) }
                failPending()
                await socket?.close()
                socket = nil
                if Task.isCancelled { break }
                state = .reconnecting
                let delay = min(30, 1 << min(attempt, 5))
                attempt += 1
                await notify?(.retry(attempt))
                if !retryImmediately { try? await Task.sleep(for: .seconds(delay)) }
            }
        }
    }

    static func checkFrameSize(_ count: Int) throws {
        guard count <= maxPeerMessageBytes else { throw PeerClientError.frameTooLarge }
    }

    private func rpc(_ method: String, peerID: String? = nil, params: PeerJSON) async throws -> PeerJSON {
        try Task.checkCancellation()
        guard state == .connected, socketGeneration != nil,
              let socket, let group = connection else { throw PeerClientError.disconnected }
        let id = UUID().uuidString
        let target = peerID ?? group.ownerPeerID
        guard group.role == .member || ["workspace.list", "session.list", "session.events"].contains(method) else {
            throw PeerClientError.wrongRole
        }
        let frame = PeerWireFrame(fields: ["kind": .string("rpc_request"), "request_id": .string(id),
                                           "from_peer_id": .string(group.peerID), "target_peer_id": .string(target),
                                           "method": .string(method), "params": params])
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        let data = try encoder.encode(frame)
        try Self.checkFrameSize(data.count)
        let readOnly = [
            "workspace.list", "session.list", "session.events", "attention.list", "driver.list",
            "session.search", "workspace.search_files", "workspace.list_skills", "worktree.list", "worktree.diff",
            "fs.preview_image", "fs.read_file", "fs.list_dir"
        ].contains(method)
        let timeout = Task {
            try await Task.sleep(for: .seconds(readOnly ? 12 : 30))
            failRPC(id, error: PeerClientError.rpcTimeout)
        }
        defer { timeout.cancel() }
        let result: PeerJSON = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard !Task.isCancelled else {
                    continuation.resume(throwing: CancellationError())
                    return
                }
                pending[id] = (target, continuation)
                Task {
                    guard pending[id] != nil else { return }
                    do { try await socket.send(data) }
                    catch { self.failRPC(id, error: error) }
                }
            }
        } onCancel: {
            Task { await self.failRPC(id, error: CancellationError()) }
        }
        try Task.checkCancellation()
        return result
    }

    private func failRPC(_ id: String, error: any Error) { pending.removeValue(forKey: id)?.reply.resume(throwing: error) }
    private struct WorkspaceResult: Decodable { let workspaces: [ViewerWorkspaceSummary] }
    private struct SessionResult: Decodable { let sessions: [ViewerSessionSummary] }
    private func decode<T: Decodable>(_ type: T.Type, value: PeerJSON) throws -> T {
        try JSONDecoder().decode(type, from: JSONEncoder().encode(value))
    }
    public func workspaces(peerID: String? = nil) async throws -> [ViewerWorkspaceSummary] {
        try decode(WorkspaceResult.self, value: await rpc("workspace.list", peerID: peerID, params: .object([:]))).workspaces
    }
    public func sessions(workspaceID: String? = nil, projectID: String? = nil, includeCompleted: Bool? = nil, peerID: String? = nil) async throws -> [ViewerSessionSummary] {
        var params: [String: PeerJSON] = [:]
        if let workspaceID { params["workspace_id"] = .string(workspaceID) }
        if let projectID { params["project_id"] = .string(projectID) }
        if let includeCompleted { params["include_completed"] = .bool(includeCompleted) }
        return try decode(SessionResult.self, value: await rpc("session.list", peerID: peerID, params: .object(params))).sessions
    }
    /// 初回と過去取得はターン境界から、応答上限に達した場合は最後の連番の直後から取得する。
    public func sessionEvents(targetPeerId: String, sessionId: String, tailItems: UInt32 = 8,
                              beforeSeqId: UInt64? = nil, afterSeqId: UInt64? = nil) async throws -> ViewerSessionEventsResult {
        var params: [String: PeerJSON] = ["session_id": .string(sessionId)]
        if let beforeSeqId { params["before_seq_id"] = .unsigned(beforeSeqId) }
        if let afterSeqId {
            params["after_seq_id"] = .unsigned(afterSeqId)
        } else {
            params["tail_items"] = .unsigned(UInt64(tailItems))
        }
        return try ViewerSessionEventsResult(await rpc("session.events", peerID: targetPeerId, params: .object(params)))
    }

    public func events(sessionID: String, limit: Int) async throws -> ViewerSessionEventsResult {
        try ViewerSessionEventsResult(await rpc("session.events", params: .object(["session_id": .string(sessionID), "limit": .number(Double(limit))])))
    }

    public func sessionEvents(_ params: SessionEventsParams, peerID: String? = nil) async throws -> ViewerSessionEventsResult {
        let value = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(params))
        return try ViewerSessionEventsResult(await rpc("session.events", peerID: peerID, params: value))
    }

    public func searchFiles(workspaceID: String, query: String, limit: UInt32? = nil, peerID: String? = nil) async throws -> WorkspaceSearchFilesResult {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID), "query": .string(query)]
        if let limit { params["limit"] = .unsigned(UInt64(limit)) }
        return try decode(WorkspaceSearchFilesResult.self, value: await rpc("workspace.search_files", peerID: peerID, params: .object(params)))
    }

    public func listSkills(workspaceID: String, query: String? = nil, peerID: String? = nil) async throws -> WorkspaceListSkillsResult {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID)]
        if let query { params["query"] = .string(query) }
        return try decode(WorkspaceListSkillsResult.self, value: await rpc("workspace.list_skills", peerID: peerID, params: .object(params)))
    }

    public func listWorktrees(workspaceID: String, peerID: String? = nil) async throws -> WorktreeListResult {
        try decode(WorktreeListResult.self, value: await rpc("worktree.list", peerID: peerID, params: .object(["workspace_id": .string(workspaceID)])))
    }

    public func createWorktree(workspaceID: String, branch: String, baseRef: String? = nil, createBranch: Bool = false, peerID: String? = nil) async throws -> WorktreeInfo {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID), "branch": .string(branch), "create_branch": .bool(createBranch)]
        if let baseRef { params["base_ref"] = .string(baseRef) }
        return try decode(WorktreeInfo.self, value: await rpc("worktree.create", peerID: peerID, params: .object(params)))
    }

    public func removeWorktree(workspaceID: String, path: String, force: Bool = false, peerID: String? = nil) async throws -> WorktreeRemoveResult {
        try decode(WorktreeRemoveResult.self, value: await rpc("worktree.remove", peerID: peerID, params: .object([
            "workspace_id": .string(workspaceID), "worktree_path": .string(path), "force": .bool(force)
        ])))
    }

    public func worktreeDiff(workspaceID: String, path: String? = nil, staged: Bool = false, peerID: String? = nil) async throws -> WorktreeDiffResult {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID), "staged": .bool(staged)]
        if let path { params["worktree_path"] = .string(path) }
        return try decode(WorktreeDiffResult.self, value: await rpc("worktree.diff", peerID: peerID, params: .object(params)))
    }

    public func previewImage(workspaceID: String, sessionID: String? = nil, path: String, peerID: String? = nil) async throws -> FsPreviewImageResult {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID), "path": .string(path)]
        if let sessionID { params["session_id"] = .string(sessionID) }
        return try decode(FsPreviewImageResult.self, value: await rpc("fs.preview_image", peerID: peerID, params: .object(params)))
    }

    public func readFile(workspaceID: String, sessionID: String? = nil, path: String, maxBytes: UInt64? = nil,
                         includeBinaryBase64: Bool = false, peerID: String? = nil) async throws -> FsReadFileResult {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID), "path": .string(path),
                                          "include_binary_base64": .bool(includeBinaryBase64)]
        if let sessionID { params["session_id"] = .string(sessionID) }
        if let maxBytes { params["max_bytes"] = .unsigned(maxBytes) }
        return try decode(FsReadFileResult.self, value: await rpc("fs.read_file", peerID: peerID, params: .object(params)))
    }

    public func listDirectory(workspaceID: String, sessionID: String? = nil, path: String? = nil,
                              includeHidden: Bool = false, limit: UInt32? = nil, peerID: String? = nil) async throws -> FsListDirResult {
        var params: [String: PeerJSON] = ["workspace_id": .string(workspaceID), "include_hidden": .bool(includeHidden)]
        if let sessionID { params["session_id"] = .string(sessionID) }
        if let path { params["path"] = .string(path) }
        if let limit { params["limit"] = .unsigned(UInt64(limit)) }
        return try decode(FsListDirResult.self, value: await rpc("fs.list_dir", peerID: peerID, params: .object(params)))
    }

    public func sendTurn(sessionID: String, prompt: String, attachments: [PromptAttachmentInput]? = nil,
                         reasoningEffort: String? = nil, peerID: String? = nil) async throws -> SessionSendTurnResult {
        var params: [String: PeerJSON] = ["session_id": .string(sessionID), "prompt": .string(prompt)]
        if let attachments { params["attachments"] = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(attachments)) }
        if let reasoningEffort { params["reasoning_effort"] = .string(reasoningEffort) }
        return try decode(SessionSendTurnResult.self, value: await rpc("session.send_turn", peerID: peerID, params: .object(params)))
    }

    public func steer(sessionID: String, prompt: String, attachments: [PromptAttachmentInput]? = nil,
                      reasoningEffort: String? = nil, peerID: String? = nil) async throws -> SessionSteerResult {
        var params: [String: PeerJSON] = ["session_id": .string(sessionID), "prompt": .string(prompt)]
        if let attachments { params["attachments"] = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(attachments)) }
        if let reasoningEffort { params["reasoning_effort"] = .string(reasoningEffort) }
        return try decode(SessionSteerResult.self, value: await rpc("session.steer", peerID: peerID, params: .object(params)))
    }

    public func cancelTurn(sessionID: String, peerID: String? = nil) async throws -> SessionCancelTurnResult {
        try decode(SessionCancelTurnResult.self, value: await rpc("session.cancel_turn", peerID: peerID, params: .object(["session_id": .string(sessionID)])))
    }

    public func stopSession(sessionID: String, peerID: String? = nil) async throws -> SessionStopResult {
        try decode(SessionStopResult.self, value: await rpc("session.stop", peerID: peerID, params: .object(["session_id": .string(sessionID)])))
    }

    public func restartSession(sessionID: String, peerID: String? = nil) async throws -> SessionRestartResult {
        try decode(SessionRestartResult.self, value: await rpc("session.restart", peerID: peerID, params: .object(["session_id": .string(sessionID)])))
    }

    public func searchSessions(workspaceID: String? = nil, query: String, limit: UInt32? = nil, peerID: String? = nil) async throws -> SessionSearchResult {
        var params: [String: PeerJSON] = ["query": .string(query)]
        if let workspaceID { params["workspace_id"] = .string(workspaceID) }
        if let limit { params["limit"] = .unsigned(UInt64(limit)) }
        return try decode(SessionSearchResult.self, value: await rpc("session.search", peerID: peerID, params: .object(params)))
    }

    public func deleteSession(sessionID: String, forceStop: Bool = false, peerID: String? = nil) async throws -> SessionDeleteResult {
        try decode(SessionDeleteResult.self, value: await rpc("session.delete", peerID: peerID, params: .object([
            "session_id": .string(sessionID), "force_stop": .bool(forceStop)
        ])))
    }

    public func setSessionCompleted(sessionID: String, completed: Bool, peerID: String? = nil) async throws -> SessionSetCompletedResult {
        try decode(SessionSetCompletedResult.self, value: await rpc("session.set_completed", peerID: peerID, params: .object([
            "session_id": .string(sessionID), "completed": .bool(completed)
        ])))
    }

    public func stageAttachment(sessionID: String, fileName: String, mimeType: String? = nil, dataBase64: String,
                                peerID: String? = nil) async throws -> StagedAttachment {
        // 3,000,000 バイトは Base64 の 3 バイト単位で割り切れる。
        guard dataBase64.utf8.count <= AttachmentLimit.bytes / 3 * 4 else {
            throw AttachmentLimit.AttachmentError.tooLarge
        }
        var params: [String: PeerJSON] = ["session_id": .string(sessionID), "file_name": .string(fileName), "data_base64": .string(dataBase64)]
        if let mimeType { params["mime_type"] = .string(mimeType) }
        return try decode(StagedAttachment.self, value: await rpc("session.stage_attachment", peerID: peerID, params: .object(params)))
    }

    public func listAttentions(workspaceID: String? = nil, sessionID: String? = nil, status: AttentionStatus? = nil,
                               limit: UInt32? = nil, peerID: String? = nil) async throws -> AttentionListResult {
        var params: [String: PeerJSON] = [:]
        if let workspaceID { params["workspace_id"] = .string(workspaceID) }
        if let sessionID { params["session_id"] = .string(sessionID) }
        if let status { params["status"] = .string(status.rawValue) }
        if let limit { params["limit"] = .unsigned(UInt64(limit)) }
        return try decode(AttentionListResult.self, value: await rpc("attention.list", peerID: peerID, params: .object(params)))
    }

    public func resolveAttention(attentionID: String, decision: AttentionDecision, peerID: String? = nil) async throws -> AttentionResult {
        if case .secretResponse = decision {
            guard state == .connected, activeScheme == "wss", let group = connection,
                  (peerID ?? group.ownerPeerID) == group.ownerPeerID else { throw PeerClientError.httpsRequired }
        }
        let value = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(decision))
        return try decode(AttentionResult.self, value: await rpc("attention.resolve", peerID: peerID, params: .object([
            "attention_id": .string(attentionID), "decision": value
        ])))
    }

    public func dismissAttention(attentionID: String, reason: String? = nil, peerID: String? = nil) async throws -> AttentionResult {
        var params: [String: PeerJSON] = ["attention_id": .string(attentionID)]
        if let reason { params["reason"] = .string(reason) }
        return try decode(AttentionResult.self, value: await rpc("attention.dismiss", peerID: peerID, params: .object(params)))
    }

    public func listDrivers(peerID: String? = nil) async throws -> DriverListResult {
        try decode(DriverListResult.self, value: await rpc("driver.list", peerID: peerID, params: .object([:])))
    }

    public func createSession(_ params: SessionCreateParams, peerID: String? = nil) async throws -> ViewerSessionSummary {
        let value = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(params))
        return try decode(ViewerSessionSummary.self, value: await rpc("session.create", peerID: peerID, params: value))
    }

    public func updateSession(_ params: SessionUpdateParams, peerID: String? = nil) async throws -> ViewerSessionSummary {
        let value = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(params))
        return try decode(ViewerSessionSummary.self, value: await rpc("session.update", peerID: peerID, params: value))
    }
}

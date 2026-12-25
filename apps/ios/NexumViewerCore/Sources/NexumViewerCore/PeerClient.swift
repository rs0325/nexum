import Foundation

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
        let task = session.webSocketTask(with: request)
        task.resume()
        return SessionSocket(task)
    }
}

public enum PeerClientError: Error, Sendable {
    case invalidResponse, noVerifiedCandidate, wrongRole, revoked, disconnected, rpcFailure
    case unsupportedHub, expiredInvite, httpsRequired
}

public struct PeerConnection: Codable, Sendable {
    public let groupID: String
    public let ownerPeerID: String
    public let peerID: String
    public let candidateURLs: [String]
    public let httpsRequired: Bool
    public let groupName: String?
    public let ownerDisplayName: String?

    public init(groupID: String, ownerPeerID: String, peerID: String, candidateURLs: [String], httpsRequired: Bool,
                groupName: String? = nil, ownerDisplayName: String? = nil) {
        self.groupName = groupName
        self.ownerDisplayName = ownerDisplayName
        self.groupID = groupID
        self.ownerPeerID = ownerPeerID
        self.peerID = peerID
        self.candidateURLs = candidateURLs
        self.httpsRequired = httpsRequired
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
    private var runner: Task<Void, Never>?
    private var pending: [String: (peer: String, reply: CheckedContinuation<PeerJSON, any Error>)] = [:]
    enum Update: Sendable {
        case members([PeerMemberSummary]), connected(https: Bool), retry(Int), frame(PeerWireFrame), ended(State)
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

    private func health(_ url: URL, invite: Bool, proof: (String) -> String) async throws -> Bool {
        let nonce = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        var request = URLRequest(url: url.appendingPathComponent("api/peer/health"))
        request.timeoutInterval = 5
        request.setValue(nonce, forHTTPHeaderField: "x-nexum-peer-challenge")
        let (data, status) = try await transport.request(request)
        guard status == 200 else { return false }
        let response = try JSONDecoder().decode(PeerHealthResponse.self, from: data)
        guard response.ok, response.groupActive else { return false }
        guard response.supportsViewerRole == true else { throw PeerClientError.unsupportedHub }
        if invite && response.inviteProof == nil { throw PeerClientError.expiredInvite }
        return proof(nonce) == (invite ? response.inviteProof : response.ownerProof)
    }

    public func join(invite: PeerInvite, peerID: String, displayName: String) async throws -> PeerConnection {
        let httpsRequired = try await connections.hasHTTPSConnection() || connection?.httpsRequired == true
        let urls = PeerTransportPolicy.candidates([invite.joinURL] + invite.candidateURLs, httpsRequired: httpsRequired)
        if urls.isEmpty && httpsRequired { throw PeerClientError.httpsRequired }
        var failure = PeerClientError.noVerifiedCandidate
        for url in urls {
            do {
                guard try await health(url, invite: true, proof: { PeerTransportPolicy.inviteProof(code: invite.inviteCode, nonce: $0) }) else { continue }
            } catch let error as PeerClientError {
                failure = error
                continue
            } catch { continue }
            var request = URLRequest(url: url.appendingPathComponent("api/peer/join"))
            request.timeoutInterval = 15
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(PeerJoinRequest(inviteCode: invite.inviteCode, peerID: peerID, displayName: displayName))
            let (data, status) = try await transport.request(request)
            if status == 403 { throw PeerClientError.wrongRole }
            if status == 401 { throw PeerClientError.expiredInvite }
            guard status == 200 else { throw PeerClientError.invalidResponse }
            let response = try JSONDecoder().decode(PeerJoinResponse.self, from: data)
            guard response.role == .viewer else { throw PeerClientError.wrongRole }
            let existing = try await connections.load(groupID: response.groupID)
            guard existing?.httpsRequired != true || url.scheme?.lowercased() == "https" else {
                throw PeerClientError.httpsRequired
            }
            try await store.save(response.peerToken, for: response.groupID)
            let group = PeerConnection(groupID: response.groupID, ownerPeerID: response.ownerPeerID, peerID: peerID,
                                       candidateURLs: [url.absoluteString] + response.candidateURLs,
                                       httpsRequired: existing?.httpsRequired == true || url.scheme?.lowercased() == "https",
                                       groupName: response.groupName, ownerDisplayName: response.ownerDisplayName)
            do { try await connections.save(group) }
            catch { try? await store.delete(for: response.groupID); throw error }
            connection = group
            await notify?(.members(response.members))
            return group
        }
        throw failure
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
        let saved = try await connections.load(groupID: group.groupID)
        connection = PeerConnection(groupID: group.groupID, ownerPeerID: group.ownerPeerID, peerID: group.peerID,
                                    candidateURLs: group.candidateURLs,
                                    httpsRequired: group.httpsRequired || saved?.httpsRequired == true,
                                    groupName: group.groupName, ownerDisplayName: group.ownerDisplayName)
        state = .connecting
        runner = Task { await run() }
    }

    public func disconnect() async {
        let previous = runner
        previous?.cancel()
        runner = nil
        await socket?.close()
        await previous?.value
        socket = nil
        failPending()
        state = .disconnected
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

    private func run() async {
        var attempt = 0
        while !Task.isCancelled, let group = connection {
            do {
                guard let token = try await store.token(for: group.groupID) else {
                    state = .disconnected
                    await notify?(.ended(state))
                    return
                }
                let urls = PeerTransportPolicy.candidates(group.candidateURLs, httpsRequired: group.httpsRequired)
                var verified: URL?
                for url in urls {
                    do {
                        if try await health(url, invite: false, proof: { PeerTransportPolicy.ownerProof(groupID: group.groupID, nonce: $0) }) {
                            verified = url
                            break
                        }
                    } catch { continue }
                }
                guard let url = verified else { throw PeerClientError.noVerifiedCandidate }
                if url.scheme?.lowercased() == "https" && !group.httpsRequired {
                    let upgraded = PeerConnection(groupID: group.groupID, ownerPeerID: group.ownerPeerID, peerID: group.peerID,
                                                  candidateURLs: group.candidateURLs, httpsRequired: true,
                                                  groupName: group.groupName, ownerDisplayName: group.ownerDisplayName)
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
                let active = try await transport.socket(request)
                socket = active
                do { try await active.ping() }
                catch {
                    if await verifiedRevocation(active, groupID: group.groupID, nonce: nonce) { throw PeerClientError.revoked }
                    throw error
                }
                state = .connected
                attempt = 0
                await notify?(.connected(https: url.scheme?.lowercased() == "https"))
                let ping = Task {
                    while !Task.isCancelled {
                        try await Task.sleep(for: .seconds(20))
                        do { try await active.ping() }
                        catch { await active.close(); return }
                    }
                }
                defer { ping.cancel() }
                do {
                    while !Task.isCancelled {
                        let data = try await active.receive()
                        let frame = try JSONDecoder().decode(PeerWireFrame.self, from: data)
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
                        if frame.fields["error"] != nil { item.reply.resume(throwing: PeerClientError.rpcFailure) }
                        else { item.reply.resume(returning: frame.fields["result"] ?? .null) }
                    }
                } catch {
                    let code = await active.closeCode()
                    if code == 4401 { throw PeerClientError.revoked }
                    if await verifiedRevocation(active, groupID: group.groupID, nonce: nonce) { throw PeerClientError.revoked }
                    throw error
                }
            } catch PeerClientError.revoked {
                await revoke(group.groupID)
                return
            } catch {
                failPending()
                await socket?.close()
                socket = nil
                if Task.isCancelled { break }
                state = .reconnecting
                let delay = min(30, 1 << min(attempt, 5))
                attempt += 1
                await notify?(.retry(attempt))
                try? await Task.sleep(for: .seconds(delay))
            }
        }
    }

    private func rpc(_ method: String, peerID: String? = nil, params: PeerJSON) async throws -> PeerJSON {
        guard state == .connected, let socket, let group = connection else { throw PeerClientError.disconnected }
        let id = UUID().uuidString
        let target = peerID ?? group.ownerPeerID
        let frame = PeerWireFrame(fields: ["kind": .string("rpc_request"), "request_id": .string(id),
                                           "from_peer_id": .string(group.peerID), "target_peer_id": .string(target),
                                           "method": .string(method), "params": params])
        let data = try JSONEncoder().encode(frame)
        let timeout = Task {
            try await Task.sleep(for: .seconds(30))
            failRPC(id, error: PeerClientError.rpcFailure)
        }
        defer { timeout.cancel() }
        return try await withCheckedThrowingContinuation { continuation in
            pending[id] = (target, continuation)
            Task {
                do { try await socket.send(data) }
                catch { self.failRPC(id, error: error) }
            }
        }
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
    public func sessions(workspaceID: String? = nil, peerID: String? = nil) async throws -> [ViewerSessionSummary] {
        var params: [String: PeerJSON] = [:]
        if let workspaceID { params["workspace_id"] = .string(workspaceID) }
        return try decode(SessionResult.self, value: await rpc("session.list", peerID: peerID, params: .object(params))).sessions
    }
    /// 初回と過去取得はターン境界から、応答上限に達した場合は最後の連番の直後から取得する。
    public func sessionEvents(targetPeerId: String, sessionId: String, tailItems: UInt32 = 50,
                              beforeSeqId: UInt64? = nil, afterSeqId: UInt64? = nil) async throws -> ViewerSessionEventsResult {
        var params: [String: PeerJSON] = ["session_id": .string(sessionId)]
        if let beforeSeqId { params["before_seq_id"] = .unsigned(beforeSeqId) }
        if let afterSeqId {
            params["after_seq_id"] = .unsigned(afterSeqId)
        } else {
            params["tail_items"] = .unsigned(UInt64(tailItems))
        }
        return try decode(ViewerSessionEventsResult.self, value: await rpc("session.events", peerID: targetPeerId, params: .object(params)))
    }

    public func events(sessionID: String, limit: Int) async throws -> ViewerSessionEventsResult {
        try decode(ViewerSessionEventsResult.self, value: await rpc("session.events", params: .object(["session_id": .string(sessionID), "limit": .number(Double(limit))])))
    }
}

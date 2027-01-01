import Foundation
import XCTest
@testable import NexumViewerCore

private actor FailingDeleteTokenStore: PeerTokenStore {
    private var value: String?
    func token(for groupID: String) -> String? { value }
    func save(_ token: String, for groupID: String) { value = token }
    func delete(for groupID: String) throws { throw PeerClientError.invalidResponse }
}

actor DirectorySocket: PeerSocket {
    private let stream = AsyncStream<Data>.makeStream()
    private(set) var requests: [String] = []
    private(set) var eventParams: [PeerJSON] = []
    private(set) var rpcParams: [String: PeerJSON] = [:]
    private var rpcResults: [String: PeerJSON] = [:]
    private var inboxHistory: PeerJSON?
    private var beforeHistory: (@MainActor @Sendable () throws -> Void)?
    private(set) var responses: [PeerWireFrame] = []
    private var failure: JsonRpcError?
    private var methodFailures: [String: JsonRpcError] = [:]
    private var ignoredMethods: Set<String> = []
    private var beforeSessionList: (@MainActor @Sendable () async throws -> Void)?
    private var heldEventSessions: Set<String> = []
    private var heldEventReplies: [String: Data] = [:]
    private let disconnectCode: Int
    private let pingGate: AsyncStream<Void>?
    private var closed = false

    init(disconnectCode: Int = 4401, pingGate: AsyncStream<Void>? = nil) {
        self.disconnectCode = disconnectCode
        self.pingGate = pingGate
    }

    func setFailure(_ error: JsonRpcError) { failure = error }
    func setFailure(_ error: JsonRpcError, method: String) { methodFailures[method] = error }
    func ignore(_ method: String) { ignoredMethods.insert(method) }
    func beforeFirstSessionList(_ callback: @escaping @MainActor @Sendable () async throws -> Void) {
        beforeSessionList = callback
    }
    func setResults(_ results: [String: PeerJSON]) { rpcResults = results }
    func holdEvents(for sessionID: String) { heldEventSessions.insert(sessionID) }
    func releaseEvents(for sessionID: String) {
        heldEventSessions.remove(sessionID)
        if let data = heldEventReplies.removeValue(forKey: sessionID) { stream.continuation.yield(data) }
    }
    func setInboxHistory(_ result: PeerJSON, beforeReply: (@MainActor @Sendable () throws -> Void)? = nil) {
        inboxHistory = result
        beforeHistory = beforeReply
    }

    func push(_ json: String) { stream.continuation.yield(Data(json.utf8)) }

    func send(_ data: Data) async throws {
        let frame = try JSONDecoder().decode(PeerWireFrame.self, from: data)
        if frame.kind == "rpc_response" { responses.append(frame); return }
        let fields = frame.fields
        guard let method = fields["method"]?.string, let peer = fields["target_peer_id"]?.string else {
            throw PeerClientError.invalidResponse
        }
        requests.append(peer + "/" + method)
        rpcParams[method] = fields["params"]
        guard !ignoredMethods.contains(method) else { return }
        if let failure = methodFailures[method] ?? failure {
            let error = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(failure))
            let reply = PeerWireFrame(fields: ["kind": .string("rpc_response"), "request_id": fields["request_id"]!,
                                               "from_peer_id": .string(peer), "target_peer_id": fields["from_peer_id"]!,
                                               "error": error])
            stream.continuation.yield(try JSONEncoder().encode(reply))
            return
        }
        let key = method == "workspace.list" ? "workspaces" : "sessions"
        let result: PeerJSON
        if method == "attention.list", case .object(let params) = fields["params"],
           params["status"] == nil, let inboxHistory {
            try await beforeHistory?()
            result = inboxHistory
        } else if method == "session.events", let params = fields["params"] {
            eventParams.append(params)
            result = rpcResults[method] ?? .object(["events": .array([]), "has_more": .bool(false)])
        } else if let override = rpcResults[method] {
            result = override
        } else {
            result = .object([key: .array([])])
        }
        if method == "session.list", let beforeSessionList {
            self.beforeSessionList = nil
            try await beforeSessionList()
        }
        let reply = PeerWireFrame(fields: [
            "kind": .string("rpc_response"), "request_id": fields["request_id"]!,
            "from_peer_id": .string(peer), "target_peer_id": fields["from_peer_id"]!,
            "result": result
        ])
        let data = try JSONEncoder().encode(reply)
        if method == "session.events", case .object(let params) = fields["params"],
           let id = params["session_id"]?.string, heldEventSessions.contains(id) {
            heldEventReplies[id] = data
        } else {
            stream.continuation.yield(data)
        }
    }

    func receive() async throws -> Data {
        for await data in stream.stream { return data }
        throw PeerClientError.disconnected
    }

    func ping() async throws {
        if let pingGate {
            for await _ in pingGate { break }
        }
        if closed { throw PeerClientError.disconnected }
    }
    func close() {
        closed = true
        stream.continuation.finish()
    }
    func closeCode() -> Int { disconnectCode }
    func httpStatus() -> Int? { nil }
    func revocationProof() -> String? { nil }
}

private actor DirectoryReconnectTransport: PeerTransport {
    let base = TestTransport()
    let first: DirectorySocket
    let second: DirectorySocket
    private(set) var socketCount = 0

    init(first: DirectorySocket, second: DirectorySocket) {
        self.first = first
        self.second = second
    }

    func request(_ request: URLRequest) async throws -> (Data, Int) { try await base.request(request) }
    func socket(_ request: URLRequest) async throws -> any PeerSocket {
        socketCount += 1
        return socketCount == 1 ? first : second
    }
}

@MainActor
func waitForCondition(_ condition: @MainActor () async -> Bool) async throws {
    let deadline = ContinuousClock.now + .seconds(3)
    while !(await condition()) {
        guard ContinuousClock.now < deadline else { throw PeerClientError.rpcTimeout }
        await Task.yield()
    }
}

@MainActor
final class PeerDirectoryStoreTests: XCTestCase {
    func testNetworkChangeVerifiesConnectedSocket() async throws {
        try await checkConnectedSocket { await $0.handleNetworkChange() }
    }

    func testForegroundReturnVerifiesConnectedSocket() async throws {
        try await checkConnectedSocket { await $0.handleForegroundReturn() }
    }

    private func checkConnectedSocket(_ handle: (PeerDirectoryStore) async -> Void) async throws {
        let transport = NetworkTestTransport()
        let store = PeerDirectoryStore(client: PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport))
        await handle(store)
        let initialCount = await transport.socketCount
        XCTAssertEqual(initialCount, 0)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        let before = await transport.first.pingCount
        await handle(store)
        let after = await transport.first.pingCount
        let sockets = await transport.socketCount
        XCTAssertEqual(after, before + 1)
        XCTAssertEqual(sockets, 1)
        XCTAssertTrue(store.connected)
        await store.leave()
    }

    func testNetworkChangeRetriesDuringBackoff() async throws {
        try await checkRetryDuringBackoff { await $0.handleNetworkChange() }
    }

    func testForegroundReturnRetriesDuringBackoff() async throws {
        try await checkRetryDuringBackoff { await $0.handleForegroundReturn() }
    }

    private func checkRetryDuringBackoff(_ handle: (PeerDirectoryStore) async -> Void) async throws {
        let transport = TestTransport(closeCode: 1006, pingFails: true)
        let store = PeerDirectoryStore(client: PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport))
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.status == .reconnecting(1) }
        let before = await transport.sockets.count
        await handle(store)
        for _ in 0..<50 {
            if await transport.sockets.count > before { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let after = await transport.sockets.count
        XCTAssertGreaterThan(after, before)
        await store.leave()
    }

    func testNetworkChangeRetriesAfterRevocationStorageError() async throws {
        let tokens = FailingDeleteTokenStore()
        let transport = TestTransport(closeCode: 4401)
        let client = PeerClient(store: tokens, connections: TestConnectionStore(), transport: transport)
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.status == .error }
        XCTAssertTrue(store.joined)
        let before = await transport.sockets.count
        await store.handleNetworkChange()
        for _ in 0..<50 {
            if await transport.sockets.count > before { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let after = await transport.sockets.count
        XCTAssertGreaterThan(after, before)
        await client.disconnect()
    }

    private let members = """
    {"kind":"members_sync","group":{"name":"共有"},"members":[
      {"peer_id":"owner","display_name":"親","role":"owner","is_self":false,"status":"offline","workspace_count":1,"session_count":1},
      {"peer_id":"pc","display_name":"子","role":"member","is_self":false,"status":"online","workspace_count":1,"session_count":1}
    ]}
    """
    private let session = """
    {"session_id":"s","workspace_id":"w","driver_id":"d","title":"初期","status":"idle","target":{},"created_at_ms":1,"updated_at_ms":2}
    """
    private var snapshot: String {
        """
        {"kind":"snapshot","peer_id":"pc","peer_name":"子","sessions":[\(session)],"workspaces":[
          {"workspace_id":"w","name":"開発","root_path":"","is_git_repo":false,"created_at_ms":1,"updated_at_ms":2}
        ],"attentions":[]}
        """
    }

    private func invite(_ url: String = "https://example.test") -> String {
        let json = #"{"v":1,"u":"\#(url)","c":"code","g":"Group"}"#
        return "nexum-group://" + Data(json.utf8).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        for _ in 0..<200 {
            if condition() { return }
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTFail("状態が時間内に変化しませんでした")
    }

    func testIncomingRPCIsDeniedAndErrorIsPreserved() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        XCTAssertEqual(store.role, .viewer)
        XCTAssertFalse(store.canEdit)
        XCTAssertThrowsError(try store.memberClient())
        let connection = await client.connection
        let peer = try XCTUnwrap(connection?.peerID)
        await socket.push("""
        {"kind":"rpc_request","request_id":"request","from_peer_id":"pc","target_peer_id":"\(peer)","method":"session.stop","params":{}}
        """)
        for _ in 0..<100 {
            if !(await socket.responses).isEmpty { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let responses = await socket.responses
        let response = try XCTUnwrap(responses.first)
        XCTAssertEqual(response.fields["target_peer_id"], .string("pc"))
        XCTAssertEqual(response.fields["error"], .object(["code": .string("permission_denied"),
                                                            "message": .string("この端末では RPC を受け付けません")]))
        let expected = JsonRpcError(code: "permission_denied", message: "拒否")
        await socket.setFailure(expected)
        do {
            _ = try await client.workspaces(peerID: "pc")
            XCTFail("RPC エラーを受け取る必要があります")
        } catch PeerClientError.rpcFailure(let error) {
            XCTAssertEqual(error, expected)
        }
        await store.leave()
    }

    func testSnapshotAndSessionChangesStayOnSourcePC() async throws {
        let store = PeerDirectoryStore(client: PeerClient(store: InMemoryPeerTokenStore()))
        func apply(_ json: String) throws {
            try store.apply(JSONDecoder().decode(PeerWireFrame.self, from: Data(json.utf8)))
        }
        try apply(members)
        try apply(snapshot)
        try apply(snapshot.replacingOccurrences(of: #""peer_id":"pc""#, with: #""peer_id":"owner""#))
        XCTAssertEqual(store.groupName, "共有")
        XCTAssertEqual(store.ownerName, "親")
        XCTAssertEqual(store.members.map(\.status), ["offline", "online"])
        XCTAssertEqual(store.workspaces["pc"]?.first?.name, "開発")
        XCTAssertEqual(store.sessions["pc"]?.first?.title, "初期")
        let updated = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"session_updated","session":\#(session)}}"#
        try apply(updated.replacingOccurrences(of: "初期", with: "更新"))
        XCTAssertEqual(store.sessions["pc"]?.map(\.title), ["更新"])
        try apply(updated.replacingOccurrences(of: #""s""#, with: #""s2""#))
        XCTAssertEqual(store.sessions["pc"]?.count, 2)
        let deleted = store.openTimeline(peerID: "pc", sessionID: "s")
        let retained = store.openTimeline(peerID: "owner", sessionID: "s")
        try apply(#"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"session_deleted","session_id":"s"}}"#)
        XCTAssertFalse(deleted === store.openTimeline(peerID: "pc", sessionID: "s"))
        XCTAssertTrue(retained === store.openTimeline(peerID: "owner", sessionID: "s"))
        XCTAssertEqual(store.sessions["pc"]?.map(\.sessionID), ["s2"])
        XCTAssertEqual(store.sessions["owner"]?.map(\.title), ["初期"])
    }

    func testSnapshotAndAttentionAreScopedByPeer() throws {
        let store = PeerDirectoryStore(client: PeerClient(store: InMemoryPeerTokenStore()))
        func apply(_ json: String) throws {
            try store.apply(JSONDecoder().decode(PeerWireFrame.self, from: Data(json.utf8)))
        }
        try apply(members)
        try apply(#"{"kind":"snapshot","peer_id":"pc","peer_name":"子","drivers":[{"id":"d"}],"provider_connections":[{"id":"p"}],"attentions":[{"attention_id":"a","title":"古い"}]}"#)
        try apply(#"{"kind":"snapshot","peer_id":"owner","peer_name":"親","attentions":[{"attention_id":"a","title":"親"}]}"#)
        try apply(#"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"attention_updated","item":{"attention_id":"a","title":"更新"}}}"#)
        XCTAssertEqual(store.drivers["pc"], [.object(["id": .string("d")])])
        XCTAssertEqual(store.providerConnections["pc"], [.object(["id": .string("p")])])
        XCTAssertEqual(store.attentions["pc"], [.object(["attention_id": .string("a"), "title": .string("更新")])])
        XCTAssertEqual(store.attentions["owner"], [.object(["attention_id": .string("a"), "title": .string("親")])])
    }

    func testClientOnlyAndOwnPeerAreExcluded() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket, clientOnlyMember: true))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        let connection = await client.connection
        let peerID = try XCTUnwrap(connection?.peerID)
        await socket.push("""
        {"kind":"members_sync","group":{"name":"共有"},"members":[
          {"peer_id":"owner","display_name":"親","role":"owner","is_self":true,"status":"online","workspace_count":0,"session_count":0},
          {"peer_id":"\(peerID)","display_name":"自分","role":"member","is_self":false,"status":"online","workspace_count":0,"session_count":0},
          {"peer_id":"phone","display_name":"別端末","role":"member","client_only":true,"is_self":false,"status":"online","workspace_count":0,"session_count":0}
        ]}
        """)
        try await waitUntil { store.members.contains { $0.peerID == "owner" } }
        XCTAssertEqual(store.members.map(\.peerID), ["owner"])
        await store.leave()
    }

    func testMemberRoleSurvivesHTTPSAndCandidateSync() async throws {
        let socket = DirectorySocket()
        let tokens = InMemoryPeerTokenStore()
        let connections = TestConnectionStore()
        await tokens.save("token", for: "group")
        let client = PeerClient(store: tokens, connections: connections, transport: TestTransport(activeSocket: socket, clientOnlyMember: true))
        let saved = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: false, role: .member)
        try await client.connect(saved)
        for _ in 0..<100 {
            if await client.state == .connected { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        var current = await client.connection
        XCTAssertEqual(current?.role, .member)
        XCTAssertEqual(current?.httpsRequired, true)
        await socket.push(#"{"kind":"members_sync","group":{"name":"共有","candidate_urls":["https://other.example.test"]},"members":[]}"#)
        for _ in 0..<100 {
            if await client.connection?.candidateURLs.contains("https://other.example.test") == true { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        current = await client.connection
        XCTAssertEqual(current?.role, .member)
        XCTAssertTrue(current?.candidateURLs.contains("https://other.example.test") == true)
        let candidates = (0..<20).map { "https://host\($0).example.test" }
        let frame = PeerWireFrame(fields: ["kind": .string("members_sync"),
                                           "group": .object(["candidate_urls": .array(candidates.map { .string($0) })]),
                                           "members": .array([])])
        await socket.push(String(decoding: try JSONEncoder().encode(frame), as: UTF8.self))
        for _ in 0..<100 {
            if await client.connection?.candidateURLs.count == 16 { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let updated = await connections.load(groupID: "group")
        XCTAssertEqual(updated?.candidateURLs.count, 16)
        XCTAssertEqual(updated?.candidateURLs.first, "https://example.test")
        await client.disconnect()
    }

    func testSecretRequiresActiveDirectTLS() async throws {
        for tls in [true, false] {
            let socket = DirectorySocket()
            let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                    transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
            let store = PeerDirectoryStore(client: client)
            await store.join(inviteURI: invite(tls ? "https://example.test" : "http://localhost"), displayName: "iOS")
            try await waitUntil { store.connected }
            XCTAssertEqual(store.allowsSecret("owner"), tls)
            XCTAssertFalse(store.allowsSecret("pc"))
            let reply = #"{"item":{"attention_id":"a","workspace_id":"w","session_id":"s","kind":"secret_input","status":"resolved","title":"入力","options":[],"blocked_downstream_count":0,"created_at_ms":1}}"#
            await socket.setResults(["attention.resolve": try JSONDecoder().decode(PeerJSON.self, from: Data(reply.utf8))])
            for peer in ["owner", "pc"] {
                var draft = SecretDraft()
                draft.value = UUID().uuidString
                do {
                    _ = try await client.resolveAttention(attentionID: "a", decision: draft.take(), peerID: peer)
                    XCTAssertTrue(tls && peer == "owner")
                } catch PeerClientError.httpsRequired {
                    XCTAssertFalse(tls && peer == "owner")
                }
                XCTAssertTrue(draft.value.isEmpty)
            }
            let requests = await socket.requests
            XCTAssertEqual(requests, tls ? ["owner/attention.resolve"] : [])
            await client.disconnect()
        }
    }

    func testViewerCannotUseInboxSearchOrActions() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        XCTAssertFalse(store.canEdit)
        XCTAssertFalse(store.allowsSecret("owner"))
        XCTAssertTrue(store.pendingAttentions.isEmpty)
        do { _ = try await client.createSession(SessionCreateParams(driverID: "d")); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.sendTurn(sessionID: "s", prompt: "p"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.deleteSession(sessionID: "s"); XCTFail() } catch PeerClientError.wrongRole {}
        do {
            _ = try await client.stageAttachment(sessionID: "s", fileName: "f", dataBase64: "AA==")
            XCTFail("Viewer は添付できません")
        } catch PeerClientError.wrongRole {}
        do { _ = try await client.listAttentions(); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.searchSessions(query: "q"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.resolveAttention(attentionID: "a", decision: .approve); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.dismissAttention(attentionID: "a"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.listDirectory(workspaceID: "w"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.readFile(workspaceID: "w", path: "a"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.previewImage(workspaceID: "w", path: "a.png"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.listWorktrees(workspaceID: "w"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.worktreeDiff(workspaceID: "w"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.createWorktree(workspaceID: "w", branch: "b"); XCTFail() } catch PeerClientError.wrongRole {}
        do { _ = try await client.removeWorktree(workspaceID: "w", path: "b"); XCTFail() } catch PeerClientError.wrongRole {}
        let requests = await socket.requests
        XCTAssertTrue(requests.isEmpty)
        await client.disconnect()
    }

    func testSearchAndInboxSeparatePeersWithIdenticalIDs() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        let online = members.replacingOccurrences(of: "offline", with: "online")
        try store.apply(JSONDecoder().decode(PeerWireFrame.self, from: Data(online.utf8)))
        let hit = #"{"hits":[{"session_id":"s","workspace_id":"w","session_title":"会話","turn_id":"t","role":"user","snippet":"q","seq_id":1,"created_at_ms":1}]}"#
        let item = #"{"attention_id":"a","workspace_id":"w","session_id":"s","kind":"tool_approval","status":"pending","title":"承認","options":[],"blocked_downstream_count":0,"created_at_ms":1}"#
        let list = #"{"items":[\#(item)]}"#
        await socket.setResults(["session.search": try JSONDecoder().decode(PeerJSON.self, from: Data(hit.utf8)),
                                 "attention.list": try JSONDecoder().decode(PeerJSON.self, from: Data(list.utf8))])
        let result = try await store.search(query: "q", peerID: nil, workspaceID: nil)
        XCTAssertEqual(Set(result.hits.map(\.id)).count, 2)
        let keys = Set(["owner", "pc"].map { PeerSessionID(peerID: $0, sessionID: "s") })
        XCTAssertEqual(Set(result.hits.map(\.session)), keys)
        let other = snapshot.replacingOccurrences(of: #""pc""#, with: #""owner""#)
            .replacingOccurrences(of: "開発", with: "設計")
        for frame in [snapshot, other] {
            try store.apply(JSONDecoder().decode(PeerWireFrame.self, from: Data(frame.utf8)))
        }
        let owner = PeerWorkspaceID(peerID: "owner", workspaceID: "w")
        let child = PeerWorkspaceID(peerID: "pc", workspaceID: "w")
        XCTAssertEqual(store.searchWorkspaces(peerID: nil), [owner: "親 ・ 設計", child: "子 ・ 開発"])
        XCTAssertEqual(store.searchWorkspaces(peerID: "pc"), [child: "開発"])
        for key in [owner, child] {
            let before = await socket.requests.count
            let selected = try await store.search(query: "q", peerID: nil, workspaceID: key)
            XCTAssertEqual(selected.hits.map(\.session.peerID), [key.peerID])
            let sent = await socket.requests.dropFirst(before).filter { $0.hasSuffix("/session.search") }
            XCTAssertEqual(sent, [key.peerID + "/session.search"])
        }
        await store.refreshAttentions()
        XCTAssertEqual(Set(store.pendingAttentions.map(\.session)), keys)
        let resolved = item.replacingOccurrences(of: "pending", with: "resolved")
        let event = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"attention_updated","item":\#(resolved)}}"#
        try store.apply(JSONDecoder().decode(PeerWireFrame.self, from: Data(event.utf8)))
        XCTAssertEqual(store.pendingAttentions.map(\.session.peerID), ["owner"])
        XCTAssertEqual(store.inboxItems(includeHistory: true, workspace: child).map(\.item.status), [.resolved])
        XCTAssertEqual(store.inboxItems(includeHistory: true, workspace: owner).map(\.item.status), [.pending])
        XCTAssertTrue(store.inboxItems(workspace: child).isEmpty)
        let past = resolved.replacingOccurrences(of: #""attention_id":"a""#, with: #""attention_id":"b""#)
        let history = #"{"items":[\#(past)]}"#
        await socket.setInboxHistory(try JSONDecoder().decode(PeerJSON.self, from: Data(history.utf8)))
        await store.refreshAttentions(includeHistory: true)
        XCTAssertEqual(Set(store.pendingAttentions.map(\.session)), keys)
        XCTAssertEqual(Set(store.inboxItems(includeHistory: true, workspace: child).map(\.item.attentionID)), ["a", "b"])
        await client.disconnect()
    }

    private func inboxItem(_ id: String, _ status: String) -> String {
        #"{"attention_id":"\#(id)","workspace_id":"w","session_id":"s","kind":"tool_approval","status":"\#(status)","title":"承認","options":[],"blocked_downstream_count":0,"created_at_ms":1}"#
    }

    private func connectedInbox(_ socket: DirectorySocket, drafts: ViewerDraftStore = ViewerDraftStore(),
                                cacheDirectory: URL? = nil) async throws
        -> (PeerDirectoryStore, PeerClient) {
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
        let store = PeerDirectoryStore(client: client, drafts: drafts, cacheDirectory: cacheDirectory)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        try store.apply(JSONDecoder().decode(PeerWireFrame.self, from: Data(members.utf8)))
        let pending = #"{"items":[\#(inboxItem("a", "pending"))]}"#
        await socket.setResults(["attention.list": try JSONDecoder().decode(PeerJSON.self, from: Data(pending.utf8))])
        return (store, client)
    }

    func testInboxSurvivesPCOfflineAndHubReconnecting() async throws {
        let socket = DirectorySocket(disconnectCode: 1006)
        let (store, client) = try await connectedInbox(socket)
        await store.refreshAttentions()
        let original = store.inboxItems().map(\.id)
        XCTAssertEqual(original.count, 1)
        XCTAssertTrue(store.isPeerOnline("pc"))

        let offline = members.replacingOccurrences(of: #""status":"online""#, with: #""status":"offline""#)
        try store.apply(PeerWireFrame.decode(from: Data(offline.utf8)))
        XCTAssertTrue(store.connected)
        XCTAssertFalse(store.isPeerOnline("pc"))
        XCTAssertEqual(store.inboxItems().map(\.id), original)
        await socket.close()
        try await waitUntil {
            if case .reconnecting = store.status { return true }
            return false
        }
        XCTAssertTrue(store.joined)
        XCTAssertFalse(store.isPeerOnline("pc"))
        XCTAssertEqual(store.inboxItems().map(\.id), original)
        await client.disconnect()
    }

    func testSessionDeletionAndLeaveClearOnlyTheirDrafts() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let drafts = ViewerDraftStore(storageDirectory: directory)
        let socket = DirectorySocket()
        let (store, _) = try await connectedInbox(socket, drafts: drafts, cacheDirectory: directory.appendingPathComponent("timelines"))
        try store.apply(PeerWireFrame.decode(from: Data(snapshot.utf8)))
        let item = try XCTUnwrap(store.sessions["pc"]?.first)
        let fromPC = PeerSessionID(peerID: "pc", sessionID: "s")
        let fromOwner = PeerSessionID(peerID: "owner", sessionID: "s")
        store.timelineCache.writer(peerID: "pc", sessionID: "s")(timelineSnapshot())
        store.timelineCache.writer(peerID: "owner", sessionID: "s")(timelineSnapshot())
        drafts.setSessionText("PC の下書き", key: fromPC)
        drafts.setSessionText("別の PC の下書き", key: fromOwner)
        drafts.flushNow()
        let deleted = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"session_deleted","session_id":"s"}}"#
        try store.apply(PeerWireFrame.decode(from: Data(deleted.utf8)))
        XCTAssertNil(drafts.sessionDraft(key: fromPC))
        XCTAssertNotNil(drafts.sessionDraft(key: fromOwner))
        XCTAssertNil(store.timelineCache.load(peerID: "pc", sessionID: "s"))
        XCTAssertNotNil(store.timelineCache.load(peerID: "owner", sessionID: "s"))
        try store.apply(PeerWireFrame.decode(from: Data(snapshot.utf8)))
        store.timelineCache.writer(peerID: "pc", sessionID: "s")(timelineSnapshot())
        drafts.setSessionText("RPC で削除", key: fromPC)
        await socket.setResults(["session.delete": .object(["deleted": .bool(true)])])
        try await store.delete(item, peerID: "pc")
        XCTAssertNil(drafts.sessionDraft(key: fromPC))
        XCTAssertNotNil(drafts.sessionDraft(key: fromOwner))
        XCTAssertNil(store.timelineCache.load(peerID: "pc", sessionID: "s"))
        XCTAssertNotNil(store.timelineCache.load(peerID: "owner", sessionID: "s"))

        await store.leave()
        XCTAssertFalse(store.joined)
        XCTAssertNil(drafts.sessionDraft(key: fromOwner))
        XCTAssertTrue(try FileManager.default.contentsOfDirectory(atPath: directory.path).isEmpty)
    }

    func testInboxClearsResolvedAndSecretDraftsAndRejectsStaleEdits() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let drafts = ViewerDraftStore(storageDirectory: directory)
        let socket = DirectorySocket()
        let (store, _) = try await connectedInbox(socket, drafts: drafts)
        func update(_ item: String) throws {
            let event = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"attention_updated","item":\#(item)}}"#
            try store.apply(PeerWireFrame.decode(from: Data(event.utf8)))
        }
        let session = PeerSessionID(peerID: "pc", sessionID: "s")
        drafts.setSessionText("残す本文", key: session)
        let normal = inboxItem("a", "pending").replacingOccurrences(of: "tool_approval", with: "clarification_question")
        let secretInput = #"{"attention_id":"a","workspace_id":"w","session_id":"s","kind":"secret_input","status":"pending","title":"秘密質問の識別用文字列","options":[],"blocked_downstream_count":0,"created_at_ms":1}"#
        let localOnly = normal.replacingOccurrences(of: #""options":[]"#,
            with: #""options":[],"payload_json":"{\"is_secret\":true,\"question\":\"秘密質問の識別用文字列\"}""#)
        for changed in [secretInput, localOnly, inboxItem("a", "resolved")] {
            try update(normal)
            let previous = try XCTUnwrap(store.inboxItems().first)
            store.editAttentionDraft(previous) { $0.other[0] = "削除される通常回答" }
            drafts.flushNow()
            XCTAssertNotNil(drafts.attentionDraft(id: previous.id))

            try update(changed)
            XCTAssertNil(drafts.attentionDraft(id: previous.id))
            if let current = store.inboxItems().first {
                store.editAttentionDraft(current) { $0.other[0] = "保存禁止の入力" }
            }
            store.editAttentionDraft(previous) { $0.other[0] = "古いカードの入力" }
            drafts.flushNow()
            let files = try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
            let json = try String(contentsOf: XCTUnwrap(files.first), encoding: .utf8)
            XCTAssertTrue(json.contains("残す本文"))
            for value in ["削除される通常回答", "秘密質問の識別用文字列", "保存禁止の入力", "古いカードの入力",
                          "secret_input", "is_secret"] {
                XCTAssertFalse(json.contains(value))
            }
        }

        try update(normal)
        let pending = try XCTUnwrap(store.inboxItems().first)
        store.editAttentionDraft(pending) { $0.other[0] = "送信する回答" }
        let reply = #"{"item":\#(inboxItem("a", "resolved"))}"#
        await socket.setResults(["attention.resolve": try JSONDecoder().decode(PeerJSON.self, from: Data(reply.utf8))])
        try await store.respond(pending, decision: .textResponse("送信する回答"))
        XCTAssertNil(drafts.attentionDraft(id: pending.id))
        await store.leave()
    }

    func testSnapshotRestoresHistoryOnlyWhileAllIsVisible() async throws {
        let socket = DirectorySocket()
        let (store, client) = try await connectedInbox(socket)
        let history = #"{"items":[\#(inboxItem("past", "resolved"))]}"#
        await socket.setInboxHistory(try JSONDecoder().decode(PeerJSON.self, from: Data(history.utf8)))
        store.inboxHistoryVisible = true
        await store.refreshAttentions(includeHistory: true)
        XCTAssertEqual(store.inboxItems(includeHistory: true).count, 2)
        let frame = try JSONDecoder().decode(PeerWireFrame.self, from: Data(snapshot.utf8))
        try store.apply(frame)
        try await waitUntil { store.inboxItems(includeHistory: true).count == 2 }
        XCTAssertEqual(store.pendingAttentions.map(\.item.attentionID), ["a"])
        store.inboxHistoryVisible = false
        try store.apply(frame)
        XCTAssertTrue(store.inboxItems(includeHistory: true).isEmpty)
        await client.disconnect()
    }

    func testHistoryMergesUpdatesAndNewItemsDuringFetch() async throws {
        let socket = DirectorySocket()
        let (store, client) = try await connectedInbox(socket)
        let history = #"{"items":[\#(inboxItem("past", "resolved")),\#(inboxItem("a", "pending"))]}"#
        let events = try [inboxItem("a", "resolved"), inboxItem("new", "pending")].map { item in
            let json = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"attention_updated","item":\#(item)}}"#
            return try JSONDecoder().decode(PeerWireFrame.self, from: Data(json.utf8))
        }
        await socket.setInboxHistory(try JSONDecoder().decode(PeerJSON.self, from: Data(history.utf8))) {
            for event in events { try store.apply(event) }
        }
        await store.refreshAttentions(includeHistory: true)
        let all = store.inboxItems(includeHistory: true)
        XCTAssertEqual(all.map(\.item.attentionID).sorted(), ["a", "new", "past"])
        XCTAssertEqual(all.first { $0.item.attentionID == "a" }?.item.status, .resolved)
        XCTAssertEqual(store.pendingAttentions.map(\.item.attentionID), ["new"])
        await client.disconnect()
    }

    func testAllowedRPCRequestsAndResponses() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        let json = """
        {
          "workspace.list":{"workspaces":[]}, "session.list":{"sessions":[]},
          "session.events":{"events":[],"has_more":false}, "session.search":{"hits":[]},
          "session.create":\(session), "session.update":\(session),
          "session.send_turn":{"turn_id":"t","accepted_seq_id":1},
          "session.steer":{"turn_id":"t","accepted_seq_id":2,"delivery":"steered"},
          "session.cancel_turn":{"cancelled":true}, "session.stop":{"stopped":true},
          "session.restart":{"session":\(session),"restarted_runtime":true},
          "session.delete":{"deleted":true}, "session.set_completed":{"session":\(session)},
          "session.stage_attachment":{"attachment_id":"a","kind":"text_file","display_name":"f","staged_path":"f","byte_length":1},
          "worktree.list":{"worktrees":[]},
          "worktree.create":{"path":"p","is_main":false,"is_bare":false,"is_detached":false},
          "worktree.remove":{"removed":true},
          "worktree.diff":{"worktree_path":"p","staged":false,"diff_text":"","truncated":false,"total_bytes":0,"files":[]},
          "workspace.search_files":{"files":[],"truncated":false}, "workspace.list_skills":{"skills":[]},
          "fs.preview_image":{"mime_type":"image/png","byte_length":1,"data_base64":"AA=="},
          "fs.read_file":{"resolved_path":"p","relative_path":"p","root_path":"r","file_name":"p","byte_length":1,"is_binary":false,"truncated":false,"content_kind":"utf8_text","content":"a"},
          "fs.list_dir":{"root_path":"r","current_path":"r","relative_path":"","entries":[],"truncated":false},
          "attention.list":{"items":[]},
          "attention.resolve":{"item":{"attention_id":"a","workspace_id":"w","session_id":"s","kind":"tool_approval","status":"resolved","title":"a","options":[],"blocked_downstream_count":0,"created_at_ms":1}},
          "attention.dismiss":{"item":{"attention_id":"a","workspace_id":"w","session_id":"s","kind":"tool_approval","status":"dismissed","title":"a","options":[],"blocked_downstream_count":0,"created_at_ms":1}},
          "driver.list":{"drivers":[]}
        }
        """
        let results = try JSONDecoder().decode([String: PeerJSON].self, from: Data(json.utf8))
        await socket.setResults(results)
        _ = try await client.workspaces(peerID: "pc")
        _ = try await client.sessions(workspaceID: "w", peerID: "pc")
        _ = try await client.sessionEvents(targetPeerId: "pc", sessionId: "s")
        _ = try await client.searchSessions(workspaceID: "w", query: "q", peerID: "pc")
        _ = try await client.createSession(SessionCreateParams(driverID: "d"), peerID: "pc")
        _ = try await client.updateSession(SessionUpdateParams(sessionID: "s"), peerID: "pc")
        _ = try await client.sendTurn(sessionID: "s", prompt: "p", peerID: "pc")
        _ = try await client.steer(sessionID: "s", prompt: "p", peerID: "pc")
        _ = try await client.cancelTurn(sessionID: "s", peerID: "pc")
        _ = try await client.stopSession(sessionID: "s", peerID: "pc")
        _ = try await client.restartSession(sessionID: "s", peerID: "pc")
        _ = try await client.deleteSession(sessionID: "s", peerID: "pc")
        _ = try await client.setSessionCompleted(sessionID: "s", completed: true, peerID: "pc")
        _ = try await client.stageAttachment(sessionID: "s", fileName: "f", dataBase64: "AA==", peerID: "pc")
        _ = try await client.listWorktrees(workspaceID: "w", peerID: "pc")
        _ = try await client.createWorktree(workspaceID: "w", branch: "b", peerID: "pc")
        _ = try await client.removeWorktree(workspaceID: "w", path: "p", peerID: "pc")
        _ = try await client.worktreeDiff(workspaceID: "w", peerID: "pc")
        _ = try await client.searchFiles(workspaceID: "w", query: "q", peerID: "pc")
        _ = try await client.listSkills(workspaceID: "w", peerID: "pc")
        _ = try await client.previewImage(workspaceID: "w", path: "p", peerID: "pc")
        _ = try await client.readFile(workspaceID: "w", path: "p", peerID: "pc")
        _ = try await client.listDirectory(workspaceID: "w", peerID: "pc")
        _ = try await client.listAttentions(peerID: "pc")
        _ = try await client.resolveAttention(attentionID: "a", decision: .approve, peerID: "pc")
        _ = try await client.dismissAttention(attentionID: "a", peerID: "pc")
        _ = try await client.listDrivers(peerID: "pc")
        let requests = await socket.requests
        XCTAssertEqual(Set(requests), Set(results.keys.map { "pc/" + $0 }))
        XCTAssertEqual(requests.count, 27)
        let params = await socket.rpcParams
        let expectedJSON = """
        {
          "workspace.list":{}, "session.list":{"workspace_id":"w"},
          "session.events":{"session_id":"s","tail_items":8}, "session.search":{"workspace_id":"w","query":"q"},
          "session.create":{"driver_id":"d"},
          "session.update":{"session_id":"s","update_project":false,"update_model":false,"update_reasoning_effort":false},
          "session.send_turn":{"session_id":"s","prompt":"p"}, "session.steer":{"session_id":"s","prompt":"p"},
          "session.cancel_turn":{"session_id":"s"}, "session.stop":{"session_id":"s"}, "session.restart":{"session_id":"s"},
          "session.delete":{"session_id":"s","force_stop":false}, "session.set_completed":{"session_id":"s","completed":true},
          "session.stage_attachment":{"session_id":"s","file_name":"f","data_base64":"AA=="},
          "worktree.list":{"workspace_id":"w"}, "worktree.create":{"workspace_id":"w","branch":"b","create_branch":false},
          "worktree.remove":{"workspace_id":"w","worktree_path":"p","force":false},
          "worktree.diff":{"workspace_id":"w","staged":false}, "workspace.search_files":{"workspace_id":"w","query":"q"},
          "workspace.list_skills":{"workspace_id":"w"}, "fs.preview_image":{"workspace_id":"w","path":"p"},
          "fs.read_file":{"workspace_id":"w","path":"p","include_binary_base64":false},
          "fs.list_dir":{"workspace_id":"w","include_hidden":false}, "attention.list":{},
          "attention.resolve":{"attention_id":"a","decision":{"kind":"approve"}},
          "attention.dismiss":{"attention_id":"a"}, "driver.list":{}
        }
        """
        XCTAssertEqual(params, try JSONDecoder().decode([String: PeerJSON].self, from: Data(expectedJSON.utf8)))
        let text = try await client.filePreview(workspaceID: "w", path: "a.txt", peerID: "pc")
        XCTAssertEqual(text, .text("a", truncated: false))
        let textParams = await socket.rpcParams["fs.read_file"]
        XCTAssertEqual(textParams, .object(["workspace_id": .string("w"), "path": .string("a.txt"),
                                            "include_binary_base64": .bool(false), "max_bytes": .integer(2_097_152)]))
        _ = try await client.filePreview(workspaceID: "w", sessionID: "s", path: "clip.mov", peerID: "pc")
        _ = try await client.filePreview(workspaceID: "w", sessionID: "s", path: "photo.png", peerID: "pc")
        let media = await socket.rpcParams
        XCTAssertEqual(media["fs.read_file"], .object(["workspace_id": .string("w"), "session_id": .string("s"),
                                                       "path": .string("clip.mov"), "include_binary_base64": .bool(true),
                                                       "max_bytes": .integer(3_000_000)]))
        XCTAssertEqual(media["fs.preview_image"], .object(["workspace_id": .string("w"), "session_id": .string("s"),
                                                           "path": .string("photo.png")]))
        await store.leave()
    }

    func testMemberStagesThreeMBWithSlashHeavyBase64() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        XCTAssertTrue(store.canEdit)
        await socket.setResults(["session.stage_attachment": .object([
            "attachment_id": .string("a"), "kind": .string("binary_file"), "display_name": .string("test.bin"),
            "staged_path": .string("test.bin"), "byte_length": .unsigned(3_000_000)
        ])])
        let oversized = Data(repeating: 255, count: 3_000_001)
        do {
            _ = try await client.stageAttachment(sessionID: "s", fileName: "test.bin",
                                                 dataBase64: oversized.base64EncodedString(), peerID: "pc")
            XCTFail("3,000,001 バイトの添付は送信前に拒否する必要があります")
        } catch AttachmentLimit.AttachmentError.tooLarge {}
        let requests = await socket.requests
        XCTAssertTrue(requests.isEmpty)
        let data = Data(repeating: 255, count: AttachmentLimit.bytes)
        let item = try await store.memberClient().stageAttachment(sessionID: "s", fileName: "test.bin",
                                                                 dataBase64: data.base64EncodedString(), peerID: "pc")
        XCTAssertEqual(item.byteLength, 3_000_000)
        let sent = await socket.requests
        XCTAssertTrue(sent.contains("pc/session.stage_attachment"))
        await store.leave()
    }

    func testOversizedRPCDoesNotSendOrDisconnect() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
        let store = PeerDirectoryStore(client: client)
        await store.join(inviteURI: invite(), displayName: "iOS")
        try await waitUntil { store.connected }
        do {
            _ = try await client.sendTurn(sessionID: "s", prompt: String(repeating: "A", count: 4 * 1024 * 1024), peerID: "pc")
            XCTFail("上限を超えるフレームは拒否する必要があります")
        } catch PeerClientError.frameTooLarge {}
        let sent = await socket.requests
        XCTAssertTrue(sent.isEmpty)
        let state = await client.state
        XCTAssertEqual(state, .connected)
        _ = try await client.workspaces(peerID: "pc")
        let after = await socket.requests
        XCTAssertEqual(after, ["pc/workspace.list"])
        await store.leave()
    }

    func testUnsupportedMemberHubShowsUpdateMessage() async throws {
        let tokens = InMemoryPeerTokenStore()
        let connections = TestConnectionStore()
        let transport = TestTransport(closeCode: 1006, clientOnlyMember: false)
        await tokens.save("token", for: "group")
        await connections.save(PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                              candidateURLs: ["https://example.test"], httpsRequired: true, role: .member))
        let store = PeerDirectoryStore(client: PeerClient(store: tokens, connections: connections, transport: transport))
        await store.restore()
        try await waitUntil { store.status == .reconnecting(1) }
        XCTAssertTrue(store.message?.contains("更新") == true)
        let sockets = await transport.sockets
        XCTAssertTrue(sockets.isEmpty)
        await store.leave()
    }

    func testTimelineCacheEvictsLeastRecentlyOpenedSession() {
        let store = PeerDirectoryStore(client: PeerClient(store: InMemoryPeerTokenStore()))
        func open(_ id: Int) -> SessionTimelineStore {
            store.openTimeline(peerID: "pc", sessionID: String(id))
        }
        weak var first = open(0)
        let second = open(1)
        for id in 2..<20 { _ = open(id) }
        XCTAssertTrue(first === open(0))
        _ = open(20)
        XCTAssertFalse(second === open(1))
        XCTAssertTrue(first === open(0))
    }
    func testConnectedTimelineUsesSelectedPeerAndReceivesFrames() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client)
        let timeline = store.openTimeline(peerID: "pc", sessionID: "s")
        store.setActiveSession(PeerSessionID(peerID: "pc", sessionID: "s"))
        await store.join(inviteURI: invite(), displayName: "閲覧")
        try await waitForCondition { timeline.revision == 1 }
        await socket.push(members)
        let other = store.openTimeline(peerID: "pc", sessionID: "other")
        await socket.push("""
        {"kind":"local_event","peer_id":"pc","event":{"event_kind":"agent_event","session_id":"s",
         "event":{"kind":"text_delta","turn_id":"t","delta":"受信"}}}
        """)
        try await waitUntil { timeline.items.last?.text == "受信" }
        XCTAssertTrue(other.items.isEmpty)
        XCTAssertTrue(timeline === store.openTimeline(peerID: "pc", sessionID: "s"))
        _ = try await client.sessionEvents(targetPeerId: "pc", sessionId: "s", beforeSeqId: 20)
        let requests = await socket.requests
        let params = await socket.eventParams
        XCTAssertEqual(requests, ["pc/session.events", "pc/session.events"])
        XCTAssertEqual(params, [
            .object(["session_id": .string("s"), "tail_items": .integer(8)]),
            .object(["session_id": .string("s"), "tail_items": .integer(8), "before_seq_id": .integer(20)])
        ])
        await store.leave()
        XCTAssertFalse(timeline === store.openTimeline(peerID: "pc", sessionID: "s"))
    }

    func testSnapshotDoesNotRefreshInactiveTimelines() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client)
        let pcTimeline = store.openTimeline(peerID: "pc", sessionID: "s")
        let ownerTimeline = store.openTimeline(peerID: "owner", sessionID: "s")
        store.setActiveSession(PeerSessionID(peerID: "pc", sessionID: "s"))
        await store.join(inviteURI: invite(), displayName: "閲覧")
        try await waitForCondition { pcTimeline.revision == 1 }
        try store.apply(PeerWireFrame.decode(from: Data(members.utf8)))
        try store.apply(PeerWireFrame.decode(from: Data(snapshot.utf8)))
        XCTAssertEqual(ownerTimeline.revision, 0)
        await store.leave()
    }

    func testPrefetchIsSerialAndUsesServerTimestampAndCursor() async throws {
        let socket = DirectorySocket()
        await socket.setResults(["session.events": .object(["events": .array([]), "has_more": .bool(false),
                                                           "next_after_seq_id": .integer(20)])])
        await socket.holdEvents(for: "running")
        await socket.holdEvents(for: "recent")
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = try await connectedDirectory(socket, cacheDirectory: directory)
        let fresh = timelineSnapshot(serverUpdatedAtMs: 90)
        store.timelineCache.writer(peerID: "pc", sessionID: "fresh")(fresh)
        store.timelineCache.writer(peerID: "pc", sessionID: "recent")(timelineSnapshot(serverUpdatedAtMs: 20))
        try store.apply(prefetchSnapshot())
        store.setActiveSession(PeerSessionID(peerID: "pc", sessionID: "s"))
        try await waitForCondition { await socket.eventParams.count >= 2 }
        let first = await socket.eventParams
        XCTAssertEqual(first, [
            .object(["session_id": .string("s"), "tail_items": .integer(8)]),
            .object(["session_id": .string("running"), "tail_items": .integer(2)]),
        ])
        XCTAssertNil(store.timelineCache.load(peerID: "pc", sessionID: "running"))
        await socket.releaseEvents(for: "running")
        try await waitForCondition { await socket.eventParams.count >= 3 }
        XCTAssertEqual(store.timelineCache.load(peerID: "pc", sessionID: "running")?.serverUpdatedAtMs, 10)
        let second = await socket.eventParams
        XCTAssertEqual(second.last, .object(["session_id": .string("recent"), "after_seq_id": .integer(10)]))
        await socket.releaseEvents(for: "recent")
        try await waitForCondition {
            store.timelineCache.load(peerID: "pc", sessionID: "recent")?.serverUpdatedAtMs == 80
        }
        let all = await socket.eventParams
        XCTAssertEqual(all.count, 3)
        XCTAssertEqual(store.timelineCache.load(peerID: "pc", sessionID: "fresh"), fresh)
        XCTAssertNil(store.timelineCache.load(peerID: "pc", sessionID: "older"))
        store.handleBackgroundEnter()
        for index in 0..<5 { _ = store.openTimeline(peerID: "pc", sessionID: "other-\(index)") }
        let restored = store.openTimeline(peerID: "pc", sessionID: "recent")
        XCTAssertEqual(restored.revision, 0)
        XCTAssertEqual(restored.items.map(\.text), ["保存済み"])
        XCTAssertFalse(restored.isLoading)
        await store.leave()
    }

    func testSwitchAndBackgroundCancelPrefetchImmediately() async throws {
        for background in [false, true] {
            let socket = DirectorySocket()
            await socket.holdEvents(for: "running")
            await socket.holdEvents(for: "s2")
            let directory = temporaryTimelineDirectory()
            defer { try? FileManager.default.removeItem(at: directory) }
            let store = try await connectedDirectory(socket, cacheDirectory: directory)
            try store.apply(prefetchSnapshot())
            store.setActiveSession(PeerSessionID(peerID: "pc", sessionID: "s"))
            try await waitForCondition { await socket.eventParams.count >= 2 }
            let prefetch = store.openTimeline(peerID: "pc", sessionID: "running")
            XCTAssertTrue(prefetch.isLoading)
            if background {
                store.handleBackgroundEnter()
            } else {
                store.setActiveSession(PeerSessionID(peerID: "pc", sessionID: "s2"))
            }
            XCTAssertFalse(prefetch.isLoading)
            XCTAssertFalse(prefetch.isResyncing)
            await socket.releaseEvents(for: "running")
            await store.leave()
            XCTAssertEqual(prefetch.revision, 0)
            XCTAssertFalse(FileManager.default.fileExists(atPath: directory.path))
        }
    }

    func testTimelineCacheIsRemovedOnDeletionRoleChangeAndLeave() async throws {
        let socket = DirectorySocket()
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client, cacheDirectory: directory, snapshotFallbackNanoseconds: 60_000_000_000)
        await store.join(inviteURI: invite(), displayName: "端末")
        try await waitForCondition { store.connected }
        try store.apply(PeerWireFrame.decode(from: Data(members.utf8)))
        let beforeDelete = store.timelineCache.writer(peerID: "pc", sessionID: "s")
        beforeDelete(timelineSnapshot())
        let timeline = store.openTimeline(peerID: "pc", sessionID: "s")
        XCTAssertFalse(timeline.items.isEmpty)
        let deletion = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"session_deleted","session_id":"s"}}"#
        try store.apply(PeerWireFrame.decode(from: Data(deletion.utf8)))
        beforeDelete(timelineSnapshot())
        XCTAssertTrue(timeline.items.isEmpty)
        XCTAssertNil(store.timelineCache.load(peerID: "pc", sessionID: "s"))

        let previousRole = store.timelineCache.writer(peerID: "pc", sessionID: "another")
        previousRole(timelineSnapshot())
        let group = try XCTUnwrap(store.drafts.scopeID)
        let connection = await client.connection
        let selfPeer = try XCTUnwrap(connection?.peerID)
        let changed = #"{"kind":"members_sync","group":{"name":"Group"},"members":[{"peer_id":"\#(selfPeer)","display_name":"Self","role":"member","status":"online","is_self":true,"workspace_count":0,"session_count":0}]}"#
        await socket.push(changed)
        try await waitForCondition { store.role == .member }
        XCTAssertEqual(store.role, .member)
        let changedConnection = await client.connection
        XCTAssertEqual(changedConnection?.role, .member)
        XCTAssertEqual(store.drafts.scopeID, group)
        previousRole(timelineSnapshot())
        XCTAssertNil(store.timelineCache.load(peerID: "pc", sessionID: "another"))
        XCTAssertFalse(FileManager.default.fileExists(atPath: directory.path))

        let currentRole = store.timelineCache.writer(peerID: "pc", sessionID: "another")
        currentRole(timelineSnapshot())
        XCTAssertTrue(FileManager.default.fileExists(atPath: directory.path))
        await store.leave()
        currentRole(timelineSnapshot())
        XCTAssertFalse(FileManager.default.fileExists(atPath: directory.path))
    }

    private func prefetchSnapshot() throws -> PeerWireFrame {
        let original = try JSONDecoder().decode([String: PeerJSON].self, from: Data(session.utf8))
        let sessions: [PeerJSON] = [("s", "idle", 100), ("running", "running", 10), ("fresh", "idle", 90),
                                    ("recent", "idle", 80), ("older", "idle", 70)].map { id, status, updated in
            var fields = original
            fields["session_id"] = .string(id)
            fields["status"] = .string(status)
            fields["updated_at_ms"] = .integer(Int64(updated))
            return .object(fields)
        }
        var fields = try PeerWireFrame.decode(from: Data(snapshot.utf8)).fields
        fields["sessions"] = .array(sessions)
        return PeerWireFrame(fields: fields)
    }

    func testMissingEmptyBrokenAndIncompleteSnapshotsUseDirectoryRPCs() async throws {
        let empty = #"{"kind":"snapshot","peer_id":"pc","peer_name":"子","workspaces":[],"sessions":[]}"#
        let broken = #"{"kind":"snapshot","peer_id":"pc","peer_name":"子","sessions":false}"#
        let incomplete = snapshot.replacingOccurrences(of: "[\(session)]", with: "[]")
        let snapshots: [String?] = [nil, empty, broken, incomplete]
        for frame in snapshots {
            let socket = DirectorySocket()
            await socket.setResults(try directoryResults())
            let store = try await connectedDirectory(socket, delay: frame == nil ? 0 : 60_000_000_000)
            if let frame { try store.apply(PeerWireFrame.decode(from: Data(frame.utf8))) }
            try await waitForCondition {
                let count = await socket.requests.count
                return count == 2 && store.sessions["pc"]?.first?.title == "初期"
                    && store.workspaces["pc"]?.first?.name == "開発"
            }
            let requests = await socket.requests.sorted()
            XCTAssertEqual(requests, ["pc/session.list", "pc/workspace.list"])
            await store.leave()
        }
    }

    func testWorkspaceFailureDoesNotBlockSessions() async throws {
        let socket = DirectorySocket()
        await socket.setResults(try directoryResults())
        await socket.setFailure(JsonRpcError(code: "response_too_large", message: "応答サイズ超過"),
                                method: "workspace.list")
        let store = try await connectedDirectory(socket)
        await store.refresh()
        XCTAssertNil(store.workspaces["pc"])
        XCTAssertEqual(store.sessions["pc"]?.first?.title, "初期")
        await store.leave()
    }

    func testSessionListIsAppliedWhileWorkspaceRequestIsPending() async throws {
        let socket = DirectorySocket()
        await socket.ignore("workspace.list")
        await socket.setResults(try directoryResults())
        let store = try await connectedDirectory(socket, delay: 0)
        try await waitForCondition { store.sessions["pc"]?.first?.title == "初期" }
        XCTAssertNil(store.workspaces["pc"])
        await store.leave()
    }

    func testSessionListIsFetchedAgainAfterConcurrentUpdate() async throws {
        let socket = DirectorySocket()
        await socket.setResults(try directoryResults())
        let store = try await connectedDirectory(socket)
        let changed = session.replacingOccurrences(of: "初期", with: "差分")
        let event = try PeerWireFrame.decode(from: Data(
            #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"session_updated","session":\#(changed)}}"#.utf8
        ))
        let refreshed = try directoryResults(title: "追従")
        await socket.beforeFirstSessionList {
            try store.apply(event)
            await socket.setResults(refreshed)
        }
        await store.refresh()

        let requests = await socket.requests.filter { $0 == "pc/session.list" }
        XCTAssertEqual(requests.count, 2)
        XCTAssertEqual(store.sessions["pc"]?.first?.title, "追従")
        await store.leave()
    }

    func testManualRefreshWaitsForConnectionAndRunsOnce() async throws {
        let gate = AsyncStream<Void>.makeStream()
        defer { gate.continuation.finish() }
        let socket = DirectorySocket(pingGate: gate.stream)
        await socket.setResults(try directoryResults())
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client, snapshotFallbackNanoseconds: 60_000_000_000)
        await store.join(inviteURI: invite(), displayName: "閲覧")
        XCTAssertEqual(store.status, .connecting)
        try store.apply(PeerWireFrame.decode(from: Data(members.utf8)))

        await store.refresh()
        await store.refresh()
        XCTAssertTrue(store.pendingManualRefresh)
        let before = await socket.requests
        XCTAssertTrue(before.isEmpty)

        gate.continuation.yield(())
        try await waitForCondition { store.sessions["pc"] != nil && store.workspaces["pc"] != nil }
        XCTAssertFalse(store.pendingManualRefresh)
        let after = await socket.requests.sorted()
        XCTAssertEqual(after, ["pc/session.list", "pc/workspace.list"])
        await store.leave()
    }

    func testBackgroundRetainsActiveTimelineAndReconnectsItOnce() async throws {
        let gate = AsyncStream<Void>.makeStream()
        defer { gate.continuation.finish() }
        let first = DirectorySocket()
        let second = DirectorySocket(pingGate: gate.stream)
        let transport = DirectoryReconnectTransport(first: first, second: second)
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport)
        let draftDirectory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: draftDirectory) }
        let store = PeerDirectoryStore(client: client, drafts: ViewerDraftStore(storageDirectory: draftDirectory),
                                       snapshotFallbackNanoseconds: 60_000_000_000)
        let active = PeerSessionID(peerID: "pc", sessionID: "s")
        let timeline = store.openTimeline(peerID: active.peerID, sessionID: active.sessionID)
        store.setActiveSession(active)
        await store.join(inviteURI: invite(), displayName: "閲覧")
        try await waitForCondition { timeline.revision == 1 }
        try store.apply(PeerWireFrame.decode(from: Data(members.utf8)))
        try store.apply(PeerWireFrame.decode(from: Data(snapshot.utf8)))
        let liveEvent = #"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"agent_event","session_id":"s","seq_id":1,"event":{"kind":"text_delta","turn_id":"t","delta":"受信"}}}"#
        try store.apply(PeerWireFrame.decode(from: Data(liveEvent.utf8)))
        store.drafts.setSessionText("下書き", key: active)
        weak var oldest = store.openTimeline(peerID: "pc", sessionID: "1")
        for id in 2...15 { _ = store.openTimeline(peerID: "pc", sessionID: String(id)) }
        let recent = (16...19).map { store.openTimeline(peerID: "pc", sessionID: String($0)) }

        store.handleBackgroundEnter()
        XCTAssertTrue(store.isBackgroundSuspended)
        XCTAssertFalse(store.connected)
        XCTAssertTrue(store.joined)
        XCTAssertEqual(store.sessions["pc"]?.first?.sessionID, "s")
        XCTAssertEqual(timeline.items.last?.text, "受信")
        XCTAssertNotNil(store.drafts.sessionDraft(key: active))
        XCTAssertNil(oldest)
        XCTAssertTrue(timeline === store.openTimeline(peerID: "pc", sessionID: "s"))
        for (index, cached) in recent.enumerated() {
            XCTAssertTrue(cached === store.openTimeline(peerID: "pc", sessionID: String(16 + index)))
        }
        await store.handleNetworkChange()
        let suspendedCount = await transport.socketCount
        XCTAssertEqual(suspendedCount, 1)

        let resume = Task { await store.handleForegroundReturn() }
        try await waitForCondition { store.status == .connecting }
        await store.handleNetworkChange()
        await store.handleForegroundReturn()
        gate.continuation.yield(())
        await resume.value
        try await waitForCondition { timeline.revision == 3 }
        XCTAssertEqual(store.connectionEpoch, 2)
        let sockets = await transport.socketCount
        let requests = await second.requests
        XCTAssertEqual(sockets, 2)
        XCTAssertEqual(requests, ["pc/session.events"])
        XCTAssertEqual(timeline.items.last?.text, "受信")
        XCTAssertTrue(recent.allSatisfy { $0.revision == 0 })
        await store.leave()
    }

    private func connectedDirectory(_ socket: DirectorySocket, delay: UInt64 = 60_000_000_000,
                                    cacheDirectory: URL? = nil) async throws -> PeerDirectoryStore {
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client, cacheDirectory: cacheDirectory, snapshotFallbackNanoseconds: delay)
        await store.join(inviteURI: invite(), displayName: "閲覧")
        try await waitForCondition { store.connected }
        try store.apply(PeerWireFrame.decode(from: Data(members.utf8)))
        return store
    }

    private func directoryResults(title: String = "初期") throws -> [String: PeerJSON] {
        let fields = try PeerWireFrame.decode(from: Data(snapshot.utf8)).fields
        let item = try JSONDecoder().decode(PeerJSON.self, from: Data(session.replacingOccurrences(of: "初期", with: title).utf8))
        return [
            "workspace.list": .object(["workspaces": try XCTUnwrap(fields["workspaces"])]),
            "session.list": .object(["sessions": .array([item])])
        ]
    }

    func testRestoreRefreshAndLeave() async throws {
        let suite = UUID().uuidString
        defer { UserDefaults.standard.removePersistentDomain(forName: suite) }
        let connections = UserDefaultsPeerConnectionStore(suiteName: suite)
        let tokens = InMemoryPeerTokenStore()
        let socket = DirectorySocket()
        let transport = TestTransport(activeSocket: socket)
        let client = PeerClient(store: tokens, connections: connections, transport: transport)
        _ = try await client.join(invite: PeerInvite(uri: invite()), peerID: "viewer", displayName: "閲覧")
        let restored = PeerClient(store: tokens, connections: UserDefaultsPeerConnectionStore(suiteName: suite),
                                  transport: transport)
        let store = PeerDirectoryStore(client: restored)
        await store.restore()
        try await waitUntil { store.connected }
        XCTAssertEqual(store.status, .connected(https: true))
        XCTAssertEqual(store.ownerName, "Owner")
        await socket.push(members)
        await socket.push(snapshot)
        try await waitUntil { store.sessions["pc"]?.count == 1 }
        await socket.push(#"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"workspaces_changed"}}"#)
        try await waitUntil { store.sessions["pc"]?.isEmpty == true && store.workspaces["pc"]?.isEmpty == true }
        let requests = await socket.requests
        XCTAssertEqual(requests.sorted(), ["pc/session.list", "pc/workspace.list"])
        await store.leave()
        XCTAssertEqual(store.status, .unjoined)
        XCTAssertTrue(store.members.isEmpty)
        let token = await tokens.token(for: "group")
        let saved = try await connections.load(groupID: "group")
        XCTAssertNil(token)
        XCTAssertNil(saved)
        try await connections.save(PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "viewer",
                                                  candidateURLs: ["https://example.test"], httpsRequired: true))
        await store.restore()
        XCTAssertFalse(store.joined)
        let sockets = await transport.sockets
        XCTAssertEqual(sockets.count, 1)
    }

    func testRevocationClearsDirectoryAndCredentials() async throws {
        try await checkRevocation(reconnecting: false)
        try await checkRevocation(reconnecting: true)
    }

    private func checkRevocation(reconnecting: Bool) async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let drafts = ViewerDraftStore(storageDirectory: directory)
        let timelines = directory.appendingPathComponent("timelines")
        let tokens = InMemoryPeerTokenStore()
        let connections = TestConnectionStore()
        let socket = DirectorySocket()
        let store = PeerDirectoryStore(client: PeerClient(store: tokens, connections: connections,
                                                          transport: TestTransport(activeSocket: socket)), drafts: drafts,
                                       cacheDirectory: timelines)
        await store.join(inviteURI: invite("http://192.168.1.4"), displayName: "閲覧")
        await socket.push(members)
        await socket.push(snapshot)
        try await waitUntil { store.sessions["pc"]?.count == 1 }
        XCTAssertEqual(store.status, .connected(https: false))
        let key = PeerSessionID(peerID: "pc", sessionID: "s")
        let write = store.timelineCache.writer(peerID: key.peerID, sessionID: key.sessionID)
        write(timelineSnapshot())
        XCTAssertTrue(FileManager.default.fileExists(atPath: timelines.path))
        drafts.setSessionText("失効前の下書き", key: key)
        drafts.flushNow()
        if reconnecting {
            await store.reconnect()
        } else {
            await socket.close()
        }
        try await waitUntil { store.status == .revoked }
        await store.handleNetworkChange()
        XCTAssertEqual(store.status, .revoked)
        XCTAssertFalse(store.joined)
        XCTAssertTrue(store.members.isEmpty && store.workspaces.isEmpty && store.sessions.isEmpty)
        XCTAssertTrue(store.message?.contains("再参加") == true)
        XCTAssertNil(drafts.sessionDraft(key: key))
        write(timelineSnapshot())
        XCTAssertFalse(FileManager.default.fileExists(atPath: timelines.path))
        XCTAssertTrue(try FileManager.default.contentsOfDirectory(atPath: directory.path).isEmpty)
        let token = await tokens.token(for: "group")
        let saved = await connections.current()
        XCTAssertNil(token)
        XCTAssertNil(saved)
    }

    func testReconnectAndVerified401() async throws {
        for revoked in [false, true] {
            let connections = TestConnectionStore()
            let tokens = InMemoryPeerTokenStore()
            let transport = TestTransport(closeCode: 1006, socketStatus: 401,
                                          proofMode: revoked ? "valid" : "invalid", pingFails: true)
            let store = PeerDirectoryStore(client: PeerClient(store: tokens, connections: connections, transport: transport))
            await store.join(inviteURI: invite(), displayName: "閲覧")
            try await waitUntil { store.status == (revoked ? .revoked : .reconnecting(1)) }
            let token = await tokens.token(for: "group")
            let saved = await connections.current()
            XCTAssertEqual(token == nil, revoked)
            XCTAssertEqual(saved == nil, revoked)
            if !revoked {
                await store.reconnect()
                try await waitUntil { store.status == .reconnecting(1) }
                let attempts = await transport.sockets.count
                XCTAssertGreaterThanOrEqual(attempts, 2)
                await store.leave()
            }
        }
    }

    func testJoinErrors() async {
        let connections = TestConnectionStore()
        await connections.save(PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "viewer",
                                              candidateURLs: ["https://example.test"], httpsRequired: true))
        for (uri, transport, reason) in [
            ("invalid", TestTransport(), "URI"),
            (invite(), TestTransport(supported: false), "対応していません"),
            (invite(), TestTransport(role: "member"), "権限"),
            (invite(), TestTransport(joinStatus: 403), "権限"),
            (invite(), TestTransport(joinStatus: 401), "期限切れ"),
            (invite("http://192.168.1.4"), TestTransport(), "HTTPS"),
            (invite(), TestTransport(healthStatus: 503), "接続できません")
        ] {
            let store = PeerDirectoryStore(client: PeerClient(store: InMemoryPeerTokenStore(),
                                                              connections: connections, transport: transport))
            await store.join(inviteURI: uri, displayName: "閲覧")
            XCTAssertEqual(store.status, .error)
            XCTAssertFalse(store.joined)
            XCTAssertTrue(store.message?.contains(reason) == true)
        }
    }
}

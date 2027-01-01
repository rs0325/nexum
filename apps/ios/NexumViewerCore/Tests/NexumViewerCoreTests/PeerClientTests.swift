import Foundation
import XCTest
@testable import NexumViewerCore

actor TestConnectionStore: PeerConnectionStore {
    func current() -> PeerConnection? { values.values.first }
    var values: [String: PeerConnection] = [:]
    func load(groupID: String) -> PeerConnection? { values[groupID] }
    func save(_ connection: PeerConnection) { values[connection.groupID] = connection }
    func delete(groupID: String) { values.removeValue(forKey: groupID) }
    func hasHTTPSConnection() -> Bool { values.values.contains { $0.httpsRequired } }
}

private actor TestSocket: PeerSocket {
    let code: Int
    let status: Int?
    let proof: String?
    let pingFails: Bool
    init(code: Int, status: Int? = nil, proof: String? = nil, pingFails: Bool = false) {
        self.code = code
        self.status = status
        self.proof = proof
        self.pingFails = pingFails
    }
    func send(_ data: Data) async throws {}
    func receive() async throws -> Data { throw PeerClientError.disconnected }
    func ping() async throws { if pingFails { throw PeerClientError.disconnected } }
    func close() async {}
    func closeCode() async -> Int { code }
    func httpStatus() async -> Int? { status }
    func revocationProof() async -> String? { proof }
}

private actor BufferedSocket: PeerSocket {
    private var frames = [Data(#"{"kind":"members_sync"}"#.utf8), Data(#"{"kind":"snapshot"}"#.utf8)]
    private var pingWaiter: CheckedContinuation<Void, any Error>?
    private var receiveWaiter: CheckedContinuation<Data, any Error>?
    private var closed = false

    init(empty: Bool = false) { if empty { frames = [] } }

    func send(_ data: Data) async throws {}
    func receive() async throws -> Data {
        if !frames.isEmpty {
            let frame = frames.removeFirst()
            if frames.isEmpty { pingWaiter?.resume(); pingWaiter = nil }
            return frame
        }
        if closed { throw PeerClientError.disconnected }
        return try await withCheckedThrowingContinuation { receiveWaiter = $0 }
    }
    func ping() async throws {
        if closed { throw PeerClientError.disconnected }
        if frames.isEmpty { return }
        try await withCheckedThrowingContinuation { pingWaiter = $0 }
    }
    func close() async {
        closed = true
        pingWaiter?.resume(throwing: PeerClientError.disconnected)
        pingWaiter = nil
        receiveWaiter?.resume(throwing: PeerClientError.disconnected)
        receiveWaiter = nil
    }
    func closeCode() async -> Int { 1006 }
    func httpStatus() async -> Int? { nil }
    func revocationProof() async -> String? { nil }
}

actor TestTransport: PeerTransport {
    let clientOnlyMember: Bool?
    let activeSocket: (any PeerSocket)?
    let joinStatus: Int
    let role: String
    let supported: Bool
    let proofValid: Bool
    let closeCode: Int
    let healthStatus: Int
    let socketStatus: Int?
    let proofMode: String
    let pingFails: Bool
    var requests: [URLRequest] = []
    var sockets: [URLRequest] = []
    init(role: String = "viewer", supported: Bool = true, proofValid: Bool = true, closeCode: Int = 4401,
         healthStatus: Int = 200, socketStatus: Int? = nil, proofMode: String = "none", pingFails: Bool = false,
         activeSocket: (any PeerSocket)? = nil, joinStatus: Int = 200, clientOnlyMember: Bool? = nil) {
        self.clientOnlyMember = clientOnlyMember
        self.joinStatus = joinStatus
        self.activeSocket = activeSocket
        self.role = role
        self.supported = supported
        self.proofValid = proofValid
        self.closeCode = closeCode
        self.healthStatus = healthStatus
        self.socketStatus = socketStatus
        self.proofMode = proofMode
        self.pingFails = pingFails
    }
    func request(_ request: URLRequest) async throws -> (Data, Int) {
        requests.append(request)
        if request.url?.path == "/api/peer/health" {
            if healthStatus != 200 { return (Data(), healthStatus) }
            let nonce = request.value(forHTTPHeaderField: "x-nexum-peer-challenge") ?? ""
            var payload: [String: Any] = ["ok": true, "group_active": true, "supports_viewer_role": supported,
                                          "invite_proof": proofValid ? PeerTransportPolicy.inviteProof(code: "code", nonce: nonce) : "bad",
                                          "owner_proof": proofValid ? PeerTransportPolicy.ownerProof(groupID: "group", nonce: nonce) : "bad"]
            if let clientOnlyMember { payload["supports_client_only_member"] = clientOnlyMember }
            return (try JSONSerialization.data(withJSONObject: payload), 200)
        }
        let payload: [String: Any] = ["group_id": "group", "group_name": "Group", "owner_peer_id": "owner",
                                      "owner_display_name": "Owner", "peer_token": "token", "role": role,
                                      "members": [], "candidate_urls": []]
        return (try JSONSerialization.data(withJSONObject: payload), joinStatus)
    }
    func socket(_ request: URLRequest) async throws -> any PeerSocket {
        sockets.append(request)
        if let activeSocket { return activeSocket }
        let nonce = request.value(forHTTPHeaderField: "x-nexum-peer-challenge") ?? ""
        let proof = proofMode == "valid" ? PeerTransportPolicy.revokedProof(groupID: "group", nonce: nonce)
            : (proofMode == "invalid" ? "invalid" : nil)
        return TestSocket(code: closeCode, status: socketStatus, proof: proof, pingFails: pingFails)
    }
}

private actor ParallelTransport: PeerTransport {
    let base = TestTransport(activeSocket: BufferedSocket(empty: true))
    var cancelled = false
    func request(_ request: URLRequest) async throws -> (Data, Int) {
        if request.url?.host == "192.168.1.10" {
            do { try await Task.sleep(for: .seconds(30)) }
            catch { cancelled = true; throw error }
        }
        return try await base.request(request)
    }
    func socket(_ request: URLRequest) async throws -> any PeerSocket { try await base.socket(request) }
}

actor NetworkTestSocket: PeerSocket {
    enum PingMode: Equatable { case healthy, fail, hang }
    private let stream = AsyncStream<Data>.makeStream()
    private var waiter: CheckedContinuation<Void, any Error>?
    private var mode: PingMode = .healthy
    private(set) var pingCount = 0
    private(set) var closed = false
    func setMode(_ value: PingMode) { mode = value }
    func push(_ data: Data) { stream.continuation.yield(data) }
    func send(_ data: Data) async throws {}
    func receive() async throws -> Data {
        for await data in stream.stream { return data }
        throw PeerClientError.disconnected
    }
    func ping() async throws {
        pingCount += 1
        switch mode {
        case .healthy: return
        case .fail: throw PeerClientError.disconnected
        case .hang:
            if closed { throw PeerClientError.disconnected }
            try await withCheckedThrowingContinuation { waiter = $0 }
        }
    }
    func close() {
        closed = true
        stream.continuation.finish()
        waiter?.resume(throwing: PeerClientError.disconnected)
        waiter = nil
    }
    func closeCode() -> Int { 1006 }
    func httpStatus() -> Int? { nil }
    func revocationProof() -> String? { nil }
}

actor NetworkTestTransport: PeerTransport {
    let base = TestTransport()
    let first = NetworkTestSocket()
    private(set) var socketCount = 0
    func request(_ request: URLRequest) async throws -> (Data, Int) { try await base.request(request) }
    func socket(_ request: URLRequest) async throws -> any PeerSocket {
        socketCount += 1
        return socketCount == 1 ? first : NetworkTestSocket()
    }
}

final class PeerClientTests: XCTestCase, @unchecked Sendable {
    @MainActor
    func testCancellingCallerReleasesPendingRPC() async throws {
        let socket = DirectorySocket()
        await socket.ignore("session.list")
        let client = try await connectedRPCClient(socket)
        var cancelled = false
        let rpc = Task {
            do {
                _ = try await client.sessions()
                XCTFail("応答を保留している RPC が成功しました")
            } catch is CancellationError {
                cancelled = true
            } catch {
                XCTFail("キャンセル以外で終了しました: \(error)")
            }
        }
        do {
            try await waitForCondition { await socket.requests == ["owner/session.list"] }
            rpc.cancel()
            try await waitForCondition { cancelled }
        } catch {
            await client.disconnect()
            await rpc.value
            throw error
        }
        await rpc.value
        let stillConnected = await client.state
        XCTAssertEqual(stillConnected, .connected)
        await client.disconnect()
    }

    @MainActor
    func testTemporaryWriteFailureIsReturnedWithoutResending() async throws {
        let socket = DirectorySocket()
        let failure = JsonRpcError(code: "peer_unavailable", message: "結果不明")
        await socket.setFailure(failure, method: "session.send_turn")
        let client = try await connectedRPCClient(socket)
        do {
            _ = try await client.sendTurn(sessionID: "s", prompt: "本文")
            XCTFail("RPC エラーが返りませんでした")
        } catch PeerClientError.rpcFailure(let received) {
            XCTAssertEqual(received, failure)
        }
        let requests = await socket.requests
        XCTAssertEqual(requests, ["owner/session.send_turn"])
        await client.disconnect()
    }

    @MainActor
    private func connectedRPCClient(_ socket: DirectorySocket) async throws -> PeerClient {
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(role: "member", activeSocket: socket, clientOnlyMember: true))
        let group = try await client.join(invite: invite(), peerID: "mobile", displayName: "閲覧")
        try await client.connect(group)
        try await waitForCondition { await client.state == .connected }
        return client
    }

    @MainActor
    func testHTTPSCandidatePrecedesHTTP() async throws {
        let transport = TestTransport(activeSocket: BufferedSocket(empty: true))
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport)
        let json = #"{"v":1,"u":"http://100.64.0.1","c":"code","g":"Group","urls":["https://example.test"]}"#
        let payload = Data(json.utf8).base64EncodedString().replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
        let result = try await client.join(invite: PeerInvite(uri: "nexum-group://" + payload), peerID: "peer", displayName: "Viewer")
        let requests = await transport.requests
        XCTAssertEqual(result.candidateURLs.first, "https://example.test")
        XCTAssertEqual(requests.filter { $0.url?.path == "/api/peer/health" }.map { $0.url?.scheme }, ["https"])
        XCTAssertEqual(requests.filter { $0.httpMethod == "POST" }.count, 1)
    }

    @MainActor
    func testVerificationFailureAndTimeoutReconnectImmediately() async throws {
        for mode: NetworkTestSocket.PingMode in [.fail, .hang] {
            let tokens = InMemoryPeerTokenStore()
            await tokens.save("token", for: "group")
            let transport = NetworkTestTransport()
            let client = PeerClient(store: tokens, connections: TestConnectionStore(), transport: transport)
            let connected = expectation(description: "初回接続")
            await client.observe { update in if case .connected = update { connected.fulfill() } }
            connected.assertForOverFulfill = false
            let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer", candidateURLs: ["https://example.test"], httpsRequired: true)
            try await client.connect(group)
            await fulfillment(of: [connected], timeout: 3)
            await transport.first.setMode(mode)
            let start = ContinuousClock.now
            await client.verifyActiveConnection()
            for _ in 0..<80 {
                if await transport.socketCount >= 2 { break }
                try await Task.sleep(for: .milliseconds(10))
            }
            let count = await transport.socketCount
            let closed = await transport.first.closed
            XCTAssertTrue(closed)
            XCTAssertGreaterThanOrEqual(count, 2)
            XCTAssertLessThan(start.duration(to: .now), mode == .hang ? .seconds(4) : .seconds(1))
            await client.disconnect()
        }
    }

    @MainActor
    func testRunRacesCandidatesAndSavesWinner() async throws {
        let tokens = InMemoryPeerTokenStore()
        await tokens.save("token", for: "group")
        let connections = TestConnectionStore()
        let transport = ParallelTransport()
        let client = PeerClient(store: tokens, connections: connections, transport: transport)
        let connected = expectation(description: "VPN 経由で接続")
        await client.observe { update in if case .connected = update { connected.fulfill() } }
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["http://192.168.1.10", "http://100.64.0.1"], httpsRequired: false)
        try await client.connect(group)
        await fulfillment(of: [connected], timeout: 3)
        let saved = await connections.load(groupID: "group")
        let cancelled = await transport.cancelled
        XCTAssertEqual(saved?.candidateURLs.first, "http://100.64.0.1")
        XCTAssertTrue(cancelled)
        await client.disconnect()
    }

    func testJoinRacesCandidates() async throws {
        let transport = ParallelTransport()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport)
        let json = #"{"v":1,"u":"http://192.168.1.10","c":"code","g":"Group","urls":["http://100.64.0.1"]}"#
        let payload = Data(json.utf8).base64EncodedString().replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
        let group = try await client.join(invite: PeerInvite(uri: "nexum-group://" + payload), peerID: "peer", displayName: "Viewer")
        let cancelled = await transport.cancelled
        XCTAssertEqual(group.candidateURLs.first, "http://100.64.0.1")
        XCTAssertTrue(cancelled)
    }

    @MainActor
    func testNetworkVerificationKeepsHealthyConnection() async throws {
        let tokens = InMemoryPeerTokenStore()
        await tokens.save("token", for: "group")
        let transport = TestTransport(activeSocket: BufferedSocket(empty: true))
        let client = PeerClient(store: tokens, connections: TestConnectionStore(), transport: transport)
        let connected = expectation(description: "接続完了")
        await client.observe { update in
            if case .connected = update { connected.fulfill() }
        }
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: true)
        try await client.connect(group)
        await fulfillment(of: [connected], timeout: 3)
        await client.verifyActiveConnection()
        let state = await client.state
        let sockets = await transport.sockets
        XCTAssertEqual(state, .connected)
        XCTAssertEqual(sockets.count, 1)
        await client.disconnect()
    }

    @MainActor
    func testInitialPingConnectsWithoutFrames() async throws {
        let tokens = InMemoryPeerTokenStore()
        await tokens.save("token", for: "group")
        let client = PeerClient(store: tokens, connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: BufferedSocket(empty: true)))
        let connected = expectation(description: "ping による接続通知")
        await client.observe { update in
            if case .connected = update { connected.fulfill() }
        }
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: true)
        try await client.connect(group)
        await fulfillment(of: [connected], timeout: 3)
        let state = await client.state
        XCTAssertEqual(state, .connected)
        await client.disconnect()
    }

    @MainActor
    func testBufferedFramesDoNotBlockInitialPing() async throws {
        let tokens = InMemoryPeerTokenStore()
        await tokens.save("token", for: "group")
        let socket = BufferedSocket()
        let client = PeerClient(store: tokens, connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let received = expectation(description: "接続と先行フレームを受信")
        var updates: [String] = []
        await client.observe { update in
            switch update {
            case .connected: updates.append("connected")
            case .frame(let frame):
                updates.append(frame.kind ?? "")
                if updates.count == 3 { received.fulfill() }
            default: break
            }
        }
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: true)
        try await client.connect(group)
        await fulfillment(of: [received], timeout: 3)
        XCTAssertEqual(updates, ["connected", "members_sync", "snapshot"])
        let state = await client.state
        XCTAssertEqual(state, .connected)
        await client.disconnect()
    }
    func testWebSocketMessageSize() throws {
        let task = URLSessionPeerTransport().makeSocketTask(URLRequest(url: try XCTUnwrap(URL(string: "wss://example.test"))))
        XCTAssertEqual(task.maximumMessageSize, 4 * 1024 * 1024)
        task.cancel()
    }
    private func invite(url: String = "https://example.test") throws -> PeerInvite {
        let json = #"{"v":1,"u":"\#(url)","c":"code","g":"Group"}"#
        let payload = Data(json.utf8).base64EncodedString().replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
        return try PeerInvite(uri: "nexum-group://" + payload)
    }

    func testMemberRoleIsNotSaved() async throws {
        let store = InMemoryPeerTokenStore()
        let transport = TestTransport(role: "member")
        let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
        do {
            _ = try await client.join(invite: invite(), peerID: "peer", displayName: "Viewer")
            XCTFail("member を拒否する必要があります")
        } catch PeerClientError.wrongRole {} catch { XCTFail("予期しないエラー: \(error)") }
        let token = await store.token(for: "group")
        XCTAssertNil(token)
        let requests = await transport.requests
        XCTAssertTrue(requests.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == nil })
        let body = try XCTUnwrap(requests.last?.httpBody)
        let sent = try JSONDecoder().decode(PeerJoinRequest.self, from: body)
        XCTAssertEqual(sent.expectedRole, .viewer)
    }

    func testClientOnlyMemberJoin() async throws {
        let transport = TestTransport(role: "member", clientOnlyMember: true)
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport)
        let group = try await client.join(invite: invite(), peerID: "peer", displayName: "iOS")
        XCTAssertEqual(group.role, .member)
        let requests = await transport.requests
        let request = try XCTUnwrap(requests.last)
        let body = try XCTUnwrap(request.httpBody)
        let sent = try JSONDecoder().decode(PeerJoinRequest.self, from: body)
        XCTAssertNil(sent.expectedRole)
        XCTAssertEqual(sent.clientOnly, true)
    }

    func testLegacyHubAllowsViewerAndRejectsMember() async throws {
        for capability: Bool? in [nil, false] {
            for role in ["viewer", "member"] {
                let transport = TestTransport(role: role, clientOnlyMember: capability)
                let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport)
                if role == "viewer" {
                    let group = try await client.join(invite: invite(), peerID: "peer", displayName: "iOS")
                    XCTAssertEqual(group.role, .viewer)
                } else {
                    do {
                        _ = try await client.join(invite: invite(), peerID: "peer", displayName: "iOS")
                        XCTFail("旧 Hub のメンバー招待を拒否する必要があります")
                    } catch PeerClientError.wrongRole {}
                }
                let requests = await transport.requests
                let body = try XCTUnwrap(requests.last?.httpBody)
                let request = try JSONDecoder().decode(PeerJoinRequest.self, from: body)
                XCTAssertEqual(request.expectedRole, .viewer)
                XCTAssertEqual(request.clientOnly, true)
            }
        }
    }

    func testStoredConnectionWithoutRoleRestoresViewer() throws {
        let original = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                      candidateURLs: ["https://example.test"], httpsRequired: true, role: .member)
        let data = try JSONEncoder().encode(original)
        var json = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        json.removeValue(forKey: "role")
        let restored = try JSONDecoder().decode(PeerConnection.self, from: JSONSerialization.data(withJSONObject: json))
        XCTAssertEqual(restored.role, .viewer)
        XCTAssertEqual(try JSONDecoder().decode(PeerConnection.self, from: data).role, .member)
    }

    func testReconnectPreservesMemberRole() async throws {
        let tokens = InMemoryPeerTokenStore()
        await tokens.save("token", for: "group")
        let client = PeerClient(store: tokens, connections: TestConnectionStore(), transport: TestTransport(closeCode: 1006))
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: true, role: .member)
        try await client.connect(group)
        for _ in 0..<100 {
            if await client.state == .reconnecting { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        try await client.reconnect()
        let current = await client.connection
        XCTAssertEqual(current?.role, .member)
        await client.disconnect()
    }

    func testReconnectRejectsLegacyHubForMemberOnly() async throws {
        for capability: Bool? in [nil, false] {
            for role: PeerGroupRole in [.member, .viewer] {
                let tokens = InMemoryPeerTokenStore()
                await tokens.save("token", for: "group")
                let transport = TestTransport(closeCode: 1006, clientOnlyMember: capability)
                let client = PeerClient(store: tokens, connections: TestConnectionStore(), transport: transport)
                let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                           candidateURLs: ["https://example.test"], httpsRequired: true, role: role)
                try await client.connect(group)
                for _ in 0..<100 {
                    if await client.state == .reconnecting { break }
                    try await Task.sleep(for: .milliseconds(10))
                }
                let state = await client.state
                let requests = await transport.requests
                let sockets = await transport.sockets
                XCTAssertEqual(state, .reconnecting)
                XCTAssertTrue(requests.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == nil })
                if role == .member {
                    XCTAssertTrue(sockets.isEmpty)
                } else {
                    XCTAssertEqual(sockets.first?.value(forHTTPHeaderField: "Authorization"), "Bearer token")
                }
                await client.disconnect()
            }
        }
    }

    func testOldHubAndInvalidProofNeverReceiveCredentials() async throws {
        for transport in [TestTransport(supported: false), TestTransport(proofValid: false)] {
            let store = InMemoryPeerTokenStore()
            let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
            do {
                _ = try await client.join(invite: invite(), peerID: "peer", displayName: "Viewer")
                XCTFail("未検証の Hub は拒否する必要があります")
            } catch {}
            let requests = await transport.requests
            XCTAssertEqual(requests.count, 1)
            XCTAssertNil(requests.first?.value(forHTTPHeaderField: "Authorization"))
            let sockets = await transport.sockets
            XCTAssertTrue(sockets.isEmpty)
        }
    }

    func testRevokedCloseDeletesToken() async throws {
        let store = InMemoryPeerTokenStore()
        let transport = TestTransport()
        let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
        let group = try await client.join(invite: invite(), peerID: "peer", displayName: "Viewer")
        try await client.connect(group)
        for _ in 0..<100 {
            if await client.state == .revoked { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let state = await client.state
        let token = await store.token(for: "group")
        let sockets = await transport.sockets
        XCTAssertEqual(state, .revoked)
        XCTAssertNil(token)
        XCTAssertEqual(sockets.first?.value(forHTTPHeaderField: "Authorization"), "Bearer token")
        await client.disconnect()
    }

    func testUnverifiedReconnectNeverSendsBearer() async throws {
        let store = InMemoryPeerTokenStore()
        await store.save("token", for: "group")
        let transport = TestTransport(proofValid: false)
        let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test", "http://192.168.1.4"], httpsRequired: true)
        try await client.connect(group)
        for _ in 0..<100 {
            if await client.state == .reconnecting { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let state = await client.state
        let requests = await transport.requests
        let sockets = await transport.sockets
        XCTAssertEqual(state, .reconnecting)
        XCTAssertEqual(requests.count, 1)
        XCTAssertTrue(requests.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == nil })
        XCTAssertTrue(sockets.isEmpty)
        await client.disconnect()
    }

    func testDisconnectTransitionsToReconnect() async throws {
        let store = InMemoryPeerTokenStore()
        await store.save("token", for: "group")
        let client = PeerClient(store: store, connections: TestConnectionStore(), transport: TestTransport(closeCode: 1006))
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: true)
        try await client.connect(group)
        for _ in 0..<100 {
            if await client.state == .reconnecting { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let state = await client.state
        XCTAssertEqual(state, .reconnecting)
        await client.disconnect()
    }

    func testStoredHTTPSRequirementCannotBeCleared() async throws {
        let store = InMemoryPeerTokenStore()
        let connections = TestConnectionStore()
        await store.save("token", for: "group")
        await connections.save(PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                              candidateURLs: ["https://example.test"], httpsRequired: true))
        let transport = TestTransport()
        let client = PeerClient(store: store, connections: connections, transport: transport)
        try await client.connect(PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                                candidateURLs: ["http://192.168.1.4"], httpsRequired: false))
        for _ in 0..<100 {
            if await client.state == .reconnecting { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let requests = await transport.requests
        let sockets = await transport.sockets
        XCTAssertTrue(requests.isEmpty)
        XCTAssertTrue(sockets.isEmpty)
        await client.disconnect()
    }

    func testUnverified401NeverDeletesToken() async throws {
        let transports = [TestTransport(healthStatus: 401),
                          TestTransport(closeCode: 4401, socketStatus: 401, pingFails: true),
                          TestTransport(closeCode: 1006, socketStatus: 401, proofMode: "invalid", pingFails: true)]
        for transport in transports {
            let store = InMemoryPeerTokenStore()
            await store.save("token", for: "group")
            let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
            let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                       candidateURLs: ["https://example.test"], httpsRequired: true)
            try await client.connect(group)
            for _ in 0..<100 {
                if await client.state == .reconnecting { break }
                try await Task.sleep(for: .milliseconds(10))
            }
            let state = await client.state
            let token = await store.token(for: "group")
            XCTAssertEqual(state, .reconnecting)
            XCTAssertEqual(token, "token")
            await client.disconnect()
        }
    }

    func testVerified401DeletesToken() async throws {
        let store = InMemoryPeerTokenStore()
        await store.save("token", for: "group")
        let transport = TestTransport(closeCode: 1006, socketStatus: 401, proofMode: "valid", pingFails: true)
        let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["https://example.test"], httpsRequired: true)
        try await client.connect(group)
        for _ in 0..<100 {
            if await client.state == .revoked { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let state = await client.state
        let token = await store.token(for: "group")
        let requests = await transport.sockets
        XCTAssertEqual(state, .revoked)
        XCTAssertNil(token)
        XCTAssertNotNil(requests.first?.value(forHTTPHeaderField: "x-nexum-peer-challenge"))
        await client.disconnect()
    }

    func testMixedCaseHTTPSUsesWSS() async throws {
        let store = InMemoryPeerTokenStore()
        await store.save("token", for: "group")
        let transport = TestTransport()
        let client = PeerClient(store: store, connections: TestConnectionStore(), transport: transport)
        let group = PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                   candidateURLs: ["HTTPS://example.test"], httpsRequired: true)
        try await client.connect(group)
        for _ in 0..<100 {
            if await client.state == .revoked { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let requests = await transport.sockets
        XCTAssertEqual(requests.first?.url?.scheme?.lowercased(), "wss")
        await client.disconnect()
    }

    func testSavedHTTPSPreventsHTTPJoinBeforeSendingInvite() async throws {
        let connections = TestConnectionStore()
        await connections.save(PeerConnection(groupID: "group", ownerPeerID: "owner", peerID: "peer",
                                              candidateURLs: ["https://example.test"], httpsRequired: true))
        let transport = TestTransport()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: connections, transport: transport)
        do {
            _ = try await client.join(invite: invite(url: "http://192.168.1.4"), peerID: "peer", displayName: "Viewer")
            XCTFail("HTTP への降格は拒否する必要があります")
        } catch PeerClientError.httpsRequired {} catch { XCTFail("予期しないエラー: \(error)") }
        let requests = await transport.requests
        XCTAssertTrue(requests.isEmpty)
    }

    func testNewHTTPGroupCanJoinWithoutSavedHTTPSGroup() async throws {
        let transport = TestTransport()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(), transport: transport)
        let group = try await client.join(invite: invite(url: "http://192.168.1.4"), peerID: "peer", displayName: "Viewer")
        let requests = await transport.requests
        XCTAssertEqual(group.httpsRequired, false)
        XCTAssertEqual(requests.first?.url?.path, "/api/peer/health")
        XCTAssertEqual(requests.first?.timeoutInterval, 5)
        XCTAssertEqual(requests.last?.timeoutInterval, 15)
        XCTAssertEqual(requests.last?.httpMethod, "POST")
        XCTAssertEqual(requests.last?.url?.scheme, "http")
    }
}

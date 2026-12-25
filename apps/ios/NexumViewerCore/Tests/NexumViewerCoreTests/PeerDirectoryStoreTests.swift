import Foundation
import XCTest
@testable import NexumViewerCore

private actor DirectorySocket: PeerSocket {
    private let stream = AsyncStream<Data>.makeStream()
    private(set) var requests: [String] = []
    private(set) var eventParams: [PeerJSON] = []

    func push(_ json: String) { stream.continuation.yield(Data(json.utf8)) }

    func send(_ data: Data) throws {
        let fields = try JSONDecoder().decode(PeerWireFrame.self, from: data).fields
        guard let method = fields["method"]?.string, let peer = fields["target_peer_id"]?.string else {
            throw PeerClientError.invalidResponse
        }
        requests.append(peer + "/" + method)
        let key = method == "workspace.list" ? "workspaces" : "sessions"
        let result: PeerJSON
        if method == "session.events", let params = fields["params"] {
            eventParams.append(params)
            result = .object(["events": .array([]), "has_more": .bool(false)])
        } else {
            result = .object([key: .array([])])
        }
        let reply = PeerWireFrame(fields: [
            "kind": .string("rpc_response"), "request_id": fields["request_id"]!,
            "from_peer_id": .string(peer), "target_peer_id": fields["from_peer_id"]!,
            "result": result
        ])
        stream.continuation.yield(try JSONEncoder().encode(reply))
    }

    func receive() async throws -> Data {
        for await data in stream.stream { return data }
        throw PeerClientError.disconnected
    }

    func ping() {}
    func close() { stream.continuation.finish() }
    func closeCode() -> Int { 4401 }
    func httpStatus() -> Int? { nil }
    func revocationProof() -> String? { nil }
}

@MainActor
final class PeerDirectoryStoreTests: XCTestCase {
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
        ]}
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
        try apply(#"{"kind":"local_event","peer_id":"pc","event":{"event_kind":"session_deleted","session_id":"s"}}"#)
        XCTAssertEqual(store.sessions["pc"]?.map(\.sessionID), ["s2"])
        XCTAssertEqual(store.sessions["owner"]?.map(\.title), ["初期"])
    }

    func testConnectedTimelineUsesSelectedPeerAndReceivesFrames() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client)
        let timeline = store.openTimeline(peerID: "pc", sessionID: "s")
        await store.join(inviteURI: invite(), displayName: "閲覧")
        try await waitUntil { timeline.revision == 1 }
        await socket.push(members)
        await socket.push("""
        {"kind":"local_event","peer_id":"pc","event":{"event_kind":"agent_event","session_id":"s",
         "event":{"kind":"text_delta","turn_id":"t","delta":"受信"}}}
        """)
        try await waitUntil { timeline.items.last?.text == "受信" }
        _ = try await client.sessionEvents(targetPeerId: "pc", sessionId: "s", beforeSeqId: 20)
        let requests = await socket.requests
        let params = await socket.eventParams
        XCTAssertEqual(requests, ["pc/session.events", "pc/session.events"])
        XCTAssertEqual(params, [
            .object(["session_id": .string("s"), "tail_items": .integer(50)]),
            .object(["session_id": .string("s"), "tail_items": .integer(50), "before_seq_id": .integer(20)])
        ])
        await store.leave()
    }

    func testSnapshotTriggersRefreshOnMatchingPeerTimelineOnly() async throws {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let store = PeerDirectoryStore(client: client)
        let pcTimeline = store.openTimeline(peerID: "pc", sessionID: "s")
        let ownerTimeline = store.openTimeline(peerID: "owner", sessionID: "s")
        await store.join(inviteURI: invite(), displayName: "閲覧")
        try await waitUntil { pcTimeline.revision == 1 && ownerTimeline.revision == 1 }
        await socket.push(members)
        await socket.push(snapshot)
        try await waitUntil { pcTimeline.revision == 2 }
        XCTAssertEqual(ownerTimeline.revision, 1)
        await store.leave()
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
        try await waitUntil { store.sessions["pc"]?.isEmpty == true }
        XCTAssertTrue(store.workspaces["pc"]?.isEmpty == true)
        let requests = await socket.requests
        XCTAssertEqual(requests, ["pc/workspace.list", "pc/session.list"])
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
        let tokens = InMemoryPeerTokenStore()
        let connections = TestConnectionStore()
        let socket = DirectorySocket()
        let store = PeerDirectoryStore(client: PeerClient(store: tokens, connections: connections,
                                                          transport: TestTransport(activeSocket: socket)))
        await store.join(inviteURI: invite("http://192.168.1.4"), displayName: "閲覧")
        await socket.push(members)
        await socket.push(snapshot)
        try await waitUntil { store.sessions["pc"]?.count == 1 }
        XCTAssertEqual(store.status, .connected(https: false))
        if reconnecting {
            await store.reconnect()
        } else {
            await socket.close()
        }
        try await waitUntil { store.status == .revoked }
        XCTAssertFalse(store.joined)
        XCTAssertTrue(store.members.isEmpty && store.workspaces.isEmpty && store.sessions.isEmpty)
        XCTAssertTrue(store.message?.contains("再参加") == true)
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

import Foundation
import XCTest
@testable import NexumViewerCore

@MainActor
final class SessionTimelineStoreTests: XCTestCase {
    private func fixture() throws -> ViewerSessionEventsResult {
        struct Response: Decodable { let result: ViewerSessionEventsResult }
        let file = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../../crates/nexumd/tests/fixtures/peer_viewer_wire/wire_rpc_response_ok.json")
        return try JSONDecoder().decode(Response.self, from: Data(contentsOf: file)).result
    }

    private func frame(_ event: PeerJSON, peer: String = "pc", session: String = "sess-001", seqID: UInt64? = nil) -> PeerWireFrame {
        var payload: [String: PeerJSON] = [
            "event_kind": .string("agent_event"),
            "session_id": .string(session),
            "event": event
        ]
        if let seqID { payload["seq_id"] = .unsigned(seqID) }
        return PeerWireFrame(fields: [
            "kind": .string("local_event"), "peer_id": .string(peer),
            "event": .object(payload)
        ])
    }

    private func delta(_ text: String) -> PeerJSON {
        .object(["kind": .string("text_delta"), "turn_id": .string("turn-001"), "delta": .string(text)])
    }

    func testRestoredTimelineIsReadableOfflineWithoutLoading() async {
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", currentEpoch: { nil },
                                         snapshot: timelineSnapshot()) { _, _ in
            XCTFail("オフライン中に履歴を要求した")
            return ViewerSessionEventsResult(events: [], hasMore: false)
        }
        XCTAssertEqual(store.rows.first?.first.text, "保存済み")
        XCTAssertFalse(store.isLoading)
        await store.refresh()
        XCTAssertEqual(store.items.map(\.text), ["保存済み"])
        XCTAssertFalse(store.isLoading)
    }

    func testCompleteCacheMergesDeltaAndDeduplicatesLiveEvents() async {
        let incoming = delta("続き")
        let event = ViewerAgentEvent(seqID: 11, sessionID: "sess-001", turnID: "turn-001",
                                     event: incoming, createdAtMs: 2)
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", snapshot: timelineSnapshot()) { before, after in
            XCTAssertNil(before)
            XCTAssertEqual(after, 10)
            return ViewerSessionEventsResult(events: [event], hasMore: false)
        }
        store.receive(frame(delta("重複"), seqID: 10))
        store.receive(frame(incoming, seqID: 11))
        XCTAssertEqual(store.items.map(\.text), ["保存済み続き"])
        await store.refresh()
        store.receive(frame(incoming, seqID: 11))
        XCTAssertEqual(store.items.map(\.text), ["保存済み続き"])
        XCTAssertEqual(store.items.map(\.id), ["s10"])
        XCTAssertTrue(store.hasMore)
    }

    func testOlderPageIsPrependedToRestoredHistory() async {
        let older = ViewerAgentEvent(seqID: 4, sessionID: "sess-001", turnID: nil,
                                     event: .object(["kind": .string("user_message"), "content": .string("過去の履歴")]),
                                     createdAtMs: 0)
        let newer = ViewerAgentEvent(seqID: 11, sessionID: "sess-001", turnID: "turn-001",
                                     event: delta("続き"), createdAtMs: 2)
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", snapshot: timelineSnapshot()) { before, after in
            if before != nil {
                XCTAssertEqual(before, 5)
                XCTAssertNil(after)
                return ViewerSessionEventsResult(events: [older], hasMore: false)
            }
            XCTAssertEqual(after, 10)
            return ViewerSessionEventsResult(events: [newer], hasMore: false)
        }
        store.receive(frame(delta("続き"), seqID: 11))
        await store.loadOlder()
        XCTAssertEqual(store.items.map(\.text), ["過去の履歴", "保存済み続き"])
        await store.refresh()
        XCTAssertEqual(store.items.map(\.text), ["過去の履歴", "保存済み続き"])
        XCTAssertEqual(store.items.map(\.id), ["s4", "s10"])
    }

    func testTruncatedCacheRemainsVisibleUntilOfficialTailArrives() async throws {
        let release = AsyncStream<Void>.makeStream()
        defer { release.continuation.finish() }
        var requested = false
        let event = ViewerAgentEvent(seqID: 20, sessionID: "sess-001", turnID: "turn-001",
                                     event: delta("正式な履歴"), createdAtMs: 2)
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001",
                                         snapshot: timelineSnapshot(complete: false)) { before, after in
            XCTAssertNil(before)
            XCTAssertNil(after)
            requested = true
            for await _ in release.stream { break }
            return ViewerSessionEventsResult(events: [event], hasMore: false)
        }
        let refresh = Task { await store.refresh() }
        try await waitForCondition { requested }
        XCTAssertFalse(store.isLoading)
        XCTAssertTrue(store.isResyncing)
        XCTAssertEqual(store.items.map(\.text), ["保存済み"])
        release.continuation.finish()
        await refresh.value
        XCTAssertEqual(store.items.map(\.text), ["正式な履歴"])
        XCTAssertFalse(store.isResyncing)
    }

    func testFirstPageIsShownWhileNextPageIsPending() async throws {
        let release = AsyncStream<Void>.makeStream()
        defer { release.continuation.finish() }
        var requested = false
        let first = ViewerAgentEvent(seqID: 10, sessionID: "sess-001", turnID: "turn-001",
                                     event: delta("先頭"), createdAtMs: 1)
        let second = ViewerAgentEvent(seqID: 11, sessionID: "sess-001", turnID: "turn-001",
                                      event: delta("後続"), createdAtMs: 2)
        var saved: [CachedTimelineSnapshot] = []
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", writeSnapshot: { saved.append($0) }) { _, after in
            if after == nil { return ViewerSessionEventsResult(events: [first], hasMore: true) }
            XCTAssertEqual(after, 10)
            requested = true
            for await _ in release.stream { break }
            return ViewerSessionEventsResult(events: [second], hasMore: false)
        }
        let refresh = Task { await store.refresh() }
        try await waitForCondition { requested }
        XCTAssertEqual(store.items.map(\.text), ["先頭"])
        XCTAssertFalse(store.isLoading)
        XCTAssertTrue(saved.isEmpty)
        release.continuation.finish()
        await refresh.value
        XCTAssertEqual(store.items.map(\.text), ["先頭後続"])
        XCTAssertEqual(saved.last?.syncedAfterSeqID, 11)
        XCTAssertEqual(saved.last?.isCompleteTail, true)
    }

    func testSessionEventsFromPeerJSON() throws {
        let event = delta("受信")
        var row: [String: PeerJSON] = [
            "seq_id": .unsigned(.max), "session_id": .string("s"), "turn_id": .null,
            "created_at_ms": .integer(-1), "event": event
        ]
        let result = try ViewerSessionEventsResult(.object([
            "events": .array([.object(row)]), "has_more": .bool(true),
            "oldest_seq_id": .integer(2), "older_item_count": .null, "next_after_seq_id": .unsigned(.max)
        ]))
        let item = try XCTUnwrap(result.events.first)
        XCTAssertEqual(item.seqID, UInt64.max)
        XCTAssertEqual(item.sessionID, "s")
        XCTAssertNil(item.turnID)
        XCTAssertEqual(item.createdAtMs, -1)
        XCTAssertEqual(item.event, event)
        XCTAssertTrue(result.hasMore)
        XCTAssertEqual(result.oldestSeqID, 2)
        XCTAssertNil(result.olderItemCount)
        XCTAssertEqual(result.nextAfterSeqID, UInt64.max)
        row["seq_id"] = .integer(-1)
        XCTAssertThrowsError(try ViewerSessionEventsResult(.object([
            "events": .array([.object(row)]), "has_more": .bool(false)
        ])))
    }
    func testSubmissionAndSnapshotDoNotDuplicateLiveMessage() async throws {
        let event = PeerJSON.object(["kind": .string("user_message"), "content": .string("入力")])
        let row = ViewerAgentEvent(seqID: 42, sessionID: "sess-001", turnID: "t", event: event, createdAtMs: 0)
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            ViewerSessionEventsResult(events: [row], hasMore: false)
        }
        try await store.submit("入力") {
            XCTAssertEqual(store.pendingPrompt, "入力")
            store.receive(frame(event, seqID: 42))
            XCTAssertNil(store.pendingPrompt)
            return 42
        }
        await store.refresh()
        store.receive(frame(event, seqID: 42))
        XCTAssertEqual(store.items.map(\.text), ["入力"])
        XCTAssertEqual(store.items.first?.id, "s42")
    }

    func testSubmissionWithoutLiveDeliveryAndFailedRetry() async throws {
        let event = PeerJSON.object(["kind": .string("user_message"), "content": .string(""),
                                     "attachments": .array([.object(["display_name": .string("例.txt"),
                                                                      "staged_path": .string("att_例.txt")])])])
        let row = ViewerAgentEvent(seqID: 8, sessionID: "sess-001", turnID: "t", event: event, createdAtMs: 0)
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            ViewerSessionEventsResult(events: [row], hasMore: false)
        }
        try await store.submit("") { 8 }
        store.receive(frame(event, seqID: 8))
        XCTAssertEqual(store.items.map(\.text), [""])
        XCTAssertEqual(store.items.first?.attachments.first?.name, "例.txt")
        XCTAssertEqual(store.items.first?.attachments.first?.path, "att_例.txt")
        do {
            try await store.submit("再送") { throw PeerClientError.disconnected }
            XCTFail("切断時は送信失敗を返す")
        } catch PeerClientError.disconnected {}
        XCTAssertNil(store.pendingPrompt)
        XCTAssertEqual(store.items.count, 1)
    }

    func testGoldenHistory() async throws {
        let page = try fixture()
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { before, after in
            XCTAssertNil(before)
            XCTAssertNil(after)
            return page
        }
        await store.refresh()
        XCTAssertEqual(store.items.map(\.kind), [.user, .thought, .tool, .assistant])
        XCTAssertEqual(store.rows.map(\.items.count), [1, 2, 1])
        XCTAssertEqual(store.rows.flatMap(\.items), store.items)
        XCTAssertEqual(store.items.map(\.text), [
            "Summarize the build status", "Checking latest status", "run_tests",
            "Build is green."
        ])
        XCTAssertFalse(store.items.contains(where: \.streaming))
        XCTAssertFalse(store.hasMore)
    }

    func testOlderAndForwardPages() async throws {
        let rows = try fixture().events
        var calls = 0
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { before, after in
            calls += 1
            if before != nil {
                XCTAssertEqual(before, 4)
                XCTAssertNil(after)
                await Task.yield()
                return ViewerSessionEventsResult(events: Array(rows.prefix(4)), hasMore: false, oldestSeqID: 1, olderItemCount: 0)
            }
            if let after {
                XCTAssertEqual(after, 5)
                return ViewerSessionEventsResult(events: Array(rows.suffix(2)), hasMore: false, oldestSeqID: nil, olderItemCount: nil)
            }
            return ViewerSessionEventsResult(events: Array(rows[3...4]), hasMore: true, oldestSeqID: 4, olderItemCount: 1)
        }
        await store.refresh()
        XCTAssertTrue(store.hasMore)
        let pending = Task { await store.loadOlder() }
        await store.loadOlder()
        await pending.value
        XCTAssertEqual(calls, 3)
        XCTAssertFalse(store.hasMore)
        XCTAssertEqual(store.items.map(\.id), [1, 3, 4, 6].map { "s\($0)" })
    }

    func testStreamingAndResync() async throws {
        let rows = try fixture().events
        var requests = 0
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, after in
            requests += 1
            if requests == 1 {
                return ViewerSessionEventsResult(events: Array(rows.prefix(5)), hasMore: false, oldestSeqID: 1, olderItemCount: 0)
            }
            XCTAssertEqual(after, 5)
            return ViewerSessionEventsResult(events: Array(rows.suffix(2)), hasMore: false, oldestSeqID: nil, olderItemCount: nil)
        }
        await store.refresh()
        store.receive(frame(delta("別の端末"), peer: "other"))
        store.receive(frame(delta("別の会話"), session: "other"))
        store.receive(frame(delta("Build ")))
        store.receive(frame(delta("is green.")))
        XCTAssertEqual(store.items.count, 4)
        XCTAssertEqual(store.items.last?.text, "Build is green.")
        XCTAssertEqual(store.items.last?.streaming, true)
        store.receive(frame(rows[6].event))
        XCTAssertEqual(store.items.last?.kind, .assistant)
        XCTAssertFalse(store.items.contains(where: \.streaming))
        await store.refresh()
        XCTAssertEqual(store.items.filter { $0.kind == .assistant }.map(\.text), ["Build is green."])
        XCTAssertEqual(store.items.count, 4)
        store.receive(frame(.object(["kind": .string("session_error"), "code": .string("internal_error"),
                                     "message": .string("session error")])))
        XCTAssertEqual(store.items.last?.kind, .error)
        XCTAssertEqual(store.items.last?.text, "セッションエラー internal_error")
    }

    func testMissedEventsAndRetryAfterDisconnect() async throws {
        let rows = try fixture().events
        var calls = 0
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", retryNanoseconds: []) { before, after in
            calls += 1
            XCTAssertNil(before)
            if calls == 1 {
                return ViewerSessionEventsResult(events: Array(rows.prefix(5)), hasMore: false, oldestSeqID: 1, olderItemCount: 0)
            }
            XCTAssertEqual(after, 5)
            if calls == 2 { throw PeerClientError.disconnected }
            return ViewerSessionEventsResult(events: Array(rows.suffix(3)), hasMore: false, oldestSeqID: nil, olderItemCount: nil)
        }
        await store.refresh()
        store.receive(frame(delta("Build ")))
        await store.refresh()
        XCTAssertTrue(store.error != nil)
        XCTAssertFalse(store.isResyncing)
        XCTAssertEqual(store.items.last?.text, "Build ")
        await store.refresh()
        XCTAssertNil(store.error)
        XCTAssertEqual(store.items.count, 4)
        XCTAssertEqual(store.items.first { $0.kind == .assistant }?.text, "Build is green.")
        XCTAssertFalse(store.items.contains(where: \.streaming))
    }

    func testSelectedTimelineSyncsWhenConnectionArrives() async throws {
        let (directory, socket, inviteURI) = directoryFixture()
        let key = PeerSessionID(peerID: "pc", sessionID: "s")
        let timeline = directory.openTimeline(peerID: key.peerID, sessionID: key.sessionID)
        directory.setActiveSession(key)
        XCTAssertFalse(directory.connected)
        XCTAssertEqual(timeline.revision, 0)
        await directory.join(inviteURI: inviteURI, displayName: "閲覧")
        try await waitForCondition { timeline.revision == 1 }
        let requests = await socket.requests
        XCTAssertEqual(requests, ["pc/session.events"])
        await directory.leave()
    }

    func testReselectingTimelineSyncsInSameEpoch() async throws {
        let (directory, socket, inviteURI) = directoryFixture()
        await directory.join(inviteURI: inviteURI, displayName: "閲覧")
        try await waitForCondition { directory.connected }
        let epoch = directory.connectionEpoch
        let a = PeerSessionID(peerID: "pc", sessionID: "a")
        let b = PeerSessionID(peerID: "pc", sessionID: "b")
        let first = directory.openTimeline(peerID: a.peerID, sessionID: a.sessionID)
        let second = directory.openTimeline(peerID: b.peerID, sessionID: b.sessionID)
        directory.setActiveSession(a)
        try await waitForCondition { first.revision == 1 }
        directory.setActiveSession(b)
        try await waitForCondition { second.revision == 1 }
        directory.setActiveSession(a)
        try await waitForCondition { first.revision == 2 }
        XCTAssertEqual(directory.connectionEpoch, epoch)
        let parameters = await socket.eventParams
        XCTAssertEqual(parameters.compactMap {
            guard case .object(let fields) = $0 else { return nil }
            return fields["session_id"]?.string
        }, ["a", "b", "a"])
        await directory.leave()
    }

    func testLateResponseFromOlderEpochCannotOverwriteCurrentTimeline() async throws {
        var epoch: UInt64 = 1
        let older = ViewerSessionEventsResult(
            events: [ViewerAgentEvent(seqID: 1, sessionID: "sess-001", turnID: "t",
                                      event: delta("古い応答"), createdAtMs: 1)],
            hasMore: false
        )
        let newer = ViewerSessionEventsResult(
            events: [ViewerAgentEvent(seqID: 2, sessionID: "sess-001", turnID: "t",
                                      event: delta("現在の応答"), createdAtMs: 2)],
            hasMore: false
        )
        var oldReply: CheckedContinuation<ViewerSessionEventsResult, Never>?
        var calls = 0
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", currentEpoch: { epoch }) { _, _ in
            calls += 1
            if calls == 1 { return await withCheckedContinuation { oldReply = $0 } }
            return newer
        }

        let oldTask = try XCTUnwrap(store.startRefresh())
        try await waitForCondition { oldReply != nil }
        epoch = 2
        oldReply?.resume(returning: older)
        await oldTask.value
        XCTAssertEqual(store.revision, 0)
        XCTAssertTrue(store.items.isEmpty)
        await store.refresh()
        XCTAssertEqual(calls, 2)
        XCTAssertEqual(store.items.map(\.text), ["現在の応答"])
        XCTAssertEqual(store.revision, 1)
    }

    func testConcurrentRequestsJoinTheSameFetch() async throws {
        let rows = try fixture()
        var response: CheckedContinuation<ViewerSessionEventsResult, Never>?
        var calls = 0
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            calls += 1
            return await withCheckedContinuation { response = $0 }
        }
        let first = try XCTUnwrap(store.startRefresh())
        try await waitForCondition { response != nil }
        let second = try XCTUnwrap(store.startRefresh())
        response?.resume(returning: rows)
        await first.value
        await second.value
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(store.revision, 1)
    }

    func testTemporaryFailuresRetryTwiceAndThenRecover() async throws {
        let rows = try fixture()
        for recovers in [true, false] {
            var calls = 0
            let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", retryNanoseconds: [0, 0]) { _, _ in
                calls += 1
                if calls == 1 { throw PeerClientError.rpcTimeout }
                if calls == 2 || !recovers {
                    throw PeerClientError.rpcFailure(JsonRpcError(code: "peer_unavailable", message: "一時エラー"))
                }
                return rows
            }
            await store.refresh()
            XCTAssertEqual(calls, 3)
            XCTAssertEqual(store.revision, recovers ? 1 : 0)
            XCTAssertEqual(store.error == nil, recovers)
        }
    }

    func testPermanentFailureDoesNotRetry() async {
        for code in ["permission_denied", "session_not_found"] {
            var calls = 0
            let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", retryNanoseconds: [0, 0]) { _, _ in
                calls += 1
                throw PeerClientError.rpcFailure(JsonRpcError(code: code, message: "取得不可"))
            }
            await store.refresh()
            XCTAssertEqual(calls, 1)
            XCTAssertNotNil(store.error)
        }
    }

    func testCancellationAndConfirmedDisconnectStopSync() async throws {
        for cancelsCaller in [true, false] {
            var epoch: UInt64? = 1
            var calls = 0
            var firstReply: CheckedContinuation<Void, Never>?
            let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001", currentEpoch: { epoch },
                                             retryNanoseconds: [0, 0]) { _, _ in
                calls += 1
                if calls == 1 { await withCheckedContinuation { firstReply = $0 } }
                throw PeerClientError.disconnected
            }
            let refresh = Task { await store.refresh() }
            try await waitForCondition { firstReply != nil }
            if cancelsCaller { refresh.cancel() }
            else { epoch = nil }
            firstReply?.resume()
            await refresh.value
            XCTAssertEqual(calls, 1)
            XCTAssertNil(store.error)
            XCTAssertFalse(store.isLoading)
        }
    }

    private func directoryFixture() -> (PeerDirectoryStore, DirectorySocket, String) {
        let socket = DirectorySocket()
        let client = PeerClient(store: InMemoryPeerTokenStore(), connections: TestConnectionStore(),
                                transport: TestTransport(activeSocket: socket))
        let json = #"{"v":1,"u":"https://example.test","c":"code","g":"Group"}"#
        let inviteURI = "nexum-group://" + Data(json.utf8).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
        return (PeerDirectoryStore(client: client), socket, inviteURI)
    }

    func testLiveOverlapDuringInitialFetch() async throws {
        let rows = try fixture().events
        var onFetch: (() -> Void)?
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            onFetch?()
            return ViewerSessionEventsResult(events: Array(rows.prefix(6)), hasMore: false, oldestSeqID: 1, olderItemCount: 0)
        }
        onFetch = { [weak store] in
            store?.receive(self.frame(self.delta("Build ")))
            store?.receive(self.frame(self.delta("is green.")))
            store?.receive(self.frame(rows[6].event))
        }
        await store.refresh()
        XCTAssertEqual(store.items.count, 4)
        XCTAssertEqual(store.items.last?.text, "Build is green.")
        XCTAssertEqual(store.items.first { $0.kind == .assistant }?.text, "Build is green.")
    }

    func testToolCallCompletedIgnoresSummary() async {
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            ViewerSessionEventsResult(events: [], hasMore: false)
        }
        await store.refresh()
        store.receive(frame(.object([
            "kind": .string("tool_call_completed"),
            "turn_id": .string("turn-001"),
            "call_id": .string("c1"),
            "is_error": .bool(false),
            "summary": .string("/secret/path/should-not-appear")
        ]), seqID: 1))
        store.receive(frame(.object([
            "kind": .string("tool_call_completed"),
            "turn_id": .string("turn-001"),
            "call_id": .string("c2"),
            "is_error": .bool(true),
            "summary": .string("stderr secret")
        ]), seqID: 2))
        XCTAssertEqual(store.items.map(\.text), ["ツール完了", "ツール失敗"])
    }

    func testEmptySanitizedForwardAndOlderPages() async throws {
        let rows = try fixture().events
        var forwardCalls = 0
        let forwardStore = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, after in
            forwardCalls += 1
            if after == nil {
                return ViewerSessionEventsResult(events: [], hasMore: true, oldestSeqID: 1, olderItemCount: 0, nextAfterSeqID: 5)
            }
            XCTAssertEqual(after, 5)
            return ViewerSessionEventsResult(events: Array(rows.suffix(2)), hasMore: false, nextAfterSeqID: 7)
        }
        await forwardStore.refresh()
        XCTAssertNil(forwardStore.error)
        XCTAssertEqual(forwardCalls, 2)
        XCTAssertEqual(forwardStore.items.map(\.id), ["s6"])

        // 過去ページングで空チャンクを安全にスキップし、非減少カーソルは無限ループせず終了すること
        var olderCalls: [UInt64?] = []
        let olderStore = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { before, _ in
            olderCalls.append(before)
            switch before {
            case nil:
                return ViewerSessionEventsResult(events: Array(rows.suffix(2)), hasMore: false, oldestSeqID: 6, olderItemCount: 5, nextAfterSeqID: 7)
            case 6:
                return ViewerSessionEventsResult(events: [], hasMore: false, oldestSeqID: 4, olderItemCount: 3, nextAfterSeqID: 5)
            case 4:
                return ViewerSessionEventsResult(events: Array(rows.prefix(2)), hasMore: false, oldestSeqID: 1, olderItemCount: 0, nextAfterSeqID: 2)
            default:
                XCTFail("unexpected before cursor: \(String(describing: before))")
                return ViewerSessionEventsResult(events: [], hasMore: false)
            }
        }
        await olderStore.refresh()
        XCTAssertTrue(olderStore.hasMore)
        await olderStore.loadOlder()
        XCTAssertNil(olderStore.error)
        XCTAssertFalse(olderStore.hasMore)
        XCTAssertEqual(olderCalls, [nil, 6, 4])
        XCTAssertEqual(olderStore.items.map(\.id), ["s1", "s6"])

        var nonDecreasingCalls = 0
        let stuckStore = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { before, _ in
            nonDecreasingCalls += 1
            if before == nil {
                return ViewerSessionEventsResult(events: Array(rows.suffix(1)), hasMore: false, oldestSeqID: 7, olderItemCount: 1, nextAfterSeqID: 7)
            }
            return ViewerSessionEventsResult(events: [], hasMore: false, oldestSeqID: 7, olderItemCount: 1, nextAfterSeqID: 7)
        }
        await stuckStore.refresh()
        await stuckStore.loadOlder()
        XCTAssertNil(stuckStore.error)
        XCTAssertFalse(stuckStore.hasMore)
        XCTAssertEqual(nonDecreasingCalls, 2)
    }

    func testSeqIDDeduplicationAndRepeatedIdenticalDeltas() async {
        let e10 = ViewerAgentEvent(seqID: 10, sessionID: "sess-001", turnID: "turn-001", event: delta("ha"), createdAtMs: 1)
        let e11 = ViewerAgentEvent(seqID: 11, sessionID: "sess-001", turnID: "turn-001", event: delta("ha"), createdAtMs: 2)
        let e12 = ViewerAgentEvent(seqID: 12, sessionID: "sess-001", turnID: "turn-001", event: delta("ha"), createdAtMs: 3)
        let merged13_14 = ViewerAgentEvent(seqID: 14, sessionID: "sess-001", turnID: "turn-001", event: delta("foobar"), createdAtMs: 4)
        var step = 0
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, after in
            step += 1
            switch step {
            case 1:
                return ViewerSessionEventsResult(events: [e10], hasMore: false, oldestSeqID: 10, olderItemCount: 0, nextAfterSeqID: 10)
            case 2:
                XCTAssertEqual(after, 10)
                return ViewerSessionEventsResult(events: [e11], hasMore: false, nextAfterSeqID: 11)
            case 3:
                XCTAssertEqual(after, 11)
                return ViewerSessionEventsResult(events: [e12, merged13_14], hasMore: false, nextAfterSeqID: 14)
            default:
                XCTFail("unexpected fetch step \(step)")
                return ViewerSessionEventsResult(events: [], hasMore: false)
            }
        }
        await store.refresh()
        // 既取得水位(10)以下の遅延配信は無視される
        store.receive(frame(delta("stale"), seqID: 9))
        store.receive(frame(delta("dup"), seqID: 10))
        XCTAssertEqual(store.items.map(\.text), ["ha"])

        // 同一文字列("ha")の連続差分を seq_id: 11, 12 で受信し、重複 seq_id: 12 は無視される
        store.receive(frame(delta("ha"), seqID: 11))
        store.receive(frame(delta("ha"), seqID: 12))
        store.receive(frame(delta("ha"), seqID: 12))
        XCTAssertEqual(store.items.map(\.text), ["hahaha"])

        // 水位11までの再取得では seq_id: 11 のみ除外され、同文の seq_id: 12 は誤除外されない
        await store.refresh()
        XCTAssertEqual(store.items.map(\.text), ["hahaha"])

        // PendingDeltaGroup で 13+14 が末尾 seq_id: 14 へ集約された場合も重複なく収束する
        store.receive(frame(delta("foo"), seqID: 13))
        store.receive(frame(delta("bar"), seqID: 14))
        XCTAssertEqual(store.items.map(\.text), ["hahahafoobar"])
        await store.refresh()
        XCTAssertEqual(store.items.map(\.text), ["hahahafoobar"])
    }

    func testInterleavedCallsAndAttachments() async {
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            ViewerSessionEventsResult(events: [], hasMore: false)
        }
        store.receive(frame(.object(["kind": .string("user_message"), "content": .string("確認"),
                                     "attachments": .array([.object(["display_name": .string("a.png"),
                                                                    "staged_path": .string("files/a.png")])])])))
        XCTAssertEqual(store.items.first?.text, "確認")
        XCTAssertEqual(store.items.first?.attachments.first?.kind, .image)
        for call in ["a", "b"] {
            store.receive(frame(.object(["kind": .string("tool_call_requested"), "tool_name": .string("read"),
                                         "call_id": .string(call), "arguments_json": .string("{\n  \"x\": 1\n}")])))
        }
        XCTAssertEqual(store.items.last?.tool?.summary, "{ \"x\": 1 }")
        XCTAssertEqual(store.items.last?.tool?.status, .running)
        store.receive(frame(.object(["kind": .string("tool_call_output_delta"), "call_id": .string("b"),
                                     "delta": .string("結果")])))
        for call in ["b", "a"] {
            store.receive(frame(.object(["kind": .string("tool_call_completed"), "call_id": .string(call),
                                         "is_error": .bool(call == "b")])))
        }
        XCTAssertEqual(store.items.compactMap { $0.tool?.status }, [.completed, .error])
        XCTAssertEqual(store.items.compactMap { $0.tool?.output }, ["", "結果"])
        XCTAssertFalse(store.items.contains(where: \.streaming))
    }

    func testTokensAndLimit() async {
        let text = "let value = f(42, \"文字\") // 末尾"
        XCTAssertEqual(CodeTokenizer.tokens(text).map(\.kind), [.keyword, .function, .number, .string, .comment])
        XCTAssertTrue(CodeTokenizer.tokens(text + String(repeating: "あ", count: 70_000)).isEmpty)
    }

    func testThumbnailAccess() {
        XCTAssertFalse(FilePreview.canLoadThumbnail(path: "a.png", role: .viewer))
        XCTAssertFalse(FilePreview.canLoadThumbnail(path: "https://example.org/a.png", role: .member))
        XCTAssertTrue(FilePreview.canLoadThumbnail(path: "a.png", role: .member))
        let encoded = "file:///D:/repo/a%20b.PNG#L2"
        XCTAssertTrue(FilePreview.canLoadThumbnail(path: encoded, role: .member))
        XCTAssertFalse(FilePreview.canLoadThumbnail(path: encoded, role: .viewer))
        XCTAssertFalse(FilePreview.canLoadThumbnail(path: encoded, role: nil))
        XCTAssertFalse(FilePreview.canLoadThumbnail(path: "file://host/a.png", role: .member))
        XCTAssertFalse(FilePreview.canLoadThumbnail(path: "clip.mov", role: .member))
    }

    func testAttachmentOnlyMessage() async throws {
        let store = SessionTimelineStore(peerID: "pc", sessionID: "sess-001") { _, _ in
            ViewerSessionEventsResult(events: [], hasMore: false)
        }
        store.receive(frame(.object(["kind": .string("user_message"), "content": .string(""),
                                     "attachments": .array([
                                        .object(["display_name": .string("folder.png"), "kind": .string("directory"),
                                                 "staged_path": .string("files/folder.png")]),
                                        .object(["display_name": .string("movie"), "mime_type": .string("video/mp4"),
                                                 "byte_length": .integer(123), "staged_path": .string("files/movie")])
                                     ])])))
        let files = try XCTUnwrap(store.items.first?.attachments)
        XCTAssertEqual(files.first?.kind, .directory)
        XCTAssertEqual(files.first?.path, "files/folder.png")
        XCTAssertNil(files.first?.media)
        XCTAssertEqual(files.last?.byteLength, 123)
        XCTAssertEqual(files.last?.mimeType, "video/mp4")
        XCTAssertEqual(files.last?.media, .video)
    }

    func testMarkdownLines() async {
        for rule in ["---", "***", "___"] { XCTAssertEqual(MarkdownBlock.Line(rule), .rule) }
        for bullet in ["-", "*", "+"] { XCTAssertEqual(MarkdownBlock.Line(bullet + " **項目**"), .list("•", "**項目**")) }
        XCTAssertEqual(MarkdownBlock.Line("12. 項目"), .list("12.", "項目"))
        XCTAssertEqual(MarkdownBlock.Line("## 見出し"), .heading(2, "見出し"))
        XCTAssertEqual(MarkdownBlock.Line("> 引用"), .quote(" 引用"))
        XCTAssertEqual(MarkdownBlock.Line("1.2"), .text("1.2"))
    }

    func testMixedMediaBlocks() async {
        let images = "![図](a.png) [動画](b.mov)\n`c.jpg`"
        let mixed = "本文 ![図](a.png)\n[資料](a.md)\n[外部](https://example.org/b.jpg)"
        let text = images + "\n" + mixed + "\n`d.mp4`\n```\n---\n" + images + "\n```\n![図](e.png)"
        XCTAssertEqual(MarkdownBlock.split(images), [.prose(images)])
        XCTAssertEqual(MarkdownBlock.split("![図](a.png)\n\n`c.jpg`", groupMedia: true),
                       [.media(["a.png", "c.jpg"])])
        XCTAssertEqual(MarkdownBlock.split(text, groupMedia: true), [
            .media(["a.png", "b.mov", "c.jpg"]), .prose("本文 ![図](a.png)"),
            .prose("[資料](a.md)\n[外部](https://example.org/b.jpg)"), .media(["d.mp4"]),
            .code("---\n" + images, language: ""), .media(["e.png"])
        ])
    }

    func testMarkdownBlocks() async {
        let fence = "```"
        let text = "前文\n\(fence)swift\n  a\n\(fence)\n本文\n\(fence)\nb\n\(fence)\n\(fence)sh\nc"
        XCTAssertEqual(MarkdownBlock.split(text), [.prose("前文"), .code("  a", language: "swift"), .prose("本文"), .code("b", language: ""), .code("c", language: "sh")])
    }

    func testMarkdownTableAlignmentAndRowNormalization() async {
        let text = """
           | 左 | 中央 | 右 |
           | :--- | :---: | ---: |
           | A | | C |
        B | D
           | E | F | G | H |
        """
        XCTAssertEqual(MarkdownBlock.split(text), [
            .table(.init(headers: ["左", "中央", "右"], alignments: [.leading, .center, .trailing],
                         rows: [["A", "", "C"], ["B", "D", ""], ["E", "F", "G"]]))
        ])
    }

    func testMarkdownTableOuterPipesAreOptional() async {
        for header in ["A | B", "| A | B", "A | B |", "| A | B |"] {
            for delimiter in ["- | -", "| - | -", "- | - |", "| - | - |"] {
                XCTAssertEqual(MarkdownBlock.split(header + "\n" + delimiter), [
                    .table(.init(headers: ["A", "B"], alignments: [.leading, .leading], rows: []))
                ])
            }
        }
        XCTAssertEqual(MarkdownBlock.split("A |\n| -\n| B"), [
            .table(.init(headers: ["A"], alignments: [.leading], rows: [["B"]]))
        ])
    }

    func testMarkdownTablePipesInCodeAndAfterBackslashes() async {
        let text = #"""
        | A | B | C |
        | - | - | - |
        | a \| b | c \\| d |
        | e \\\| f | `a \| b` | ``a ` | b`` |
        | `未閉鎖 | `a | b` | c |
        """#
        XCTAssertEqual(MarkdownBlock.split(text), [
            .table(.init(headers: ["A", "B", "C"], alignments: [.leading, .leading, .leading],
                         rows: [["a | b", #"c \\"#, "d"],
                                [#"e \\| f"#, "`a | b`", "``a ` | b``"],
                                ["`未閉鎖 | `a", "b`", "c"]]))
        ])
        let unclosed = "| A | B |\n| - | - |\n| ``未閉鎖 | `a|b` |"
        XCTAssertEqual(MarkdownBlock.split(unclosed), [
            .table(.init(headers: ["A", "B"], alignments: [.leading, .leading], rows: [["``未閉鎖", "`a|b`"]]))
        ])
    }

    func testMarkdownTableRejectsInvalidHeadersAndDelimiters() async {
        let inputs = [
            "---", "見出し\n---", "A | B\n| --- |", "A\n| --- |", "A |\n---",
            "A | B\n| --- | : |", "A | B\n| --- | - - |", "A | B\n| --- | |",
            "| A | B |\n    | - | - |", "    | A | B |\n| - | - |", "\t| A |\n| - |",
            #"A \| B"# + "\n| - |", "`A | B`\n| - |", "|\n|"
        ]
        for input in inputs {
            XCTAssertEqual(MarkdownBlock.split(input), [.prose(input)], input)
        }
    }

    func testMarkdownTableReturnsBoundaryLinesToBlockParser() async {
        let start = "| A |\n| - |\n| B |\n"
        let table = MarkdownBlock.table(.init(headers: ["A"], alignments: [.leading], rows: [["B"]]))
        for boundary in ["# 見出し | C", "> 引用 | C", "- 項目 | C", "1. 項目 | C", "---", "通常本文",
                         "    | C |", "`C | D`", #"C \| D"#, "\n| C |"] {
            XCTAssertEqual(MarkdownBlock.split(start + boundary), [table, .prose(boundary)], boundary)
        }
        XCTAssertEqual(MarkdownBlock.split(start + "```swift | C\nD\n```"),
                       [table, .code("D", language: "swift")])
    }

    func testMarkdownTableStreamingAndCRLF() async {
        let header = "A | B"
        let unfinished = header + "\r\n- | -"
        let table = MarkdownBlock.table(.init(headers: ["A", "B"], alignments: [.leading, .leading], rows: []))
        XCTAssertEqual(MarkdownBlock.split(header, streaming: true), [.prose(header)])
        XCTAssertEqual(MarkdownBlock.split(unfinished, streaming: true), [.prose("A | B\n- | -")])
        XCTAssertEqual(MarkdownBlock.split(unfinished, streaming: false), [table])
        XCTAssertEqual(MarkdownBlock.split(unfinished + "\r\n", streaming: true), [table])
        XCTAssertEqual(MarkdownBlock.split(unfinished + "\r\nC | D", streaming: true), [
            .table(.init(headers: ["A", "B"], alignments: [.leading, .leading], rows: [["C", "D"]]))
        ])
    }

    func testMarkdownTableIsIgnoredInsideCodeFences() async {
        let lines = "| A |\n| - |\n| B |"
        let fence = "```"
        XCTAssertEqual(MarkdownBlock.split(fence + "md\n" + lines), [.code(lines, language: "md")])
        XCTAssertEqual(MarkdownBlock.split(fence + "\n" + lines + "\n" + fence + "\n" + lines), [
            .code(lines, language: ""),
            .table(.init(headers: ["A"], alignments: [.leading], rows: [["B"]]))
        ])
    }

    func testMarkdownTableKeepsLocalReferencesWithGroupedMedia() async {
        let tableText = """
        | ![図](table.png) | [資料](readme.md) |
        | - | - |
        | `table.png` | ![外部](https://example.org/remote.png) | [余剰](discarded.txt) |
        | [動画](table.mov)
        """
        let text = "![前](before.png)\n" + tableText + "\n![後](after.png)"
        let blocks = MarkdownBlock.split(text, groupMedia: true)
        guard blocks.count == 3, case .table(let table) = blocks[1] else {
            return XCTFail("画像やファイル参照を含む行を表のセルとして保持する")
        }
        XCTAssertEqual(blocks[0], .media(["before.png"]))
        XCTAssertEqual(blocks[2], .media(["after.png"]))
        XCTAssertEqual(MarkdownBlock.split(tableText), [.table(table)])
        XCTAssertEqual(table.rows, [["`table.png`", "![外部](https://example.org/remote.png)"],
                                    ["[動画](table.mov)", ""]])
        let cells = ([table.headers] + table.rows).joined().joined(separator: "\n")
        XCTAssertEqual(FilePreview.mediaPaths(in: cells), ["table.png", "table.mov"])
        let prose = "本文 [資料](readme.md#L2) と \u{60}src/a.rs\u{60}"
        XCTAssertEqual(MarkdownBlock.split(prose, groupMedia: true), [.prose(prose)])
        XCTAssertEqual(FilePreview.mediaPaths(in: prose), [])
    }
}

import Foundation
import XCTest
@testable import NexumViewerCore

@MainActor
final class ViewerTimelineCacheStoreTests: XCTestCase {
    func testRestoreAndScopeIsolation() throws {
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let first = ViewerTimelineCacheStore(cacheDirectory: directory)
        first.configure(groupID: "group", selfPeerID: "self", role: .member)
        let snapshot = timelineSnapshot()
        first.writer(peerID: "pc", sessionID: "s")(snapshot)

        let second = ViewerTimelineCacheStore(cacheDirectory: directory)
        for (group, participant, role) in [
            ("other", "self", PeerGroupRole.member), ("group", "other", .member),
            ("group", "self", .viewer), ("group", "self", .unknown("member"))
        ] {
            second.configure(groupID: group, selfPeerID: participant, role: role)
            XCTAssertNil(second.load(peerID: "pc", sessionID: "s"))
        }
        second.configure(groupID: "group", selfPeerID: "self", role: .member)
        XCTAssertNil(second.load(peerID: "other", sessionID: "s"))
        XCTAssertEqual(second.load(peerID: "pc", sessionID: "s"), snapshot)
    }

    func testTruncationAndOversizedNewestItem() throws {
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let cache = ViewerTimelineCacheStore(cacheDirectory: directory)
        cache.configure(groupID: "group", selfPeerID: "self", role: .viewer)
        let write = cache.writer(peerID: "pc", sessionID: "s")
        var snapshot = timelineSnapshot(text: String(repeating: "a", count: 300 * 1024))
        snapshot.items.insert(timelineSnapshot(text: String(repeating: "b", count: 300 * 1024)).items[0], at: 0)
        write(snapshot)

        let restored = try XCTUnwrap(cache.load(peerID: "pc", sessionID: "s"))
        XCTAssertEqual(restored.items, Array(snapshot.items.suffix(1)))
        XCTAssertFalse(restored.isCompleteTail)
        XCTAssertEqual(restored.syncedAfterSeqID, snapshot.syncedAfterSeqID)
        XCTAssertLessThanOrEqual(try fileSizes(in: directory).reduce(0, +), 512 * 1024)
        let oversized = timelineSnapshot(text: String(repeating: "c", count: 512 * 1024))
        write(oversized)
        cache.writer(peerID: "pc", sessionID: "new")(oversized)
        XCTAssertNil(cache.load(peerID: "pc", sessionID: "new"))
        XCTAssertEqual(cache.load(peerID: "pc", sessionID: "s"), restored)
    }

    func testCountAndTotalSizeEvictLeastRecentlyUsed() throws {
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let cache = ViewerTimelineCacheStore(cacheDirectory: directory)
        cache.configure(groupID: "group", selfPeerID: "self", role: .viewer)
        cache.writer(peerID: "pc", sessionID: "old")(timelineSnapshot())
        let old = try XCTUnwrap(try cacheFiles(in: directory).first)
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: old.path)
        for id in 0..<20 { cache.writer(peerID: "pc", sessionID: String(id))(timelineSnapshot()) }
        XCTAssertFalse(FileManager.default.fileExists(atPath: old.path))
        XCTAssertEqual(try cacheFiles(in: directory).count, 20)

        cache.clearCurrentScope()
        let large = timelineSnapshot(text: String(repeating: "x", count: 500 * 1024))
        cache.writer(peerID: "pc", sessionID: "old")(large)
        let oldLarge = try XCTUnwrap(try cacheFiles(in: directory).first)
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: oldLarge.path)
        for id in 0..<16 { cache.writer(peerID: "pc", sessionID: String(id))(large) }
        let sizes = try fileSizes(in: directory)
        XCTAssertFalse(FileManager.default.fileExists(atPath: oldLarge.path))
        XCTAssertEqual(sizes.count, 16)
        XCTAssertLessThanOrEqual(sizes.reduce(0, +), 8 * 1024 * 1024)
    }

    func testCorruptionAndRevokedWriters() throws {
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let cache = ViewerTimelineCacheStore(cacheDirectory: directory)
        cache.configure(groupID: "group", selfPeerID: "self", role: .member)
        let stale = cache.writer(peerID: "pc", sessionID: "s")
        stale(timelineSnapshot())
        let file = try XCTUnwrap(try cacheFiles(in: directory).first)
        try Data("{".utf8).write(to: file)
        XCTAssertNil(cache.load(peerID: "pc", sessionID: "s"))
        XCTAssertFalse(FileManager.default.fileExists(atPath: file.path))
        stale(timelineSnapshot())
        cache.remove(peerID: "pc", sessionID: "s")
        stale(timelineSnapshot())
        XCTAssertNil(cache.load(peerID: "pc", sessionID: "s"))

        let memberWrite = cache.writer(peerID: "pc", sessionID: "s")
        memberWrite(timelineSnapshot())
        cache.clearCurrentScope()
        cache.configure(groupID: "group", selfPeerID: "self", role: .viewer)
        memberWrite(timelineSnapshot())
        XCTAssertTrue(try cacheFiles(in: directory).isEmpty)
        let viewerWrite = cache.writer(peerID: "pc", sessionID: "s")
        viewerWrite(timelineSnapshot())
        cache.clearAll()
        viewerWrite(timelineSnapshot())
        XCTAssertFalse(FileManager.default.fileExists(atPath: directory.path))
    }

    func testOnlyDisplayFieldsAreSerialized() async throws {
        let directory = temporaryTimelineDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let cache = ViewerTimelineCacheStore(cacheDirectory: directory)
        cache.configure(groupID: "group", selfPeerID: "self", role: .member)
        let events: [PeerJSON] = [
            .object(["kind": .string("user_message"), "content": .string("表示する本文"), "private": .string("hidden-input"),
                     "attachments": .array([.object(["display_name": .string("image.png"),
                                                    "staged_path": .string("attachment/image.png"),
                                                    "kind": .string("image"), "data": .string("binary-marker")])])]),
            .object(["kind": .string("secret_input"), "content": .string("secret-marker")]),
            .object(["kind": .string("tool_call_requested"), "call_id": .string("call"), "tool_name": .string("tool"),
                     "arguments_json": .string("argument-marker")]),
            .object(["kind": .string("tool_call_output_delta"), "call_id": .string("call"), "delta": .string("output-marker")]),
        ]
        let rows = events.enumerated().map {
            ViewerAgentEvent(seqID: UInt64($0.offset + 1), sessionID: "s", turnID: nil, event: $0.element, createdAtMs: 1)
        }
        let timeline = SessionTimelineStore(peerID: "pc", sessionID: "s",
                                            writeSnapshot: cache.writer(peerID: "pc", sessionID: "s")) { _, _ in
            ViewerSessionEventsResult(events: rows, hasMore: false)
        }
        await timeline.refresh()
        let file = try XCTUnwrap(try cacheFiles(in: directory).first)
        let json = try String(contentsOf: file, encoding: .utf8)
        for marker in ["hidden-input", "binary-marker", "secret-marker", "argument-marker", "output-marker",
                       "arguments_json", "staged_path", "display_name", "\"event\""] {
            XCTAssertFalse(json.contains(marker), marker)
        }
        let snapshot = try XCTUnwrap(cache.load(peerID: "pc", sessionID: "s"))
        XCTAssertEqual(snapshot.items.map(\.text), ["表示する本文", "tool"])
        XCTAssertEqual(snapshot.items.first?.attachments.first?.path, "attachment/image.png")
        XCTAssertEqual(snapshot.items.last?.status, .running)
    }

    private func fileSizes(in directory: URL) throws -> [Int] {
        try cacheFiles(in: directory).map { try $0.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0 }
    }

    private func cacheFiles(in directory: URL) throws -> [URL] {
        try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil).flatMap {
            try FileManager.default.contentsOfDirectory(at: $0, includingPropertiesForKeys: nil)
        }.filter { $0.pathExtension == "json" }
    }
}

func temporaryTimelineDirectory() -> URL {
    FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
}

func timelineSnapshot(text: String = "保存済み", complete: Bool = true, serverUpdatedAtMs: Int64 = 10) -> CachedTimelineSnapshot {
    let item = CachedTimelineItem(id: "s10", kind: .assistant, turnID: "turn-001", text: text, streaming: true,
                                  createdAtMs: 1, attachments: [], callID: nil, status: nil)
    return CachedTimelineSnapshot(items: [item], syncedAfterSeqID: 10, beforeSeqID: 5, hasMore: true,
                                  isCompleteTail: complete, serverUpdatedAtMs: serverUpdatedAtMs, cachedAtMs: 1)
}

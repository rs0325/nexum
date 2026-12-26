import XCTest
@testable import NexumViewerCore

final class SessionControlsTests: XCTestCase {
    func testSessionTone() {
        XCTAssertEqual(SessionTone(status: "running"), .running)
        XCTAssertEqual(SessionTone(status: "running", blocking: true), .attention)
        XCTAssertEqual(SessionTone(status: "idle", blocking: true), .attention)
        XCTAssertEqual(SessionTone(status: "done"), .idle)
        XCTAssertEqual(SessionTone(status: "idle"), .idle)
        XCTAssertEqual(SessionTone(status: "lease_wait", blocking: true), .leaseWait)
        XCTAssertEqual(SessionTone(status: "lease-wait"), .leaseWait)
        XCTAssertEqual(SessionTone(status: "error", blocking: true), .error)
        XCTAssertEqual(SessionTone(status: "stopped"), .stopped)
    }

    private func session(_ id: String, _ updated: Int, _ status: String = "idle",
                         completed: Bool = false) throws -> ViewerSessionSummary {
        let json = """
        {"session_id":"\(id)","workspace_id":"ws","driver_id":"d","title":"会話","target":{},
         "status":"\(status)","created_at_ms":1,"updated_at_ms":\(updated),"completed_at_ms":\(completed ? "1" : "null")}
        """
        return try JSONDecoder().decode(ViewerSessionSummary.self, from: Data(json.utf8))
    }

    func testAutomaticSelectionAcrossSnapshots() throws {
        var resolver = ActiveSessionResolver()
        let idle = try session("new", 10)
        let done = try session("done", 11, completed: true)
        let running = try session("live", 5, "running")
        XCTAssertNil(resolver.resolve([:]))
        XCTAssertEqual(resolver.resolve(["a": [idle, done]])?.sessionID, "new")
        XCTAssertEqual(resolver.resolve(["a": [idle, done], "b": [running]])?.sessionID, "live")
        XCTAssertEqual(resolver.resolve(["a": [done]])?.sessionID, "done")
    }

    func testDelayedRestoreManualSelectionAndDeletion() throws {
        let a = PeerSessionID(peerID: "a", sessionID: "same")
        let b = PeerSessionID(peerID: "b", sessionID: "same")
        let older = try session("same", 1)
        let newer = try session("same", 2, "running")
        var resolver = ActiveSessionResolver(saved: b)
        XCTAssertEqual(resolver.resolve(["a": [newer]]), a)
        XCTAssertEqual(resolver.preferred, b)
        XCTAssertEqual(resolver.resolve(["a": [newer], "b": [older]]), b)
        resolver.select(a)
        XCTAssertEqual(resolver.resolve(["a": [older], "b": [newer]]), a)
        XCTAssertEqual(resolver.resolve(["a": [], "b": [newer]]), b)
        XCTAssertNil(resolver.preferred)
        XCTAssertNil(resolver.resolve(["a": [], "b": []]))
    }

    func testAttachmentPinsAutomaticSelectionBeforeAndAfterDeletion() throws {
        var resolver = ActiveSessionResolver()
        let idle = try session("same", 1)
        let running = try session("same", 2, "running")
        let initial = try XCTUnwrap(resolver.resolve(["a": [idle]]))
        resolver.beginAttachment(for: initial, active: initial)
        XCTAssertEqual(resolver.resolve(["a": [idle], "b": [running]]), initial)

        let replacement = try XCTUnwrap(resolver.resolve(["a": [], "b": [idle]]))
        XCTAssertEqual(replacement.peerID, "b")
        resolver.beginAttachment(for: replacement, active: replacement)
        resolver.beginAttachment(for: initial, active: replacement)
        XCTAssertEqual(resolver.resolve(["a": [running], "b": [idle]]), replacement)
    }

    func testFileKinds() {
        let examples: [FileKind: String] = [
            .directory: "src/", .rust: "src/lib.rs#L10-L20", .typescript: "App.TSX?raw",
            .javascript: "index.cjs", .python: "types.pyi", .style: "theme.less", .markup: "App.vue",
            .script: "tools\\Dockerfile", .config: ".env.local", .doc: "LICENSE", .image: "photo.JPEG"
        ]
        XCTAssertEqual(examples.count, FileKind.allCases.count)
        for (kind, path) in examples { XCTAssertEqual(FileKind(path: path), kind) }
        XCTAssertEqual(FileKind(path: "dir.ts", isDirectory: true), .directory)
        XCTAssertEqual(FileKind(path: ".env.js"), .javascript)
        XCTAssertNil(FileKind(path: "README"))
        XCTAssertNil(FileKind(path: "rs"))
    }

    func testCatalogRespectsDriverAndProvider() {
        func provider(_ name: String, _ driver: String, enabled: Bool = true) -> PeerJSON {
            .object(["provider_id": .string(name), "driver_id": .string(driver), "enabled": .bool(enabled),
                     "display_name": .string("接続 " + name), "default_model_id": .string("m"),
                     "default_reasoning_effort": .string("medium"),
                     "available_models": .array([.object(["model_id": .string("m"), "display_name": .string("モデル")])])])
        }
        let catalog = SessionCatalog(drivers: [], connections: [
            provider("one", "nexum-harness"), provider("two", "nexum-harness"),
            provider("disabled", "nexum-harness", enabled: false), provider("cli", "external")
        ])
        XCTAssertEqual(catalog.models(for: "nexum-harness").map(\.id), ["one::m", "two::m"])
        XCTAssertEqual(catalog.models(for: "external").map(\.id), ["m"])
        XCTAssertTrue(catalog.models(for: "missing").isEmpty)
        let defaults = catalog.metadata(driver: "external", model: nil, effort: nil)
        XCTAssertEqual(defaults.model, "モデル")
        XCTAssertEqual(defaults.effort, "medium")
        let explicit = catalog.metadata(driver: "nexum-harness", model: "two::m", effort: "high")
        XCTAssertEqual(explicit.provider, "接続 two")
        XCTAssertEqual(explicit.effort, "high")
    }

    func testSnapshotDriverCapabilitiesAndDisabledProviders() throws {
        let json = """
        [{"driver_id":"d","display_name":"テスト","availability":{"available":true},
          "capabilities":{"supports_streaming":true,"supports_native_resume":false,
          "supports_fork_session":false,"supports_cancel":true,"supports_remote_target":false,
          "supports_mid_turn_steer":true,"auth_layer":"mock"}}]
        """
        let drivers = try JSONDecoder().decode([PeerJSON].self, from: Data(json.utf8))
        let catalog = SessionCatalog(drivers: drivers, connections: [])
        XCTAssertEqual(catalog.drivers.first?.capabilities.supportsMidTurnSteer, true)
        let disabled = PeerJSON.object(["driver_id": .string("d"), "enabled": .bool(false)])
        XCTAssertTrue(SessionCatalog(drivers: drivers, connections: [disabled]).drivers.isEmpty)
    }

    func testComposerTransitionsAndAttachmentOnly() {
        for status in ["idle", "running", "error", "stopped"] {
            XCTAssertEqual(ComposerAction.resolve(role: .viewer, status: status, supportsSteer: true), .disabled)
        }
        let idle = ComposerAction.resolve(role: .member, status: "idle", supportsSteer: false)
        XCTAssertEqual(idle, .send)
        XCTAssertFalse(idle.canSubmit("  \n", hasAttachments: false))
        XCTAssertTrue(idle.canSubmit("", hasAttachments: true))
        let running = ComposerAction.resolve(role: .member, status: "running", supportsSteer: false)
        XCTAssertEqual(running, .interruptOnly)
        XCTAssertFalse(running.canSubmit("追加", hasAttachments: true))
        XCTAssertEqual(ComposerAction.resolve(role: .member, status: "running", supportsSteer: true), .steer)
        XCTAssertTrue(ComposerAction.steer.canSubmit("", hasAttachments: true))
        XCTAssertEqual(ComposerAction.resolve(role: .member, status: "stopped", supportsSteer: true), .disabled)
    }

    func testCompletionUsesOnlyFinalToken() throws {
        XCTAssertNil(PromptCompletion("name@example.test"))
        XCTAssertNil(PromptCompletion("@file "))
        let file = try XCTUnwrap(PromptCompletion("調査\n@資料/例"))
        XCTAssertTrue(file.file)
        XCTAssertEqual(file.query, "資料/例")
        XCTAssertEqual(file.inserting("資料/例.md", into: "調査\n@資料/例"), "調査\n@資料/例.md ")
        let skill = try XCTUnwrap(PromptCompletion("$"))
        XCTAssertFalse(skill.file)
        XCTAssertEqual(skill.inserting("review", into: "$"), "$review ")
    }

    func testAttachmentAndEncodedFrameLimits() {
        XCTAssertNoThrow(try AttachmentLimit.check(3_000_000))
        XCTAssertThrowsError(try AttachmentLimit.check(3_000_001)) {
            XCTAssertTrue(sessionErrorMessage($0).contains("3.0 MB"))
        }
        XCTAssertNoThrow(try PeerClient.checkFrameSize(4_194_304))
        XCTAssertThrowsError(try PeerClient.checkFrameSize(4_194_305)) {
            XCTAssertTrue(sessionErrorMessage($0).contains("4 MiB"))
        }
    }

    func testRPCFailureRetainsCodeAndDetail() {
        let text = sessionErrorMessage(PeerClientError.rpcFailure(JsonRpcError(code: "conflict", message: "busy")))
        XCTAssertTrue(text.contains("更新"))
        XCTAssertTrue(text.contains("conflict"))
        XCTAssertTrue(text.contains("busy"))
    }
}

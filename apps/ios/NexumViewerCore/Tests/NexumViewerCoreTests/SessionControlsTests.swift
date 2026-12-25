import XCTest
@testable import NexumViewerCore

final class SessionControlsTests: XCTestCase {
    func testCatalogRespectsDriverAndProvider() {
        func provider(_ name: String, _ driver: String, enabled: Bool = true) -> PeerJSON {
            .object(["provider_id": .string(name), "driver_id": .string(driver), "enabled": .bool(enabled),
                     "available_models": .array([.object(["model_id": .string("m"), "display_name": .string("モデル")])])])
        }
        let catalog = SessionCatalog(drivers: [], connections: [
            provider("one", "nexum-harness"), provider("two", "nexum-harness"),
            provider("disabled", "nexum-harness", enabled: false), provider("cli", "external")
        ])
        XCTAssertEqual(catalog.models(for: "nexum-harness").map(\.id), ["one::m", "two::m"])
        XCTAssertEqual(catalog.models(for: "external").map(\.id), ["m"])
        XCTAssertTrue(catalog.models(for: "missing").isEmpty)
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

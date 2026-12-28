import Foundation
import XCTest
@testable import NexumViewerCore

final class PeerContractsTests: XCTestCase {
    func testWireFrameJSONTypes() throws {
        let json = """
        {"values":[null,true,false,0,1,-1,9223372036854775807,9223372036854775808,
                   18446744073709551615,1.25,1.0,{"nested":{"key":"値"}}]}
        """
        let frame = try PeerWireFrame.decode(from: Data(json.utf8))
        XCTAssertEqual(frame.fields["values"], .array([
            .null, .bool(true), .bool(false), .integer(0), .integer(1), .integer(-1),
            .integer(.max), .unsigned(UInt64(Int64.max) + 1), .unsigned(.max), .number(1.25), .number(1),
            .object(["nested": .object(["key": .string("値")])])
        ]))
        XCTAssertThrowsError(try PeerWireFrame.decode(from: Data("[]".utf8)))
    }

    func testHealthAndJoinRequestFixtures() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../../crates/nexumd/tests/fixtures/peer_viewer_wire")
        let decoder = JSONDecoder()
        let health = try decoder.decode(PeerHealthResponse.self, from: Data(contentsOf: root.appendingPathComponent("peer_health_response.json")))
        XCTAssertTrue(health.ok)
        XCTAssertEqual(health.supportsViewerRole, true)
        let request = try decoder.decode(PeerJoinRequest.self, from: Data(contentsOf: root.appendingPathComponent("peer_join_request.json")))
        XCTAssertEqual(request.peerID, "viewer-ios-001")
        XCTAssertNil(request.expectedRole)
        let encoded = try JSONEncoder().encode(PeerJoinRequest(inviteCode: "code", peerID: "peer", displayName: "viewer"))
        XCTAssertEqual(try decoder.decode(PeerJoinRequest.self, from: encoded).expectedRole, .viewer)
    }

    func testUnknownRoleRoundTrip() throws {
        let role = try JSONDecoder().decode(PeerGroupRole.self, from: Data(#""future""#.utf8))
        XCTAssertEqual(role, .unknown("future"))
        XCTAssertEqual(try JSONDecoder().decode(PeerGroupRole.self, from: JSONEncoder().encode(role)), role)
    }

    func testJoinResponseRejectsMissingOrUnknownRole() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../../crates/nexumd/tests/fixtures/peer_viewer_wire")
        let data = try Data(contentsOf: root.appendingPathComponent("peer_join_response.json"))
        var response = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        response.removeValue(forKey: "role")
        XCTAssertThrowsError(try JSONDecoder().decode(PeerJoinResponse.self, from: JSONSerialization.data(withJSONObject: response)))
        response["role"] = "future"
        XCTAssertThrowsError(try JSONDecoder().decode(PeerJoinResponse.self, from: JSONSerialization.data(withJSONObject: response)))
    }

    func testOperationContracts() throws {
        let decoder = JSONDecoder()
        let encoded = try JSONEncoder().encode(PromptAttachmentInput.hostPath(path: "file.txt", kind: .textFile))
        let value = try decoder.decode(PeerJSON.self, from: encoded)
        XCTAssertEqual(value, .object(["source": .string("host_path"), "path": .string("file.txt"), "kind": .string("text_file")]))
        let steer = try decoder.decode(SessionSteerResult.self, from: Data(#"{"turn_id":"t","accepted_seq_id":1,"delivery":"started_new_turn"}"#.utf8))
        XCTAssertEqual(steer.delivery, .startedNewTurn)
        let diff = try decoder.decode(WorktreeDiffResult.self, from: Data(#"{"worktree_path":"p","staged":false,"diff_text":"","truncated":false,"total_bytes":0,"files":[{"path":"f","additions":1,"deletions":0,"is_binary":false}]}"#.utf8))
        XCTAssertEqual(diff.files.first?.additions, 1)
        let image = try decoder.decode(FsPreviewImageResult.self, from: Data(#"{"mime_type":"image/png","byte_length":1,"data_base64":"AA=="}"#.utf8))
        XCTAssertEqual(image.mimeType, "image/png")
        let decision = try decoder.decode(PeerJSON.self, from: JSONEncoder().encode(AttentionDecision.selectOption("yes")))
        XCTAssertEqual(decision, .object(["kind": .string("select_option"), "option_id": .string("yes")]))
        var create = SessionCreateParams(driverID: "driver")
        create.permissionMode = .fullAccess
        let params = try decoder.decode(PeerJSON.self, from: JSONEncoder().encode(create))
        XCTAssertEqual(params, .object(["driver_id": .string("driver"), "permission_mode": .string("full_access")]))
    }

    func testAllWireFixturesRoundTrip() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../../crates/nexumd/tests/fixtures/peer_viewer_wire")
        let files = try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "json" }.sorted { $0.lastPathComponent < $1.lastPathComponent }
        XCTAssertEqual(files.count, 14)
        let decoder = JSONDecoder()
        let encoder = JSONEncoder()
        for file in files {
            let data = try Data(contentsOf: file)
            let encoded: Data
            switch file.lastPathComponent {
            case "peer_health_response.json":
                let value = try decoder.decode(PeerHealthResponse.self, from: data)
                XCTAssertEqual(value.supportsViewerRole, true)
                encoded = try encoder.encode(value)
            case "peer_join_request.json":
                let value = try decoder.decode(PeerJoinRequest.self, from: data)
                XCTAssertFalse(value.peerID.isEmpty)
                encoded = try encoder.encode(value)
            case "peer_join_response.json":
                let value = try decoder.decode(PeerJoinResponse.self, from: data)
                XCTAssertEqual(value.role, .viewer)
                XCTAssertEqual(value.members.count, 2)
                encoded = try encoder.encode(value)
            default:
                let value = try decoder.decode(PeerWireFrame.self, from: data)
                XCTAssertNotNil(value.kind, file.lastPathComponent)
                encoded = try encoder.encode(value)
            }
            let before = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? NSDictionary)
            let after = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? NSDictionary)
            XCTAssertEqual(before, after, file.lastPathComponent)
        }
    }

    func testUnknownWireVariantIsPreserved() throws {
        let data = Data(#"{"kind":"future","value":{"x":1}}"#.utf8)
        let frame = try JSONDecoder().decode(PeerWireFrame.self, from: data)
        XCTAssertEqual(frame.kind, "future")
        XCTAssertEqual(try JSONDecoder().decode(PeerWireFrame.self, from: JSONEncoder().encode(frame)), frame)
    }

    func testTypedSnapshotAndRPCResults() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../../crates/nexumd/tests/fixtures/peer_viewer_wire")
        let decoder = JSONDecoder()
        let snapshot = try decoder.decode(PeerSnapshot.self, from: Data(contentsOf: root.appendingPathComponent("wire_snapshot.json")))
        XCTAssertEqual(snapshot.workspaces.first?.workspaceID, "ws-001")
        XCTAssertEqual(snapshot.sessions.first?.sessionID, "sess-001")
        let data = try Data(contentsOf: root.appendingPathComponent("wire_rpc_response_ok.json"))
        let frame = try PeerWireFrame.decode(from: data)
        XCTAssertEqual(frame, try decoder.decode(PeerWireFrame.self, from: data))
        let result = try XCTUnwrap(frame.fields["result"])
        let events = try decoder.decode(ViewerSessionEventsResult.self, from: JSONEncoder().encode(result))
        XCTAssertEqual(events.events.count, 7)
        XCTAssertEqual(events.oldestSeqID, 1)
        XCTAssertEqual(events.nextAfterSeqID, 7)
        let localEvent = try decoder.decode(PeerWireFrame.self, from: Data(contentsOf: root.appendingPathComponent("wire_local_event_agent_event.json")))
        if case .object(let payload) = localEvent.fields["event"] {
            XCTAssertEqual(payload["seq_id"]?.uint64, 6)
        } else {
            XCTFail("agent_event payload missing")
        }
    }
}

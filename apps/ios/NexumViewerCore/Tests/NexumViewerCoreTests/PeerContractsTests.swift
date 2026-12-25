import Foundation
import XCTest
@testable import NexumViewerCore

final class PeerContractsTests: XCTestCase {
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
        let frame = try decoder.decode(PeerWireFrame.self, from: Data(contentsOf: root.appendingPathComponent("wire_rpc_response_ok.json")))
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

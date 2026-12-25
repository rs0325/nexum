import Foundation
import XCTest
@testable import NexumViewerCore

final class PeerInviteTests: XCTestCase {
    func testInvitePayload() throws {
        let payload = #"{"v":1,"u":"https://example.test","c":"secret","g":"Example","urls":["https://example.test"]}"#
        let encoded = Data(payload.utf8).base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
        let invite = try PeerInvite(uri: "nexum-group://" + encoded)
        XCTAssertEqual(invite.joinURL, "https://example.test")
        XCTAssertEqual(invite.inviteCode, "secret")
        XCTAssertEqual(invite.candidateURLs, ["https://example.test"])
        XCTAssertThrowsError(try PeerInvite(uri: "https://" + encoded))
        XCTAssertThrowsError(try PeerInvite(uri: "nexum-group://invalid!"))
        XCTAssertEqual(try PeerInvite(uri: "nexum-peer://" + encoded + "==").inviteCode, "secret")
    }

    func testIncompleteAndUnsupportedPayloadsAreRejected() {
        for payload in [#"{"v":2,"u":"https://example.test","c":"code","g":"Group"}"#,
                        #"{"v":1,"u":"","c":"code","g":"Group"}"#,
                        #"{"v":1,"u":"https://example.test","c":"","g":"Group"}"#,
                        #"{"v":1,"u":"https://example.test","g":"Group"}"#] {
            let encoded = Data(payload.utf8).base64EncodedString().replacingOccurrences(of: "+", with: "-")
                .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
            XCTAssertThrowsError(try PeerInvite(uri: "nexum-group://" + encoded))
        }
    }
}

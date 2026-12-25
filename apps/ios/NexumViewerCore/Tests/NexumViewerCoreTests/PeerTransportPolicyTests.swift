import Foundation
import XCTest
@testable import NexumViewerCore

final class PeerTransportPolicyTests: XCTestCase {
    func testProofVectors() {
        let nonce = "0123456789abcdef0123456789abcdef"
        XCTAssertEqual(PeerTransportPolicy.inviteProof(code: "code", nonce: nonce), "d9d2297d9fdb97a7f662b6bf1f85696c5389234cebf92c7b086866e27c26036e")
        XCTAssertEqual(PeerTransportPolicy.ownerProof(groupID: "group", nonce: nonce), "6e86239fb57e08294e9e23a3ca52ae0563c818ff1e0acdf432d5faec93201562")
        XCTAssertEqual(PeerTransportPolicy.revokedProof(groupID: "group", nonce: nonce), "f0fa703b284acb014e1b8447ad75f18c1fc906305d25636178380ca2dc9c64b8")
    }

    func testHTTPSPreferredAndDowngradeRejected() {
        let input = ["http://192.168.1.4:80", "https://example.test", "http://example.test"]
        XCTAssertEqual(PeerTransportPolicy.candidates(input, httpsRequired: false).map(\.scheme), ["https", "http"])
        XCTAssertEqual(PeerTransportPolicy.candidates(input, httpsRequired: true).map(\.scheme), ["https"])
    }

    func testRedirectIsRejected() {
        let url = URL(string: "https://example.test")!
        let response = HTTPURLResponse(url: url, statusCode: 302, httpVersion: nil, headerFields: ["Location": "http://example.test"])!
        let session = URLSession(configuration: .ephemeral)
        let task = session.dataTask(with: url)
        let expectation = expectation(description: "リダイレクト拒否")
        PeerRedirectDelegate().urlSession(session, task: task, willPerformHTTPRedirection: response, newRequest: URLRequest(url: url)) { request in
            XCTAssertNil(request)
            expectation.fulfill()
        }
        wait(for: [expectation], timeout: 1)
        session.invalidateAndCancel()
    }
}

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

    func testPrivateAndVPNHosts() {
        let suffixes = ["localhost", "local", "lan", "home.arpa", "internal", "intranet", "corp", "home", "localdomain", "priv", "vpn", "ts.net", "netbird.cloud", "netbird.selfhosted", "zt"]
        let input = ["http://100.64.0.1", "http://[fd12::1]", "http://[::ffff:100.64.0.1]", "http://machine"]
            + suffixes.map { "http://machine.\($0)" }
        XCTAssertEqual(PeerTransportPolicy.candidates(input, httpsRequired: false).count, input.count)
        XCTAssertEqual(PeerTransportPolicy.candidates([" HTTP://machine./ ", "http://machine"], httpsRequired: false).map(\.absoluteString), ["http://machine"])
    }

    func testForbiddenHosts() {
        let hosts = ["169.254.169.254", "0.0.0.0", "224.0.0.1", "[::]", "[fe80::1]", "[fd00:ec2::254]", "[64:ff9b::169.254.169.254]", "metadata.google.internal", "x.metadata.google.internal", "metadata.goog", "1572395042", "0x5db8d822", "0177.0.0.1"]
        for scheme in ["http", "https"] {
            XCTAssertTrue(PeerTransportPolicy.candidates(hosts.map { "\(scheme)://\($0)" }, httpsRequired: false).isEmpty)
        }
        XCTAssertTrue(PeerTransportPolicy.candidates(["http://8.8.8.8", "http://example.com", "http://ts.net"], httpsRequired: false).isEmpty)
    }

    func testReservedIPv4MatchesServerPolicy() {
        let allowed = ["https://240.0.0.1", "https://254.255.255.255", "https://255.0.0.1"]
        XCTAssertEqual(PeerTransportPolicy.candidates(allowed, httpsRequired: false).count, allowed.count)
        let forbidden = ["https://224.0.0.1", "https://239.255.255.255", "https://255.255.255.255"]
        XCTAssertTrue(PeerTransportPolicy.candidates(forbidden, httpsRequired: false).isEmpty)
        XCTAssertTrue(PeerTransportPolicy.candidates(["http://240.0.0.1"], httpsRequired: false).isEmpty)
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

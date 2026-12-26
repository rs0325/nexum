import CryptoKit
import Darwin
import Foundation

public enum PeerTransportPolicy {
    public static func candidates(_ values: [String], httpsRequired: Bool) -> [URL] {
        var seen = Set<String>()
        let urls = values.compactMap { value -> URL? in
            guard var parts = URLComponents(string: value.trimmingCharacters(in: .whitespacesAndNewlines)), let scheme = parts.scheme?.lowercased(),
                  let host = parts.host?.lowercased(), !host.isEmpty,
                  parts.user == nil, parts.password == nil, parts.query == nil, parts.fragment == nil,
                  parts.path.isEmpty || parts.path == "/",
                  parts.port.map({ (1...65535).contains($0) }) ?? true else { return nil }
            guard scheme == "https" || (scheme == "http" && !httpsRequired),
                  allowed(host, plaintext: scheme == "http") else { return nil }
            parts.scheme = scheme
            parts.host = host.hasSuffix(".") ? String(host.dropLast()) : host
            parts.path = ""
            guard let url = parts.url else { return nil }
            guard seen.insert(url.absoluteString).inserted else { return nil }
            return url
        }
        return urls.filter { $0.scheme?.lowercased() == "https" } + urls.filter { $0.scheme?.lowercased() == "http" }
    }

    private static func forbiddenIPv4(_ b: [UInt8]) -> Bool {
        b[0] == 0 || (b[0] == 169 && b[1] == 254) || (224...239).contains(b[0]) || b == [255, 255, 255, 255]
    }

    private static func localIPv4(_ b: [UInt8]) -> Bool {
        b[0] == 10 || b[0] == 127 || (b[0] == 192 && b[1] == 168)
            || (b[0] == 172 && (16...31).contains(b[1])) || (b[0] == 100 && (64...127).contains(b[1]))
    }

    private static func allowed(_ rawHost: String, plaintext: Bool) -> Bool {
        if rawHost.contains(":") || rawHost.contains("[") || rawHost.contains("]") {
            var host = rawHost
            if host.contains("[") || host.contains("]") {
                guard host.first == "[", host.last == "]" else { return false }
                host = String(host.dropFirst().dropLast())
            }
            guard !host.contains("%") else { return false }
            var address = in6_addr()
            guard host.withCString({ inet_pton(AF_INET6, $0, &address) }) == 1 else { return false }
            let b = withUnsafeBytes(of: &address) { Array($0) }
            let zero = [UInt8](repeating: 0, count: 16)
            let loopback = [UInt8](repeating: 0, count: 15) + [1]
            let mapped = b.prefix(10).allSatisfy { $0 == 0 } && b[10] == 255 && b[11] == 255
            let compatible = b.prefix(12).allSatisfy { $0 == 0 } && b != zero && b != loopback
            let nat64 = Array(b.prefix(12)) == [0, 100, 255, 155, 0, 0, 0, 0, 0, 0, 0, 0]
            let embedded = Array(b.suffix(4))
            let imds: [UInt8] = [0xfd, 0x00, 0x0e, 0xc2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0x54]
            guard b != zero, b[0] != 0xff, !(b[0] == 0xfe && (b[1] & 0xc0) == 0x80), b != imds,
                  !((mapped || compatible || nat64) && forbiddenIPv4(embedded)) else { return false }
            return !plaintext || b == loopback || (b[0] & 0xfe) == 0xfc || (mapped && localIPv4(embedded))
        }
        let host = rawHost.hasSuffix(".") ? String(rawHost.dropLast()) : rawHost
        let labels = host.split(separator: ".", omittingEmptySubsequences: false)
        let octets = labels.compactMap { UInt8($0) }
        if labels.count == 4 && octets.count == 4 && zip(labels, octets).allSatisfy({ String($0.1) == $0.0 }) {
            return !forbiddenIPv4(octets) && (!plaintext || localIPv4(octets))
        }
        var address = in_addr()
        guard host.withCString({ inet_aton($0, &address) }) != 1,
              (1...253).contains(host.utf8.count),
              labels.allSatisfy({ label in
                  (1...63).contains(label.utf8.count) && label.first != "-" && label.last != "-"
                      && label.utf8.allSatisfy { (97...122).contains($0) || (48...57).contains($0) || $0 == 45 }
              }), let last = labels.last, !last.utf8.allSatisfy({ (48...57).contains($0) }),
              host != "metadata.google.internal", !host.hasSuffix(".metadata.google.internal"), host != "metadata.goog" else { return false }
        let suffixes = [".localhost", ".local", ".lan", ".home.arpa", ".internal", ".intranet", ".corp", ".home", ".localdomain", ".priv", ".vpn", ".ts.net", ".netbird.cloud", ".netbird.selfhosted", ".zt"]
        return !plaintext || !host.contains(".") || suffixes.contains(where: host.hasSuffix)
    }

    public static func sha256(_ value: String) -> String {
        SHA256.hash(data: Data(value.utf8)).map { String(format: "%02x", $0) }.joined()
    }
    public static func inviteProof(code: String, nonce: String) -> String {
        sha256("nexum-peer-invite-v1:\(sha256(code)):\(nonce)")
    }
    public static func ownerProof(groupID: String, nonce: String) -> String {
        sha256("nexum-peer-owner-v1:\(groupID):\(nonce)")
    }
    public static func revokedProof(groupID: String, nonce: String) -> String {
        sha256("nexum-peer-revoked-v1:\(groupID):\(nonce)")
    }
}

public final class PeerRedirectDelegate: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    public func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                           newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}

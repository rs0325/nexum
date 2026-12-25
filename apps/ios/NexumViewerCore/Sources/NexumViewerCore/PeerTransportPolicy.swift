import CryptoKit
import Darwin
import Foundation

public enum PeerTransportPolicy {
    public static func candidates(_ values: [String], httpsRequired: Bool) -> [URL] {
        var seen = Set<String>()
        let urls = values.compactMap { value -> URL? in
            guard let parts = URLComponents(string: value), let scheme = parts.scheme?.lowercased(),
                  let host = parts.host?.lowercased(), !host.isEmpty,
                  parts.user == nil, parts.password == nil, parts.query == nil, parts.fragment == nil,
                  parts.path.isEmpty || parts.path == "/", let url = parts.url else { return nil }
            guard scheme == "https" || (scheme == "http" && !httpsRequired && isLocal(host)) else { return nil }
            guard seen.insert(url.absoluteString).inserted else { return nil }
            return url
        }
        return urls.filter { $0.scheme?.lowercased() == "https" } + urls.filter { $0.scheme?.lowercased() == "http" }
    }

    private static func isLocal(_ host: String) -> Bool {
        let host = host.trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        if host == "localhost" || host == "::1" { return true }
        var ipv6 = in6_addr()
        if host.withCString({ inet_pton(AF_INET6, $0, &ipv6) }) == 1 {
            return withUnsafeBytes(of: &ipv6) { ($0[0] & 0xfe) == 0xfc }
        }
        let parts = host.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 4 else { return false }
        let octets = parts.compactMap { UInt8($0) }
        guard octets.count == 4, zip(parts, octets).allSatisfy({ String($0.1) == $0.0 }) else { return false }
        return octets[0] == 10 || octets[0] == 127 || (octets[0] == 192 && octets[1] == 168)
            || (octets[0] == 172 && (16...31).contains(octets[1])) || (octets[0] == 100 && (64...127).contains(octets[1]))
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

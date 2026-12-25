import Foundation

public struct PeerInvite: Sendable {
    public let joinURL: String
    public let inviteCode: String
    public let groupName: String
    public let candidateURLs: [String]

    public enum ParseError: Error {
        case invalidInvite
    }

    private struct Payload: Decodable {
        let v: Int
        let u: String
        let c: String
        let g: String
        let urls: [String]?
    }

    public init(uri: String) throws {
        let trimmed = uri.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let prefix = ["nexum-group://", "nexum-peer://"].first(where: { trimmed.hasPrefix($0) }) else {
            throw ParseError.invalidInvite
        }
        var encoded = String(trimmed.dropFirst(prefix.count))
        while encoded.last == "=" { encoded.removeLast() }
        guard !encoded.isEmpty, encoded.unicodeScalars.allSatisfy({
            ("A"..."Z").contains(String($0)) || ("a"..."z").contains(String($0)) || ("0"..."9").contains(String($0)) || $0 == "-" || $0 == "_"
        }) else { throw ParseError.invalidInvite }
        var base64 = encoded.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        base64 += String(repeating: "=", count: (4 - base64.count % 4) % 4)
        guard let data = Data(base64Encoded: base64),
              let payload = try? JSONDecoder().decode(Payload.self, from: data),
              payload.v == 1,
              !payload.u.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              !payload.c.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw ParseError.invalidInvite
        }
        joinURL = payload.u
        inviteCode = payload.c
        groupName = payload.g
        candidateURLs = payload.urls ?? []
    }
}

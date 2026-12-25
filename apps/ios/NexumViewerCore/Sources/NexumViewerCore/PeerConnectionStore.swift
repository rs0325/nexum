import Foundation

public protocol PeerConnectionStore: Sendable {
    func load(groupID: String) async throws -> PeerConnection?
    func save(_ connection: PeerConnection) async throws
    func delete(groupID: String) async throws
    func hasHTTPSConnection() async throws -> Bool
}

public actor UserDefaultsPeerConnectionStore: PeerConnectionStore {
    private let defaults: UserDefaults
    private let prefix: String

    public init(suiteName: String? = nil, prefix: String = "peer.connection.") {
        self.defaults = suiteName.flatMap(UserDefaults.init(suiteName:)) ?? .standard
        self.prefix = prefix
    }

    public func load(groupID: String) throws -> PeerConnection? {
        guard let data = defaults.data(forKey: prefix + groupID) else { return nil }
        return try JSONDecoder().decode(PeerConnection.self, from: data)
    }

    public func save(_ connection: PeerConnection) throws {
        defaults.set(try JSONEncoder().encode(connection), forKey: prefix + connection.groupID)
    }

    public func delete(groupID: String) {
        defaults.removeObject(forKey: prefix + groupID)
    }

    public func hasHTTPSConnection() throws -> Bool {
        for key in defaults.dictionaryRepresentation().keys where key.hasPrefix(prefix) {
            guard let data = defaults.data(forKey: key) else { throw PeerClientError.invalidResponse }
            if try JSONDecoder().decode(PeerConnection.self, from: data).httpsRequired { return true }
        }
        return false
    }
}

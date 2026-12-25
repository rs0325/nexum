import Foundation

public protocol PeerConnectionStore: Sendable {
    /// 最後に保存した接続先を返す。資格情報の有無は呼び出し側で確認する。
    func current() async throws -> PeerConnection?
    func load(groupID: String) async throws -> PeerConnection?
    func save(_ connection: PeerConnection) async throws
    func delete(groupID: String) async throws
    func hasHTTPSConnection() async throws -> Bool
}

public actor UserDefaultsPeerConnectionStore: PeerConnectionStore {
    private let defaults: UserDefaults
    private let prefix: String
    private var activeKey: String { "active." + prefix }

    public init(suiteName: String? = nil, prefix: String = "peer.connection.") {
        self.defaults = suiteName.flatMap(UserDefaults.init(suiteName:)) ?? .standard
        self.prefix = prefix
    }

    public func load(groupID: String) throws -> PeerConnection? {
        guard let data = defaults.data(forKey: prefix + groupID) else { return nil }
        return try JSONDecoder().decode(PeerConnection.self, from: data)
    }

    public func current() throws -> PeerConnection? {
        guard let id = defaults.string(forKey: activeKey) else { return nil }
        return try load(groupID: id)
    }

    public func save(_ connection: PeerConnection) throws {
        defaults.set(try JSONEncoder().encode(connection), forKey: prefix + connection.groupID)
        defaults.set(connection.groupID, forKey: activeKey)
    }

    public func delete(groupID: String) {
        defaults.removeObject(forKey: prefix + groupID)
        if defaults.string(forKey: activeKey) == groupID {
            defaults.removeObject(forKey: activeKey)
        }
    }

    public func hasHTTPSConnection() throws -> Bool {
        for key in defaults.dictionaryRepresentation().keys where key.hasPrefix(prefix) && key != activeKey {
            guard let data = defaults.data(forKey: key) else { throw PeerClientError.invalidResponse }
            if try JSONDecoder().decode(PeerConnection.self, from: data).httpsRequired { return true }
        }
        return false
    }
}

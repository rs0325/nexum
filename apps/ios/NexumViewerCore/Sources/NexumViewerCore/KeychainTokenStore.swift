import Foundation
import Security

public protocol PeerTokenStore: Sendable {
    func token(for groupID: String) async throws -> String?
    func save(_ token: String, for groupID: String) async throws
    func delete(for groupID: String) async throws
}

public actor InMemoryPeerTokenStore: PeerTokenStore {
    private var tokens: [String: String] = [:]

    public init() {}
    public func token(for groupID: String) -> String? { tokens[groupID] }
    public func save(_ token: String, for groupID: String) { tokens[groupID] = token }
    public func delete(for groupID: String) { tokens.removeValue(forKey: groupID) }
}

public struct KeychainPeerTokenStore: PeerTokenStore {
    public struct KeychainError: Error {
        public let status: OSStatus
    }

    private let service: String

    public init(service: String) {
        self.service = service
    }

    private func query(_ groupID: String) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: service,
         kSecAttrAccount as String: groupID]
    }

    public func token(for groupID: String) async throws -> String? {
        var attributes = query(groupID)
        attributes[kSecReturnData as String] = true
        attributes[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        let status = SecItemCopyMatching(attributes as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw KeychainError(status: status) }
        guard let data = result as? Data, let token = String(data: data, encoding: .utf8) else {
            throw KeychainError(status: errSecDecode)
        }
        return token
    }

    public func save(_ token: String, for groupID: String) async throws {
        let attributes = query(groupID)
        let data = Data(token.utf8)
        let changes: [String: Any] = [kSecValueData as String: data,
                                      kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly]
        let status = SecItemUpdate(attributes as CFDictionary, changes as CFDictionary)
        if status == errSecItemNotFound {
            let addStatus = SecItemAdd(attributes.merging(changes) { _, new in new } as CFDictionary, nil)
            guard addStatus == errSecSuccess else { throw KeychainError(status: addStatus) }
        } else if status != errSecSuccess {
            throw KeychainError(status: status)
        }
    }

    public func delete(for groupID: String) async throws {
        let status = SecItemDelete(query(groupID) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else { throw KeychainError(status: status) }
    }
}

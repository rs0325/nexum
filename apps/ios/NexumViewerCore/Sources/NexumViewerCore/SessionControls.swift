import Foundation

public struct SessionCatalog {
    public struct Model: Identifiable {
        public let id: String
        public let label: String
    }

    public let drivers: [DriverDescriptor]
    private let providers: [[String: PeerJSON]]

    public init(drivers: [PeerJSON], connections: [PeerJSON]) {
        let rows = connections.compactMap { value -> [String: PeerJSON]? in
            guard case .object(let row) = value else { return nil }
            return row
        }
        providers = rows.filter { $0["enabled"] != .bool(false) }
        self.drivers = drivers.compactMap { value in
            guard let driver = try? JSONDecoder().decode(DriverDescriptor.self, from: JSONEncoder().encode(value)),
                  driver.availability.available else { return nil }
            let group = rows.filter { $0["driver_id"]?.string == driver.driverID }
            guard group.isEmpty || group.contains(where: { $0["enabled"] != .bool(false) }) else { return nil }
            return driver
        }
    }

    public func models(for driver: String) -> [Model] {
        var result: [Model] = []
        var seen = Set<String>()
        for row in providers where row["driver_id"]?.string == driver {
            guard case .array(let models) = row["available_models"] else { continue }
            for case .object(let model) in models {
                guard let name = model["model_id"]?.string else { continue }
                var id = name
                var label = model["display_name"]?.string ?? name
                if driver == "nexum-harness", let provider = row["provider_id"]?.string {
                    id = "\(provider)::\(name)"
                    label = "\(provider) / \(label)"
                }
                if seen.insert(id).inserted { result.append(Model(id: id, label: label)) }
            }
        }
        return result
    }
}

public enum ComposerAction {
    case send, steer, interruptOnly, disabled

    public static func resolve(role: PeerGroupRole?, status: String, supportsSteer: Bool) -> Self {
        guard role == .member else { return .disabled }
        switch status {
        case "idle", "error": return .send
        case "running": return supportsSteer ? .steer : .interruptOnly
        default: return .disabled
        }
    }

    public func canSubmit(_ text: String, hasAttachments: Bool) -> Bool {
        (self == .send || self == .steer) &&
            (hasAttachments || !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
    }
}

public struct PromptCompletion: Equatable {
    public let file: Bool
    public let query: String

    public init?(_ text: String) {
        let token = text.suffix(from: text.lastIndex(where: \.isWhitespace).map { text.index(after: $0) } ?? text.startIndex)
        guard token.first == "@" || token.first == "$" else { return nil }
        file = token.first == "@"
        query = String(token.dropFirst())
    }

    public func inserting(_ value: String, into text: String) -> String {
        String(text.dropLast(query.count)) + value + " "
    }
}

public enum AttachmentLimit {
    public static let bytes = 3_000_000

    public static func check(_ count: Int) throws {
        guard count <= bytes else { throw AttachmentError.tooLarge }
    }

    enum AttachmentError: LocalizedError {
        case tooLarge
        var errorDescription: String? { "添付が 3.0 MB を超えています。小さいファイルを選択してください。" }
    }
}

public func sessionErrorMessage(_ error: any Error) -> String {
    switch error {
    case PeerClientError.rpcFailure(let failure):
        let reason = switch failure.code {
        case "invalid_params": "入力内容を確認してください"
        case "conflict": "セッションの状態が変わりました。一覧を更新してください"
        case "driver_unavailable": "ドライバーを利用できません"
        case "permission_denied", "path_denied": "操作が許可されていません"
        case "not_found": "対象が見つかりません"
        case "peer_unavailable": "接続先の PC がオフラインです"
        default: "PC で操作に失敗しました"
        }
        return "\(reason)（\(failure.code)）\n\(failure.message)"
    case PeerClientError.frameTooLarge: return "送信データが 4 MiB を超えています。添付や本文を小さくしてください。"
    case PeerClientError.rpcTimeout: return "応答がありません。再送前に会話を更新してください。"
    case PeerClientError.disconnected: return "PC との接続を確認してください。"
    default: return error.localizedDescription
    }
}

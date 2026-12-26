import Foundation

public enum SessionTone: Sendable {
    case running, idle, attention, leaseWait, error, stopped

    public init(status: String, blocking: Bool = false) {
        switch status.lowercased() {
        case "running": self = blocking ? .attention : .running
        case "idle": self = blocking ? .attention : .idle
        case "done": self = .idle
        case "attention", "waiting": self = .attention
        case "lease_wait", "lease-wait": self = .leaseWait
        case "error": self = .error
        default: self = .stopped
        }
    }

    public static func blocksTurn(_ item: AttentionItem) -> Bool {
        guard item.status == .pending else { return false }
        guard item.kind == .agentTask, let payload = item.payloadJSON,
              case .object(let fields) = try? JSONDecoder().decode(PeerJSON.self, from: Data(payload.utf8))
        else { return true }
        return fields["non_blocking"] != .bool(true)
    }
}

public struct ActiveSessionResolver {
    public private(set) var preferred: PeerSessionID?

    public init(saved: PeerSessionID? = nil) {
        preferred = saved
    }

    public mutating func select(_ id: PeerSessionID) {
        preferred = id
    }

    /// 写真の読み込み中に会話が切り替わっていたら、元の会話を再選択しない。
    public mutating func beginAttachment(for session: PeerSessionID, active: PeerSessionID?) {
        if session == active { select(session) }
    }

    /// 他の PC の Snapshot が先に届いても、選択先の一覧が確定するまで復元候補を保持する。
    public mutating func resolve(_ sessions: [String: [ViewerSessionSummary]]) -> PeerSessionID? {
        if let preferred, let items = sessions[preferred.peerID] {
            if items.contains(where: { $0.sessionID == preferred.sessionID }) { return preferred }
            self.preferred = nil
        }
        var best: (id: PeerSessionID, rank: (Int, Int64, String, String))?
        for (peer, items) in sessions {
            for item in items {
                let priority = item.completedAtMs != nil ? 0 : (item.status == "running" ? 2 : 1)
                let rank = (priority, item.updatedAtMs, peer, item.sessionID)
                if let best, best.rank >= rank { continue }
                best = (PeerSessionID(peerID: peer, sessionID: item.sessionID), rank)
            }
        }
        return best?.id
    }
}

public enum FileKind: CaseIterable, Sendable {
    case directory, rust, typescript, javascript, python, style, markup, script, config, doc, image

    /// Web と同様に未知の拡張子は既定の文字色を維持する。
    public init?(path: String, isDirectory: Bool = false) {
        let clean = path.replacingOccurrences(of: #"(?i)\?.*$|#L[0-9][^\\/]*$"#, with: "", options: .regularExpression)
        if isDirectory || clean.last == "/" || clean.last == "\\" {
            self = .directory
            return
        }
        let name = clean.split(whereSeparator: { $0 == "/" || $0 == "\\" }).last?.lowercased() ?? ""
        let ext = name.lastIndex(of: ".").map { String(name[name.index(after: $0)...]) }
        switch ext {
        case "rs": self = .rust
        case "ts", "tsx", "mts", "cts": self = .typescript
        case "js", "jsx", "mjs", "cjs": self = .javascript
        case "py", "pyi": self = .python
        case "css", "scss", "less": self = .style
        case "htm", "html", "vue", "svelte", "xml": self = .markup
        case "sh", "bash", "zsh", "ps1", "bat", "cmd": self = .script
        case "json", "jsonc", "toml", "yaml", "yml", "ini", "lock", "sql": self = .config
        case _ where name.hasPrefix(".env"): self = .config
        case "md", "mdx", "txt", "rst": self = .doc
        case "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "avif": self = .image
        default:
            switch name {
            case "dockerfile", "makefile": self = .script
            case "license", "notice": self = .doc
            default: return nil
            }
        }
    }
}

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

    public func metadata(driver: String, model: String?, effort: String?) -> (provider: String, model: String, effort: String) {
        let rows = providers.filter { $0["driver_id"]?.string == driver }
        let parts = model?.components(separatedBy: "::") ?? []
        let row = rows.first { parts.count == 2 && $0["provider_id"]?.string == parts.first } ?? rows.first
        let provider = row?["display_name"]?.string ?? row?["default_display_name"]?.string
            ?? drivers.first { $0.driverID == driver }?.displayName ?? driver
        var name = parts.last ?? row?["default_model_id"]?.string
        if case .array(let models) = row?["available_models"] {
            for case .object(let entry) in models {
                if name == nil ? entry["is_default"] == .bool(true) : entry["model_id"]?.string == name {
                    name = entry["display_name"]?.string ?? entry["model_id"]?.string
                    break
                }
            }
        }
        return (provider, name ?? "既定", effort ?? row?["default_reasoning_effort"]?.string ?? "既定")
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
                    label = "\(row["display_name"]?.string ?? provider) / \(label)"
                }
                if seen.insert(id).inserted { result.append(Model(id: id, label: label)) }
            }
        }
        return result
    }
}

/// ワークベンチを閉じるまで本文だけを保持する。
public struct PromptDrafts {
    private var values: [PeerSessionID: String] = [:]

    public init() {}

    public subscript(key: PeerSessionID) -> String {
        get { values[key] ?? "" }
        set { values[key] = newValue.isEmpty ? nil : newValue }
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

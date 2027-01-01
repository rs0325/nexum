import Foundation

public struct CachedTimelineAttachment: Codable, Equatable, Sendable {
    public let name: String
    public let path: String?
    public let kind: FileKind?
    public let byteLength: Int?
    public let mimeType: String?
}

public struct CachedTimelineItem: Codable, Equatable, Sendable {
    public let id: String
    public let kind: TimelineItem.Kind
    public let turnID: String?
    public let text: String
    public let streaming: Bool
    public let createdAtMs: Int64?
    public let attachments: [CachedTimelineAttachment]
    public let callID: String?
    public let status: TimelineTool.Status?
}

/// 表示項目と、同じサーバー履歴の取得位置を保存する。
public struct CachedTimelineSnapshot: Codable, Equatable, Sendable {
    public var items: [CachedTimelineItem]
    public let syncedAfterSeqID: Int64?
    public let beforeSeqID: Int64?
    public let hasMore: Bool
    public var isCompleteTail: Bool
    public let serverUpdatedAtMs: Int64
    public let cachedAtMs: Int64
}

/// キャッシュの読み書きと消去は MainActor 上で同期的に行う。
@MainActor
public final class ViewerTimelineCacheStore {
    private static let sessionLimit = 512 * 1024
    private static let totalLimit = 8 * 1024 * 1024
    private let directory: URL?
    private let files = FileManager.default
    private var scope: URL?
    private var writers: [String: UUID] = [:]

    public init(cacheDirectory: URL? = nil) {
        directory = cacheDirectory ?? FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)
            .first?.appendingPathComponent("viewer-timelines", isDirectory: true)
    }

    public func configure(groupID: String, selfPeerID: String, role: PeerGroupRole) {
        let roleKey: String
        switch role {
        case .owner: roleKey = "owner"
        case .member: roleKey = "member"
        case .viewer: roleKey = "viewer"
        case .unknown(let value): roleKey = "unknown:" + value
        }
        let next = directory?.appendingPathComponent(
            Self.digest([groupID, selfPeerID, roleKey]), isDirectory: true
        )
        if scope != next {
            writers.removeAll()
            scope = next
        }
    }

    public func load(peerID: String, sessionID: String) -> CachedTimelineSnapshot? {
        guard let url = file(peerID, sessionID), files.fileExists(atPath: url.path) else { return nil }
        do {
            let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
            guard size <= Self.sessionLimit else { throw CocoaError(.fileReadCorruptFile) }
            let snapshot = try JSONDecoder().decode(CachedTimelineSnapshot.self, from: Data(contentsOf: url))
            try? files.setAttributes([.modificationDate: Date()], ofItemAtPath: url.path)
            return snapshot
        } catch {
            try? files.removeItem(at: url)
            return nil
        }
    }

    /// 消去やスコープ切り替え以前に開始した同期の書き込みを無効にする。
    func writer(peerID: String, sessionID: String) -> @MainActor (CachedTimelineSnapshot) -> Void {
        guard let url = file(peerID, sessionID) else { return { _ in } }
        let name = url.lastPathComponent
        let generation = UUID()
        writers[name] = generation
        return { [weak self] snapshot in
            guard let self, self.writers[name] == generation else { return }
            self.write(snapshot, to: url)
        }
    }

    public func remove(peerID: String, sessionID: String) {
        guard let url = file(peerID, sessionID) else { return }
        writers[url.lastPathComponent] = nil
        try? files.removeItem(at: url)
    }

    func stopWriting(peerID: String, sessionID: String) {
        if let url = file(peerID, sessionID) { writers[url.lastPathComponent] = nil }
    }

    public func clearCurrentScope() {
        writers.removeAll()
        if let scope { try? files.removeItem(at: scope) }
    }

    public func clearAll() {
        writers.removeAll()
        scope = nil
        if let directory { try? files.removeItem(at: directory) }
    }

    private static func digest(_ parts: [String]) -> String {
        PeerTransportPolicy.sha256(parts.map { "\($0.utf8.count):\($0)" }.joined())
    }

    private func file(_ peerID: String, _ sessionID: String) -> URL? {
        scope?.appendingPathComponent(Self.digest([peerID, sessionID])).appendingPathExtension("json")
    }

    private func write(_ snapshot: CachedTimelineSnapshot, to url: URL) {
        guard var directory else { return }
        do {
            guard let data = try encoded(snapshot) else { return }
            try files.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            var resources = URLResourceValues()
            resources.isExcludedFromBackup = true
            try directory.setResourceValues(resources)
            var options: Data.WritingOptions = [.atomic]
            #if os(iOS)
            options.insert(.completeFileProtectionUntilFirstUserAuthentication)
            #endif
            try data.write(to: url, options: options)
            prune(in: directory)
        } catch {
            // キャッシュを利用できない場合も会話の読み込みは続ける。
        }
    }

    private func encoded(_ snapshot: CachedTimelineSnapshot) throws -> Data? {
        let encoder = JSONEncoder()
        var result = snapshot
        result.items = []
        let headerSize = try encoder.encode(result).count
        var remaining = Self.sessionLimit - headerSize
        var count = 0
        for item in snapshot.items.reversed() {
            let size = try encoder.encode(item).count + (count == 0 ? 0 : 1)
            guard remaining >= size else { break }
            remaining -= size
            count += 1
        }
        // 切り詰めで true が false になる場合は 1 バイト増える。
        if count < snapshot.items.count, snapshot.isCompleteTail, remaining == 0 { count -= 1 }
        guard count > 0 || snapshot.items.isEmpty else { return nil }
        result.items = Array(snapshot.items.suffix(count))
        result.isCompleteTail = snapshot.isCompleteTail && count == snapshot.items.count
        return try encoder.encode(result)
    }

    private func prune(in directory: URL) {
        let keys: Set<URLResourceKey> = [.contentModificationDateKey, .fileSizeKey, .isRegularFileKey]
        let scopes = (try? files.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)) ?? []
        let urls: [URL] = scopes.flatMap { scope in
            (try? files.contentsOfDirectory(at: scope, includingPropertiesForKeys: Array(keys))) ?? []
        }
        var entries: [(url: URL, date: Date, size: Int)] = urls.compactMap { url in
            guard url.pathExtension == "json", let values = try? url.resourceValues(forKeys: keys),
                  values.isRegularFile == true, let size = values.fileSize else { return nil }
            return (url, values.contentModificationDate ?? .distantPast, size)
        }
        entries.sort { ($0.date, $0.url.path) < ($1.date, $1.url.path) }
        var bytes = entries.reduce(0) { $0 + $1.size }
        var count = entries.count
        for entry in entries where count > 20 || bytes > Self.totalLimit {
            if (try? files.removeItem(at: entry.url)) != nil {
                count -= 1
                bytes -= entry.size
            }
        }
    }
}

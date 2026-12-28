import Foundation

public enum FilePreview: Equatable, Sendable {
    case text(String, truncated: Bool)
    case image(Data)
    case video(Data, extensionName: String)
    case metadata(bytes: UInt64, mime: String?, truncated: Bool)

    public init(_ file: FsReadFileResult) {
        if file.contentKind == .utf8Text, let text = file.content {
            self = .text(text, truncated: file.truncated)
        } else if file.contentKind == .base64Binary, !file.truncated,
                  let encoded = file.dataBase64, let data = Data(base64Encoded: encoded),
                  data.count == file.byteLength, data.count <= AttachmentLimit.bytes {
            switch file.mimeType {
            case "video/mp4": self = .video(data, extensionName: "mp4")
            case "video/quicktime": self = .video(data, extensionName: "mov")
            default: self = .metadata(bytes: file.byteLength, mime: file.mimeType, truncated: false)
            }
        } else {
            self = .metadata(bytes: file.byteLength, mime: file.mimeType, truncated: file.truncated)
        }
    }

    public enum Media: Sendable { case image, video }

    public static func media(path: String, mimeType: String? = nil) -> Media? {
        if mimeType?.hasPrefix("video/") == true { return .video }
        if mimeType?.hasPrefix("image/") == true { return .image }
        let ext = (path as NSString).pathExtension.lowercased()
        if videoExtensions.contains(ext) { return .video }
        if imageExtensions.contains(ext) { return .image }
        return nil
    }

    /// 行全体がローカルメディア参照だけの場合に限り、本文をタイルに置き換える。
    static func mediaLine(_ line: String) -> [String]? {
        var rest = line[...].drop(while: \.isWhitespace)
        var paths: [String] = []
        while !rest.isEmpty {
            guard let match = rest.prefixMatch(of: /!?\[[^\]]*(\]\([^)]+\))|(\x60[^\x60]+\x60)/),
                  let reference = match.1 ?? match.2,
                  let path = mediaPaths(in: String(reference)).first else { return nil }
            paths.append(path)
            rest = rest[match.range.upperBound...].drop(while: \.isWhitespace)
        }
        return paths.isEmpty ? nil : paths
    }

    /// 会話内のローカル参照だけを対象にし、外部 URL は取得しない。
    public static func mediaPaths(in text: String) -> [String] {
        localPaths(in: text, mediaOnly: true)
    }

    /// Markdown リンクとインラインコードから表示対象のパスを出現順に抽出する。
    public static func localPaths(in text: String, mediaOnly: Bool = false) -> [String] {
        var paths: [String] = []
        var seen = Set<String>()
        for match in text.matches(of: /\]\(\s*<?([^>)\n]+?)>?\s*\)|\x60([^\x60\n]+)\x60/) {
            guard let value = match.1 ?? match.2 else { continue }
            let raw = String(value)
            let path = raw.hasPrefix("file://") ? raw : (raw.removingPercentEncoding ?? raw)
            guard isLocal(path), seen.insert(path).inserted else { continue }
            if media(path: path) != nil || (!mediaOnly && FileKind(path: path) != nil) { paths.append(path) }
        }
        return paths
    }

    fileprivate static let imageExtensions = ["png", "jpg", "jpeg", "gif", "webp"]
    fileprivate static let videoExtensions = ["mp4", "mov", "m4v", "webm", "ogg", "ogv"]

    private static func isLocal(_ path: String) -> Bool {
        !path.hasPrefix("//") && !path.hasPrefix("\\\\") && (!path.contains("://") || path.hasPrefix("file://"))
    }

    /// 自動取得は編集権限がある接続のローカル画像に限定する。
    public static func canLoadThumbnail(path: String, role: PeerGroupRole?) -> Bool {
        role == .member && isLocal(path) && imageExtensions.contains((path as NSString).pathExtension.lowercased())
    }

    public static func errorMessage(_ error: Error) -> String {
        let limit = "応答がピア通信の上限（4 MiB）を超えました。PC で内容を確認してください。"
        switch error {
        case PeerClientError.invalidResponse: return "ファイルの内容を読み取れません。PC で確認してください。"
        case PeerClientError.frameTooLarge: return limit
        case PeerClientError.rpcFailure(let failure) where failure.message.localizedCaseInsensitiveContains("frame size"):
            return limit
        default: return sessionErrorMessage(error)
        }
    }
}

extension PeerClient {
    /// テキストには 2 MiB の上限を適用し、バイナリだけを転送可能な範囲で取得する。
    public func filePreview(workspaceID: String, sessionID: String? = nil, path: String,
                            peerID: String) async throws -> FilePreview {
        let ext = (path as NSString).pathExtension.lowercased()
        var image = FilePreview.imageExtensions.contains(ext)
        if !image && !FilePreview.videoExtensions.contains(ext) {
            let file = try await readFile(workspaceID: workspaceID, sessionID: sessionID, path: path,
                                          maxBytes: 2 * 1024 * 1024, peerID: peerID)
            if !file.isBinary { return FilePreview(file) }
            image = file.mimeType?.hasPrefix("image/") == true
            try Task.checkCancellation()
        }
        if image {
            let result = try await previewImage(workspaceID: workspaceID, sessionID: sessionID, path: path, peerID: peerID)
            guard result.mimeType.hasPrefix("image/"), let data = Data(base64Encoded: result.dataBase64) else {
                throw PeerClientError.invalidResponse
            }
            return .image(data)
        }
        return FilePreview(try await readFile(workspaceID: workspaceID, sessionID: sessionID, path: path,
                                              maxBytes: UInt64(AttachmentLimit.bytes), includeBinaryBase64: true, peerID: peerID))
    }
}

/// 再生終了時は remove() を呼ぶ。画面が破棄された場合もファイルを残さない。
public final class TemporaryVideo {
    public let url: URL

    public init(data: Data, extensionName: String) throws {
        url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            .appendingPathExtension(extensionName)
        try data.write(to: url, options: .atomic)
    }

    public func remove() {
        try? FileManager.default.removeItem(at: url)
    }

    deinit { remove() }
}

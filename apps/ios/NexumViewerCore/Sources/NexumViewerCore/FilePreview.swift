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
        guard case .file(let target) = FileLinkParser.parseLinkTarget(path) else { return nil }
        return media(displayPath: target.displayPath)
    }

    /// 正規化済みの表示用パスからメディア種別を判定する。
    public static func media(displayPath: String) -> Media? {
        guard displayPath.last != "/", displayPath.last != "\\" else { return nil }
        let ext = (displayPath.replacingOccurrences(of: "\\", with: "/") as NSString).pathExtension.lowercased()
        if videoExtensions.contains(ext) { return .video }
        if imageExtensions.contains(ext) { return .image }
        return nil
    }

    /// 行全体がローカルメディア参照だけの場合に限り、本文をタイルに置き換える。
    static func mediaLine(_ line: String) -> [String]? {
        let references = FileLinkParser.references(in: line)
        guard !references.isEmpty else { return nil }
        var cursor = line.startIndex
        var paths: [String] = []
        var seen = Set<String>()
        for reference in references {
            guard line[cursor..<reference.range.lowerBound].allSatisfy(\.isWhitespace),
                  let target = reference.fileTarget(in: line), media(displayPath: target.displayPath) != nil else {
                return nil
            }
            if seen.insert(target.rpcPath).inserted { paths.append(target.rpcPath) }
            cursor = reference.range.upperBound
        }
        return line[cursor...].allSatisfy(\.isWhitespace) ? paths : nil
    }

    /// Markdown リンクとコードスパンからローカルメディアの RPC 用パスを出現順に返す。
    public static func mediaPaths(in text: String) -> [String] {
        var paths: [String] = []
        var seen = Set<String>()
        for line in text.split(whereSeparator: \.isNewline) {
            let value = String(line)
            for reference in FileLinkParser.references(in: value) {
                guard let target = reference.fileTarget(in: value), media(displayPath: target.displayPath) != nil,
                      seen.insert(target.rpcPath).inserted else { continue }
                paths.append(target.rpcPath)
            }
        }
        return paths
    }

    private static let imageExtensions = ["png", "jpg", "jpeg", "gif", "webp"]
    private static let videoExtensions = ["mp4", "mov", "m4v", "webm", "ogg", "ogv"]

    /// 自動取得は編集権限がある接続のローカル画像に限定する。
    public static func canLoadThumbnail(path: String, role: PeerGroupRole?, pathIsNormalized: Bool = false) -> Bool {
        guard role == .member else { return false }
        if pathIsNormalized {
            return FileLinkParser.displayPath(forRPCPath: path).flatMap { media(displayPath: $0) } == .image
        }
        return media(path: path) == .image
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
                            peerID: String, displayPath: String? = nil) async throws -> FilePreview {
        let media = if let displayPath {
            FilePreview.media(displayPath: displayPath)
        } else {
            FilePreview.media(path: path)
        }
        var image = media == .image
        if media == nil {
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

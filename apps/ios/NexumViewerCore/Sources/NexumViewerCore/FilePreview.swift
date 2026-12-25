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

    /// 会話内のローカル参照だけを対象にし、外部 URL は取得しない。
    public static func mediaPaths(in text: String) -> [String] {
        var paths: [String] = []
        for match in text.matches(of: /\]\(\s*<?([^>)\n]+?\.(?i:png|jpe?g|gif|webp|mp4|mov|m4v|webm|ogv|ogg))>?\s*\)/) {
            let raw = String(match.1)
            guard !raw.contains("://") || raw.hasPrefix("file://"), !raw.hasPrefix("//") else { continue }
            let path = raw.hasPrefix("file://") ? raw : (raw.removingPercentEncoding ?? raw)
            if !paths.contains(path) { paths.append(path) }
        }
        return paths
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
        var image = ["png", "jpg", "jpeg", "gif", "webp"].contains(ext)
        if !image && !["mp4", "mov", "m4v", "webm", "ogg", "ogv"].contains(ext) {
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

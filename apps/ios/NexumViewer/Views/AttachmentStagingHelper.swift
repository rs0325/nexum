import Foundation
import ImageIO
import UniformTypeIdentifiers
import UIKit
import NexumViewerCore

struct AttachmentStagingHelper: Sendable {
    let data: Data
    let name: String
    let mime: String?
    var resized = false

    static func file(_ url: URL) async throws -> Self {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        let values = try url.resourceValues(forKeys: [.fileSizeKey, .contentTypeKey])
        if let size = values.fileSize { try AttachmentLimit.check(size) }
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        let data = try handle.read(upToCount: AttachmentLimit.bytes + 1) ?? Data()
        try AttachmentLimit.check(data.count)
        return Self(data: data, name: url.lastPathComponent, mime: values.contentType?.preferredMIMEType)
    }

    static func photo(_ data: Data) async throws -> Self {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              let identifier = CGImageSourceGetType(source),
              let type = UTType(identifier as String) else { throw PhotoError.invalid }
        if data.count <= AttachmentLimit.bytes {
            return Self(data: data, name: "photo." + (type.preferredFilenameExtension ?? "img"),
                        mime: type.preferredMIMEType)
        }
        for edge in [2560, 1920, 1280, 800] {
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: edge
            ]
            guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else {
                throw PhotoError.invalid
            }
            for quality in [CGFloat(0.85), 0.65, 0.45] {
                if let jpeg = UIImage(cgImage: image).jpegData(compressionQuality: quality),
                   jpeg.count <= AttachmentLimit.bytes {
                    return Self(data: jpeg, name: "photo.jpg", mime: "image/jpeg", resized: true)
                }
            }
        }
        throw PhotoError.tooLarge
    }

    enum PhotoError: LocalizedError {
        case invalid, tooLarge
        var errorDescription: String? {
            self == .invalid ? "写真を読み込めませんでした。" : "写真を 3.0 MB 以下に縮小できませんでした。"
        }
    }
}

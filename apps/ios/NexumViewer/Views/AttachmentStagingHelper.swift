import Foundation
import AVFoundation
import CoreTransferable
import ImageIO
import UniformTypeIdentifiers
import UIKit
import NexumViewerCore

struct AttachmentStagingHelper: Sendable, Transferable {
    let data: Data
    let name: String
    let mime: String?
    var resized = false

    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .movie) { received in
            try await AttachmentStagingHelper.file(received.file)
        }
    }

    var videoExtension: String {
        let ext = (name as NSString).pathExtension
        if !ext.isEmpty { return ext }
        return mime == "video/quicktime" ? "mov" : "mp4"
    }

    func videoThumbnail() async -> UIImage? {
        guard let file = try? TemporaryVideo(data: data, extensionName: videoExtension) else { return nil }
        defer { file.remove() }
        let generator = AVAssetImageGenerator(asset: AVURLAsset(url: file.url))
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: 576, height: 576)
        guard let frame = try? await generator.image(at: .zero) else { return nil }
        return UIImage(cgImage: frame.image)
    }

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
        case invalid, invalidVideo, tooLarge
        var errorDescription: String? {
            switch self {
            case .invalid: "写真を読み込めませんでした。"
            case .invalidVideo: "動画を読み込めませんでした。"
            case .tooLarge: "写真を 3.0 MB 以下に縮小できませんでした。"
            }
        }
    }
}

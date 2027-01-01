import Foundation
import XCTest
@testable import NexumViewerCore

final class FilePreviewTests: XCTestCase {
    func testDiffHeadersAndContentAcrossFiles() {
        let diff = """
        diff --git a/a b/a
        --- a/a
        +++ b/a
        @@ -1,2 +1,2 @@
         same
        --- old
        +++ new
        \\ No newline at end of file
        diff --git a/b b/b
        Binary files differ
        """
        let lines = UnifiedDiffParser.parse(diff)
        XCTAssertEqual(lines.map(\.kind), [.header, .header, .header, .hunk, .context, .deletion,
                                          .addition, .header, .header, .header])
        XCTAssertEqual(lines[4].text, " same")
        XCTAssertTrue(UnifiedDiffParser.parse("").isEmpty)
    }

    func testDiffLineNumbersResetAtHunks() {
        let lines = UnifiedDiffParser.parse("""
        @@ -7,3 +20,3 @@ func
         a
        -old
        \\ No newline at end of file
        +new
         b
        @@ -10 +23 @@
        -x
        +y
        diff --git a/b b/b
        @@ -0,0 +1,2 @@
        +first
        +last
        """)
        XCTAssertEqual(lines.map(\.oldLineNumber), [nil, 7, 8, nil, nil, 9, nil, 10, nil, nil, nil, nil, nil])
        XCTAssertEqual(lines.map(\.newLineNumber), [nil, 20, nil, nil, 21, 22, nil, nil, 23, nil, nil, 1, 2])
    }

    func testTruncatedTextAndBinary() {
        let text = FsReadFileResult(resolvedPath: "a", relativePath: "a", rootPath: ".", fileName: "a",
                                    mimeType: nil, byteLength: 2_097_153, isBinary: false, truncated: true,
                                    contentKind: .utf8Text, content: "先頭", dataBase64: nil)
        XCTAssertEqual(FilePreview(text), .text("先頭", truncated: true))
        XCTAssertEqual(binary("video/mp4", truncated: true),
                       .metadata(bytes: 3, mime: "video/mp4", truncated: true))
        XCTAssertEqual(binary("video/mp4", kind: .metadataOnly),
                       .metadata(bytes: 3, mime: "video/mp4", truncated: false))
    }

    private func binary(_ mime: String, kind: FsFileContentKind = .base64Binary, truncated: Bool = false) -> FilePreview {
        FilePreview(FsReadFileResult(resolvedPath: "v", relativePath: "v", rootPath: ".", fileName: "v",
                                     mimeType: mime, byteLength: 3, isBinary: true, truncated: truncated,
                                     contentKind: kind, content: nil, dataBase64: "AQID"))
    }

    func testMediaFormatsAndLinks() {
        XCTAssertEqual(binary("video/mp4"), .video(Data([1, 2, 3]), extensionName: "mp4"))
        XCTAssertEqual(binary("video/quicktime"), .video(Data([1, 2, 3]), extensionName: "mov"))
        for mime in ["video/webm", "video/ogg", "application/octet-stream"] {
            XCTAssertEqual(binary(mime), .metadata(bytes: 3, mime: mime, truncated: false))
        }
        let links = "![画像](a%20b.PNG) [動画](clip.mov) ![](https://example.org/a.png)"
        XCTAssertEqual(FilePreview.mediaPaths(in: links), ["a b.PNG", "clip.mov"])
        let references = links + " `src/main.rs` [同じ画像](<a b.PNG>) ![](//example.org/b.png)"
        XCTAssertEqual(FilePreview.mediaPaths(in: references), ["a b.PNG", "clip.mov"])
    }

    func testMediaReferencesShareFileLinkNormalization() {
        let url = "file:///D:/repo/media/図%20(案)%23.PNG"
        let image = "![図](<\(url)#L10-L20>)"
        let code = "\u{60}media/clip.mov:20:3\u{60}"
        XCTAssertEqual(FilePreview.media(path: "\(url):10"), .image)
        XCTAssertEqual(FilePreview.media(path: "media/clip%2Emov#L10"), .video)
        XCTAssertEqual(FilePreview.mediaPaths(in: "本文 \(image) \(code) \(image)"), [url, "media/clip.mov"])
        XCTAssertEqual(FilePreview.mediaLine("\(image) \(code) \(image)"), [url, "media/clip.mov"])
        XCTAssertNil(FilePreview.mediaLine("本文 \(image)"))
        XCTAssertEqual(FilePreview.mediaPaths(in: "本文 [資料](a.md) \u{60}src/main.rs\u{60}"), [])
        XCTAssertEqual(FilePreview.mediaPaths(in: #"\![図](link.png) \[見本](escaped.png)"#), ["link.png"])
        XCTAssertEqual(FilePreview.mediaPaths(in: "\u{60}\u{60} ![見本](img.png) \u{60}\u{60}"), [])
        XCTAssertEqual(FilePreview.mediaPaths(in: "![外部](file://host/a.png)"), [])
    }

    func testFrameError() {
        let rpc = PeerClientError.rpcFailure(JsonRpcError(code: "invalid_params",
                                                          message: "peer RPC response exceeds maximum frame size (4194304 bytes)"))
        XCTAssertTrue(FilePreview.errorMessage(rpc).contains("4 MiB"))
        XCTAssertEqual(FilePreview.errorMessage(rpc), FilePreview.errorMessage(PeerClientError.frameTooLarge))
        XCTAssertFalse(FilePreview.errorMessage(PeerClientError.rpcFailure(.init(code: "invalid_params", message: "path"))).contains("4 MiB"))
    }

    func testTemporaryVideoRemoval() throws {
        let data = Data([1, 2, 3])
        let first = try TemporaryVideo(data: data, extensionName: "mp4")
        var second: TemporaryVideo? = try TemporaryVideo(data: data, extensionName: "mp4")
        let url = try XCTUnwrap(second?.url)
        XCTAssertNotEqual(first.url, url)
        XCTAssertEqual(try Data(contentsOf: first.url), data)
        first.remove()
        XCTAssertFalse(FileManager.default.fileExists(atPath: first.url.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: url.path))
        second = nil
        XCTAssertFalse(FileManager.default.fileExists(atPath: url.path))
    }
}

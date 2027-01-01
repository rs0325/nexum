import Foundation
import XCTest
@testable import NexumViewerCore

final class FileLinkParserTests: XCTestCase {
    func testExternalURLs() throws {
        for raw in ["http://example.org:8080", "https://example.org/files?name=a%20b"] {
            let url = try XCTUnwrap(URL(string: raw))
            XCTAssertEqual(FileLinkParser.parseLinkTarget(raw), .webURL(url))
            XCTAssertTrue(FileLinkParser.isAllowedExternalURL(url))
        }
        let mail = try XCTUnwrap(URL(string: "mailto:docs@example.org"))
        XCTAssertEqual(FileLinkParser.parseLinkTarget(mail.absoluteString), .mailto(mail))
        XCTAssertTrue(FileLinkParser.isAllowedExternalURL(mail))
        XCTAssertEqual(FileLinkParser.parseLinkTarget("https:///a.md"), .blocked)
    }

    func testFileURLsKeepRPCPathAndDecodeDisplayOnce() throws {
        let range = try file("file:///D:/repo/docs/design.md#L10-L20")
        XCTAssertEqual(range.rpcPath, "file:///D:/repo/docs/design.md")
        XCTAssertEqual(range.displayPath, "D:/repo/docs/design.md")
        XCTAssertEqual(range.startLine, 10)
        XCTAssertEqual(range.endLine, 20)
        XCTAssertNil(range.column)

        let encoded = "file://localhost/D:/repo/日本語 (案)%20%23%2520.md"
        let target = try file("<\(encoded):27:4>")
        XCTAssertEqual(target.rpcPath, encoded)
        XCTAssertEqual(target.displayPath, "D:/repo/日本語 (案) #%20.md")
        XCTAssertEqual(target.fileName, "日本語 (案) #%20.md")
        XCTAssertEqual(target.startLine, 27)
        XCTAssertEqual(target.column, 4)
        XCTAssertEqual(try file("file://C:/docs/a.md").displayPath, "C:/docs/a.md")
        XCTAssertEqual(try file("file:///docs/report.md%23L10").fileName, "report.md#L10")
        XCTAssertNil(try file("file:///docs/report.md%23L10").startLine)
    }

    func testLocalPathsAndLineNumbers() throws {
        let paths = [
            (#"C:\repo\docs\notes.md"#, #"C:\repo\docs\notes.md"#),
            (#"\\?\C:\repo\docs\notes.md"#, #"C:\repo\docs\notes.md"#),
            ("./docs/日本語%20(案)%23%2520.md", "./docs/日本語 (案)#%20.md"),
            ("~/docs/notes.md", "~/docs/notes.md"),
            (" <a%20b.PNG> ", "a b.PNG"),
        ]
        for (raw, expected) in paths {
            let target = try file(raw)
            XCTAssertEqual(target.rpcPath, expected)
            XCTAssertEqual(target.displayPath, expected)
        }
        let topLevel = try file("Cargo.toml:15:3")
        XCTAssertEqual(topLevel.fileName, "Cargo.toml")
        XCTAssertEqual(topLevel.startLine, 15)
        XCTAssertEqual(topLevel.column, 3)
        let windows = try file(#"C:\repo\notes.md#l15c3-18C9"#)
        XCTAssertEqual(windows.startLine, 15)
        XCTAssertEqual(windows.endLine, 18)
        XCTAssertEqual(windows.column, 3)
        XCTAssertNil(try file("src/a.md#L10-L3").endLine)
        XCTAssertNil(try file("src/a.md:0:2").startLine)
        XCTAssertNil(try file("src/a.md:10:0").column)
        for path in ["notes/", #"C:\repo\docs\"#, "file:///D:/repo/"] {
            XCTAssertTrue(try file(path).isDirectoryHint, path)
        }
        XCTAssertFalse(windows.isDirectoryHint)
    }

    func testBlocksUnsafeAndForgedTargets() throws {
        let blocked = [
            "", "#section", "javascript:alert(1)", "javascript:1", "data:text/plain,hello",
            "vbscript:thing", "blob:https://example.org/id", "file://evil.example/a.md",
            #"\\server\share\a.md"#, "//host/a.png", #"/\host/a.png"#,
            "file:///a%00.md", "file:///a%2e.md", "file:///a%2F.md", "file:///a%5C.md",
            "file:///a%ZZ.md", "file:///a%1F.md", "a%00.md", "%2F%2Fhost/a.png",
            "javascript%3Aalert(1)", "%20file%3A///a.md", "%20%2F%2Fhost/a.png", "file%3A///a.md", "a\u{0000}.md", "a\u{0007}.md",
            "x-workspace-file://forged/open?path=a.md",
        ]
        for raw in blocked {
            XCTAssertEqual(FileLinkParser.parseLinkTarget(raw), .blocked, raw)
        }
        let forged = try XCTUnwrap(URL(string: "x-workspace-file://forged/open?path=a.md"))
        XCTAssertNil(FileLinkParser.decodeInternalURL(forged))
        XCTAssertFalse(FileLinkParser.isAllowedExternalURL(forged))
    }

    func testInternalURLValidatesParametersAndCannotBeParsedAsMarkdownInput() throws {
        let parsed = FileLinkParser.parseInlineMarkdown("[資料](docs/a.md#L10C2-L12)", allowLocalFiles: true)
        let url = try XCTUnwrap(parsed.runs.first?.link)
        XCTAssertEqual(FileLinkParser.decodeInternalURL(url), try file("docs/a.md#L10C2-L12"))
        XCTAssertEqual(FileLinkParser.parseLinkTarget(url.absoluteString), .blocked)
        let replay = FileLinkParser.parseInlineMarkdown("<\(url.absoluteString)>", allowLocalFiles: true)
        XCTAssertTrue(replay.runs.allSatisfy { $0.link == nil })
        let components = try XCTUnwrap(URLComponents(url: url, resolvingAgainstBaseURL: false))
        for query in ["path=//host/a.md", "path=file://evil.example/a.md", "path=a.md&start=0",
                      "path=a.md&col=2", "path=a.md&start=3&end=2", "path=a&path=b", "path=a&other=b"] {
            var changed = components
            changed.percentEncodedQuery = query
            XCTAssertNil(FileLinkParser.decodeInternalURL(try XCTUnwrap(changed.url)), query)
        }
    }

    func testDetectsOnlyPathLikeCodeSpans() {
        let paths = ["docs/a.md", #"..\src\main.rs:2"#, "~/docs/notes.md", "file:///notes",
                     "src/%E6%97%A5.md#L2"]
        for path in paths {
            XCTAssertNotNil(FileLinkParser.detectFilePathText(path), path)
        }
        for value in ["config.yml", "store.canEdit", "cargo test", "docs/command name.md", "src/noext",
                      "src/name.longextension", "https://example.org/a.md"] {
            XCTAssertNil(FileLinkParser.detectFilePathText(value), value)
        }
        let markdown = "`docs/a.md:9` `config.yml` `store.canEdit` `cargo test` ``src/main.rs``"
        let parsed = FileLinkParser.parseInlineMarkdown(markdown, allowLocalFiles: true)
        let links = parsed.runs.filter { $0.link != nil }
        XCTAssertEqual(links.compactMap { $0.link.flatMap(FileLinkParser.decodeInternalURL)?.rpcPath },
                       ["docs/a.md", "src/main.rs"])
        XCTAssertTrue(links.allSatisfy { $0.inlinePresentationIntent?.contains(.code) == true })
    }

    func testInlineMarkdownPreservesFormattingAndResolvesSameNamesIndependently() {
        let markdown = "参照 **[a.md](docs/a.md#L3)** と *[a.md](<other/(日本語) a.md:9>)*"
        let parsed = FileLinkParser.parseInlineMarkdown(markdown, allowLocalFiles: true)
        let links = parsed.runs.filter { $0.link != nil }
        XCTAssertEqual(String(parsed.characters), "参照 a.md と a.md")
        let targets = links.compactMap { $0.link.flatMap(FileLinkParser.decodeInternalURL) }
        XCTAssertEqual(targets.map(\.rpcPath), ["docs/a.md", "other/(日本語) a.md"])
        XCTAssertEqual(targets.compactMap(\.startLine), [3, 9])
        XCTAssertTrue(links.first?.inlinePresentationIntent?.contains(.stronglyEmphasized) == true)
        XCTAssertTrue(links.last?.inlinePresentationIntent?.contains(.emphasized) == true)
    }

    func testIncompleteEscapedAndCodeLinkSyntaxStaysInert() {
        for text in ["途中 [未閉鎖", "途中 [資料](docs/unfinished(", #"[外側](docs/(a.md)"#] {
            let parsed = FileLinkParser.parseInlineMarkdown(text, allowLocalFiles: true)
            XCTAssertEqual(String(parsed.characters), text)
            XCTAssertTrue(parsed.runs.allSatisfy { $0.link == nil })
        }
        for text in [#"\[見本](docs/a.md)"#, "`` [見本](docs/a.md) ` ``"] {
            let parsed = FileLinkParser.parseInlineMarkdown(text, allowLocalFiles: true)
            XCTAssertTrue(parsed.runs.allSatisfy { $0.link == nil })
        }
    }

    func testLinkPermissionsAndInlineImageLabels() {
        let text = "参照 [設計](docs/a.md) と ![図](img.png)![](img.png) [Web](https://example.org) " +
            "[無効](javascript:1) <javascript:1> <x-workspace-file://forged/open?path=a.md>"
        let member = FileLinkParser.parseInlineMarkdown(text, allowLocalFiles: true)
        let viewer = FileLinkParser.parseInlineMarkdown(text, allowLocalFiles: false)
        let memberText = String(member.characters)
        XCTAssertTrue(memberText.hasPrefix("参照 設計 と 図 Web 無効 "))
        XCTAssertEqual(String(viewer.characters), memberText)
        XCTAssertEqual(member.runs.compactMap { $0.link.flatMap(FileLinkParser.decodeInternalURL)?.rpcPath },
                       ["docs/a.md", "img.png"])
        XCTAssertEqual(viewer.runs.compactMap(\.link).map(\.absoluteString), ["https://example.org"])
    }

    private func file(_ raw: String) throws -> FileLinkTarget {
        let target: FileLinkTarget? = if case .file(let target) = FileLinkParser.parseLinkTarget(raw) {
            target
        } else {
            nil
        }
        return try XCTUnwrap(target, raw)
    }
}

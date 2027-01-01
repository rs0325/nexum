import Foundation

/// デーモンに渡すパスと表示用パスを保持する。行番号と列番号は 1 始まり。
public struct FileLinkTarget: Hashable, Sendable {
    public let rpcPath: String
    public let displayPath: String
    public let startLine: Int?
    public let endLine: Int?
    public let column: Int?

    public var isDirectoryHint: Bool {
        displayPath.last == "/" || displayPath.last == "\\" || rpcPath.last == "/" || rpcPath.last == "\\"
    }

    public var fileName: String {
        displayPath.split(whereSeparator: { $0 == "/" || $0 == "\\" }).last.map(String.init) ?? displayPath
    }
}

public enum ParsedLinkTarget: Equatable, Sendable {
    case webURL(URL)
    case mailto(URL)
    case file(FileLinkTarget)
    case blocked
}

public enum FileLinkParser {
    private static let scheme = "x-workspace-file"
    private static let runtimeToken = UUID().uuidString.lowercased()

    /// Markdown から生成した、このプロセス内でのみ有効なファイルリンクを復元する。
    public static func decodeInternalURL(_ url: URL) -> FileLinkTarget? {
        guard url.scheme?.lowercased() == scheme, url.host?.lowercased() == runtimeToken,
              url.path == "/open", let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
              components.percentEncodedPath == "/open", components.user == nil, components.password == nil,
              components.port == nil, components.fragment == nil, let items = components.queryItems else { return nil }
        var values: [String: String] = [:]
        for item in items {
            guard ["path", "start", "end", "col"].contains(item.name), let value = item.value,
                  values.updateValue(value, forKey: item.name) == nil else { return nil }
        }
        guard let path = values["path"], let display = displayPath(forRPCPath: path) else { return nil }
        let start = positive(values["start"])
        let end = positive(values["end"])
        let column = positive(values["col"])
        guard values["start"] == nil || start != nil,
              values["end"] == nil || end != nil,
              values["col"] == nil || (column != nil && start != nil) else { return nil }
        if let end {
            guard let start, end >= start else { return nil }
        }
        return FileLinkTarget(rpcPath: path, displayPath: display, startLine: start, endLine: end, column: column)
    }

    public static func isAllowedExternalURL(_ url: URL) -> Bool {
        switch url.scheme?.lowercased() {
        case "http", "https": return url.host?.isEmpty == false
        case "mailto": return true
        default: return false
        }
    }

    /// Markdown のリンク先を、許可された外部 URL、ローカルファイル、無効な参照に分類する。
    public static func parseLinkTarget(_ raw: String) -> ParsedLinkTarget {
        guard !hasControls(raw) else { return .blocked }
        var path = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if path.first == "<", path.last == ">", path.count > 1 {
            path = path.dropFirst().dropLast().trimmingCharacters(in: .whitespacesAndNewlines)
        }
        guard !path.isEmpty, !path.hasPrefix("#") else { return .blocked }
        let lower = path.lowercased()
        if lower.hasPrefix(scheme + ":") { return .blocked }
        if lower.hasPrefix("mailto:") || lower.hasPrefix("http://") || lower.hasPrefix("https://") {
            guard let url = URL(string: path), isAllowedExternalURL(url) else { return .blocked }
            return lower.hasPrefix("mailto:") ? .mailto(url) : .webURL(url)
        }

        let spec = splitLineSpec(path)
        if lower.hasPrefix("file://") {
            path = String(spec.path)
        } else {
            let local = stripVerbatimPrefix(path)
            if !isDrivePath(local), local.prefixMatch(of: /^[A-Za-z][A-Za-z0-9+.-]*:/) != nil {
                guard spec.colonSuffix, spec.path.wholeMatch(of: #/[^\\/:\s]+\.[^\\/:\s]+/#) != nil else {
                    return .blocked
                }
            }
            let unescaped = String(spec.path).removingPercentEncoding ?? String(spec.path)
            path = stripVerbatimPrefix(unescaped)
            // 通常パスをデコードした結果が file:// URL になっても、別の参照へ変換しない。
            guard isLocalPath(path) else { return .blocked }
        }
        guard let display = displayPath(forRPCPath: path) else { return .blocked }
        return .file(FileLinkTarget(rpcPath: path, displayPath: display, startLine: spec.start,
                                    endLine: spec.end, column: spec.column))
    }

    /// コードスパンの文字列が、区切りと拡張子を持つパスか file:// URL の場合に限り参照を返す。
    public static func detectFilePathText(_ text: String) -> FileLinkTarget? {
        guard !text.contains(where: \.isWhitespace) else { return nil }
        let path = splitLineSpec(text).path
        guard text.lowercased().hasPrefix("file://") ||
                (path.contains(where: { $0 == "/" || $0 == "\\" }) &&
                 path.firstMatch(of: /\.[A-Za-z0-9]{1,10}$/) != nil),
              case .file(let target) = parseLinkTarget(text) else { return nil }
        return target
    }

    /// インライン書式を保持し、編集権限がある場合だけローカルリンクを操作できるようにする。
    public static func parseInlineMarkdown(_ line: String, allowLocalFiles: Bool) -> AttributedString {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        let hasReferences = line.contains("[") || line.contains("\u{60}") || line.contains("://") ||
            line.range(of: "mailto:", options: .caseInsensitive) != nil ||
            line.range(of: scheme, options: .caseInsensitive) != nil
        // <scheme:...> は :// を持たない自動リンクにもなる。
        if !hasReferences && !(line.contains("<") && line.contains(":")) {
            return (try? AttributedString(markdown: line, options: options)) ?? AttributedString(line)
        }

        var rewritten = ""
        var cursor = line.startIndex
        var generated = Set<URL>()
        for reference in references(in: line) {
            guard case .link(let label, let destination, let image) = reference.kind else { continue }
            let labelText = String(line[label])
            let replacement: String
            switch parseLinkTarget(markdownDestination(line[destination])) {
            case .webURL, .mailto:
                continue
            case .file(let target):
                if image, FilePreview.media(displayPath: target.displayPath) != nil, labelText.isEmpty {
                    replacement = ""
                } else if allowLocalFiles, let url = internalURL(target) {
                    generated.insert(url)
                    replacement = "[\(labelText)](<\(url.absoluteString)>)"
                } else {
                    replacement = labelText
                }
            case .blocked:
                replacement = labelText
            }
            rewritten.append(contentsOf: line[cursor..<reference.range.lowerBound])
            rewritten += replacement
            cursor = reference.range.upperBound
        }
        rewritten.append(contentsOf: line[cursor...])
        guard var attributed = try? AttributedString(markdown: rewritten, options: options) else {
            return AttributedString(line)
        }
        if !generated.isEmpty, String(attributed.characters).contains(runtimeToken) {
            return AttributedString(line)
        }

        for run in attributed.runs.map({ $0 }) {
            if let url = run.link {
                if !isAllowedExternalURL(url) && !(allowLocalFiles && generated.contains(url) && decodeInternalURL(url) != nil) {
                    attributed[run.range].link = nil
                }
            } else if allowLocalFiles, run.inlinePresentationIntent?.contains(.code) == true,
                      let target = detectFilePathText(String(attributed[run.range].characters)),
                      let url = internalURL(target) {
                attributed[run.range].link = url
            }
        }
        return attributed
    }

    private static func internalURL(_ target: FileLinkTarget) -> URL? {
        var components = URLComponents()
        components.scheme = scheme
        components.host = runtimeToken
        components.path = "/open"
        let numbers = [("start", target.startLine), ("end", target.endLine), ("col", target.column)]
        components.queryItems = [URLQueryItem(name: "path", value: target.rpcPath)] + numbers.compactMap { name, number in
            number.map { URLQueryItem(name: name, value: String($0)) }
        }
        components.percentEncodedQuery = components.percentEncodedQuery?
            .replacingOccurrences(of: "(", with: "%28").replacingOccurrences(of: ")", with: "%29")
        return components.url
    }

    private static func positive(_ raw: String?) -> Int? {
        guard let raw, !raw.isEmpty, raw.utf8.allSatisfy({ (48...57).contains($0) }),
              let value = Int(raw), value > 0 else { return nil }
        return value
    }

    private static func splitLineSpec(_ raw: String)
        -> (path: Substring, start: Int?, end: Int?, column: Int?, colonSuffix: Bool) {
        if let match = raw.lowercased().firstMatch(of: /#l([0-9]+)(?:c([0-9]+))?(?:-l?([0-9]+)(?:c[0-9]+)?)?$/) {
            // ASCII の接尾辞だけを元の文字列から切り取る。
            let start = positive(String(match.1))
            let end = match.3.flatMap { positive(String($0)) }
            return (raw.dropLast(match.0.count), start,
                    start.flatMap { first in end.flatMap { $0 >= first ? $0 : nil } },
                    start == nil ? nil : match.2.flatMap { positive(String($0)) }, false)
        }
        if let match = raw.firstMatch(of: /:([0-9]+)(?::([0-9]+))?$/),
           raw[..<match.range.lowerBound].count > 1 {
            let start = positive(String(match.1))
            return (raw[..<match.range.lowerBound], start, nil,
                    start == nil ? nil : match.2.flatMap { positive(String($0)) }, true)
        }
        return (raw[...], nil, nil, nil, false)
    }

    private static func hasControls(_ path: String) -> Bool {
        path.unicodeScalars.contains { CharacterSet.controlCharacters.contains($0) }
    }

    private static func isDrivePath(_ path: String) -> Bool {
        path.prefixMatch(of: #/^[A-Za-z]:[\\/]/#) != nil
    }

    private static func stripVerbatimPrefix(_ path: String) -> String {
        guard path.hasPrefix(#"\\?\"#) else { return path }
        let suffix = String(path.dropFirst(4))
        return isDrivePath(suffix) ? suffix : path
    }

    private static func isLocalPath(_ path: String) -> Bool {
        let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let first = trimmed.first, !hasControls(path) else { return false }
        if let second = trimmed.dropFirst().first, isSeparator(first), isSeparator(second) { return false }
        return isDrivePath(trimmed) || trimmed.prefixMatch(of: /^[A-Za-z][A-Za-z0-9+.-]*:/) == nil
    }

    private static func isSeparator(_ character: Character) -> Bool {
        character == "/" || character == "\\"
    }

    /// RPC 用の通常パスは変換済みなので、file:// のパス部だけをデコードする。
    public static func displayPath(forRPCPath path: String) -> String? {
        guard path.lowercased().hasPrefix("file://") else { return isLocalPath(path) ? path : nil }
        guard !hasControls(path), !path.contains("#"), !path.contains("?"),
              path.lowercased().firstMatch(of: /%(?:00|2e|2f|5c)/) == nil else { return nil }
        let rest = path.dropFirst(7)
        let host = rest.prefix { !isSeparator($0) }
        var filePath = rest.dropFirst(host.count)
        if String(host).wholeMatch(of: /[A-Za-z]:/) != nil, !filePath.isEmpty {
            filePath = rest
        } else if !host.isEmpty, host.lowercased() != "localhost" {
            return nil
        }
        guard var display = String(filePath).removingPercentEncoding else { return nil }
        if display.prefixMatch(of: #/^/[A-Za-z]:(?:[\\/]|$)/#) != nil {
            display.removeFirst()
        }
        return isLocalPath(display) || display.wholeMatch(of: /[A-Za-z]:/) != nil ? display : nil
    }

    struct Reference {
        enum Kind {
            case code(Range<String.Index>)
            case link(label: Range<String.Index>, destination: Range<String.Index>, image: Bool)
        }

        let range: Range<String.Index>
        let kind: Kind

        func fileTarget(in text: String) -> FileLinkTarget? {
            let raw: String
            switch kind {
            case .code(let content):
                let code = text[content]
                guard !code.contains("["), !code.contains("\u{60}") else { return nil }
                raw = String(code)
            case .link(_, let destination, _):
                raw = FileLinkParser.markdownDestination(text[destination])
            }
            guard case .file(let target) = FileLinkParser.parseLinkTarget(raw) else { return nil }
            return target
        }
    }

    static func references(in line: String) -> [Reference] {
        guard line.contains("[") || line.contains("\u{60}") else { return [] }
        var result: [Reference] = []
        var labels: [(start: String.Index, content: String.Index)] = []
        var index = line.startIndex
        var backticks: [String.Index: (end: String.Index, next: String.Index?)]?
        while index < line.endIndex {
            let next = line.index(after: index)
            if line[index] == "\\", next < line.endIndex, isMarkdownEscape(line[next]) {
                index = line.index(after: next)
                continue
            }
            if line[index] == "\u{60}" {
                if backticks == nil { backticks = backtickRuns(in: line) }
                if let run = backticks?[index] {
                    if let closing = run.next, let end = backticks?[closing]?.end {
                        if labels.isEmpty {
                            result.append(Reference(range: index..<end, kind: .code(run.end..<closing)))
                        }
                        index = end
                    } else {
                        index = run.end
                    }
                    continue
                }
            }
            if line[index] == "[" {
                labels.append((index, next))
            } else if line[index] == "!", next < line.endIndex, line[next] == "[" {
                labels.append((index, line.index(after: next)))
                index = line.index(after: next)
                continue
            } else if line[index] == "]", let label = labels.popLast(), labels.isEmpty,
                      next < line.endIndex, line[next] == "(" {
                let start = line.index(after: next)
                guard let end = destinationEnd(in: line, from: start) else { break }
                let after = line.index(after: end)
                result.append(Reference(range: label.start..<after,
                                        kind: .link(label: label.content..<index, destination: start..<end,
                                                    image: line[label.start] == "!")))
                index = after
                continue
            }
            index = next
        }
        return result
    }

    private static func backtickRuns(in line: String) -> [String.Index: (end: String.Index, next: String.Index?)] {
        var runs: [String.Index: (end: String.Index, next: String.Index?)] = [:]
        var last: [Int: String.Index] = [:]
        var index = line.endIndex
        while index > line.startIndex {
            let end = index
            line.formIndex(before: &index)
            guard line[index] == "\u{60}" else { continue }
            var count = 1
            while index > line.startIndex, line[line.index(before: index)] == "\u{60}" {
                line.formIndex(before: &index)
                count += 1
            }
            // 直前の \ が先頭のバッククォートをエスケープした場合も、残りの列から開始できる。
            if count > 1 {
                let second = line.index(after: index)
                runs[second] = (end, last[count - 1])
            }
            runs[index] = (end, last.updateValue(index, forKey: count))
        }
        return runs
    }

    private static func destinationEnd(in line: String, from start: String.Index) -> String.Index? {
        var cursor = start
        while cursor < line.endIndex, line[cursor].isWhitespace, !line[cursor].isNewline {
            line.formIndex(after: &cursor)
        }
        let angled = cursor < line.endIndex && line[cursor] == "<"
        var insideAngle = angled
        var depth = 0
        while cursor < line.endIndex, !line[cursor].isNewline {
            let character = line[cursor]
            let next = line.index(after: cursor)
            if character == "\\", next < line.endIndex, isDestinationEscape(line[next]) {
                cursor = next
            } else if insideAngle {
                if character == ">" { insideAngle = false }
            } else if character == ")" {
                if depth == 0 { return cursor }
                depth -= 1
            } else if character == "(", !angled {
                depth += 1
            }
            line.formIndex(after: &cursor)
        }
        return nil
    }

    private static func isMarkdownEscape(_ character: Character) -> Bool {
        guard let value = character.asciiValue else { return false }
        return (33...47).contains(value) || (58...64).contains(value) ||
            (91...96).contains(value) || (123...126).contains(value)
    }

    private static func isDestinationEscape(_ character: Character) -> Bool {
        character == "\\" || character == "(" || character == ")" || character == "<" || character == ">"
    }

    private static func markdownDestination(_ raw: Substring) -> String {
        String(raw).replacingOccurrences(of: #"\\([()<>])"#, with: "$1", options: .regularExpression)
    }
}

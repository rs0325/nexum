public enum UnifiedDiffParser {
    public struct Line: Sendable {
        public enum Kind: Sendable { case header, hunk, addition, deletion, context }
        public let kind: Kind
        public let text: String
    }

    /// ハンク内の +++ / --- も変更行として扱い、末尾が切れた差分もそのまま返す。
    public static func parse(_ diff: String) -> [Line] {
        var inHunk = false
        return diff.split(whereSeparator: \.isNewline).map { line in
            let kind: Line.Kind
            if line.hasPrefix("@@") {
                inHunk = true
                kind = .hunk
            } else if inHunk && line.first == "+" {
                kind = .addition
            } else if inHunk && line.first == "-" {
                kind = .deletion
            } else if inHunk && line.first == " " {
                kind = .context
            } else {
                if !line.hasPrefix("\\") { inHunk = false }
                kind = .header
            }
            return Line(kind: kind, text: String(line))
        }
    }
}

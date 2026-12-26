public enum UnifiedDiffParser {
    public struct Line: Sendable {
        public enum Kind: Sendable { case header, hunk, addition, deletion, context }
        public let kind: Kind
        public let text: String
        public let oldLineNumber: Int?
        public let newLineNumber: Int?
    }

    /// ハンク内の +++ / --- も変更行として扱い、末尾が切れた差分もそのまま返す。
    public static func parse(_ diff: String) -> [Line] {
        var old: Int?
        var new: Int?
        return diff.split(whereSeparator: \.isNewline).map { line in
            let kind: Line.Kind
            if line.hasPrefix("@@") {
                let match = line.prefixMatch(of: /^@@ -([0-9]+)(?:,[0-9]+)? \+([0-9]+)(?:,[0-9]+)? @@/)
                old = match.flatMap { Int($0.1) }
                new = match.flatMap { Int($0.2) }
                kind = .hunk
            } else if old != nil && new != nil && line.first == "+" {
                kind = .addition
            } else if old != nil && new != nil && line.first == "-" {
                kind = .deletion
            } else if old != nil && new != nil && line.first == " " {
                kind = .context
            } else {
                if !line.hasPrefix("\\") { old = nil; new = nil }
                kind = .header
            }
            let left = kind == .context || kind == .deletion ? old : nil
            let right = kind == .context || kind == .addition ? new : nil
            if let left { old = left < Int.max ? left + 1 : nil }
            if let right { new = right < Int.max ? right + 1 : nil }
            return Line(kind: kind, text: String(line), oldLineNumber: left, newLineNumber: right)
        }
    }
}

import Foundation

public enum CodeTokenizer {
    public enum Kind: Sendable { case comment, string, keyword, number, function }
    public struct Token: Sendable {
        public let kind: Kind
        public let range: NSRange
    }

    private static let pattern = try! NSRegularExpression(
        pattern: #"(//[^\n]*|#[^\n]*)|("(?:\\.|[^"\\\n])*+"|'(?:\\.|[^'\\\n])*+')|\b(func|fn|let|var|const|if|else|return|for|in|while|class|struct|enum|import|from|def|async|await|try|throw|true|false|null|nil|pub|public|private|function|export|type|switch|case|break)\b|\b(\d+(?:\.\d+)?)\b|\b([a-zA-Z_]\w*)(?=\s*\()"#
    )

    /// UTF-16 範囲を返す。200 KB を超えるブロックは無着色とする。
    public static func tokens(_ text: String) -> [Token] {
        guard text.utf8.count <= 200_000 else { return [] }
        let kinds: [Kind] = [.comment, .string, .keyword, .number, .function]
        return pattern.matches(in: text, range: NSRange(location: 0, length: text.utf16.count)).compactMap { match in
            guard let i = kinds.indices.first(where: { match.range(at: $0 + 1).location != NSNotFound }) else { return nil }
            return Token(kind: kinds[i], range: match.range)
        }
    }
}

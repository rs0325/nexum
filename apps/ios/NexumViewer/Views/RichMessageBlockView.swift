import SwiftUI
import NexumViewerCore

struct RichMessageBlockView: View {
    let item: TimelineItem
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary

    var body: some View {
        if !item.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            MarkdownContentView(text: item.text, groupMedia: store.canEdit, streaming: item.streaming) { paths in
                if store.canEdit {
                    let media = paths.filter { FilePreview.media(path: $0) != nil }
                    if !media.isEmpty {
                        FlowLayout(spacing: 8) {
                            ForEach(Array(media.enumerated()), id: \.offset) { _, path in
                                RemoteTile(store: store, peerID: peerID, session: session,
                                           name: (path as NSString).lastPathComponent, path: path,
                                           kind: FileKind(path: path), bytes: nil, media: FilePreview.media(path: path))
                                    .id(path)
                            }
                        }
                    }
                    ForEach(paths.filter { FilePreview.media(path: $0) == nil }, id: \.self) { path in
                        FilePreviewButton(store: store, peerID: peerID, workspaceID: session.workspaceID,
                                          path: path, sessionID: session.sessionID) {
                            let kind = FileKind(path: path)
                            Label((path as NSString).lastPathComponent, systemImage: kind == .directory ? "folder" : "doc")
                                .font(.caption.bold()).foregroundStyle(AppTheme.file(kind))
                                .padding(6).background(AppTheme.surfaceElevated, in: Capsule())
                        }
                    }
                }
            }
        }
        if store.canEdit, !item.attachments.isEmpty {
            FlowLayout(spacing: 8) {
                ForEach(Array(item.attachments.enumerated()), id: \.offset) { _, file in
                    RemoteTile(store: store, peerID: peerID, session: session, name: file.name, path: file.path,
                               kind: file.kind, bytes: file.byteLength, media: file.media)
                        .id(file.path)
                }
            }
        }
    }
}

private struct RemoteTile: View {
    private static let thumbnails: NSCache<NSString, UIImage> = {
        let cache = NSCache<NSString, UIImage>()
        cache.countLimit = 100
        return cache
    }()

    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary
    let name: String
    let path: String?
    let kind: FileKind?
    let bytes: Int?
    let media: FilePreview.Media?
    @State private var preview: FilePreview?
    @State private var thumbnail: UIImage?
    @State private var loading = false
    @State private var showing = false
    @State private var failure: String?

    private var tile: some View {
        AttachmentTile(name: name, kind: kind, bytes: bytes, media: media, image: thumbnail)
    }

    var body: some View {
        if let path {
            if kind == .directory {
                Button { showing = true } label: { tile }
                    .buttonStyle(.plain)
                    .sheet(isPresented: $showing) {
                        NavigationStack {
                            WorkspaceFilesView(store: store, peerID: peerID, workspaceID: session.workspaceID,
                                               sessionID: session.sessionID, initialPath: path)
                                .toolbar { Button("閉じる") { showing = false } }
                        }
                    }
            } else if let media {
                Button {
                    KeyboardDismiss.close()
                    failure = nil
                    showing = true
                } label: { tile }
                .buttonStyle(.plain)
                .task(id: store.connected) {
                    if media == .image, thumbnail == nil, FilePreview.canLoadThumbnail(path: path, role: store.role) {
                        if let cached = Self.thumbnails.object(forKey: cacheKey(path)) {
                            thumbnail = cached
                        } else {
                            await load(path)
                        }
                    }
                }
                .fullScreenCover(isPresented: $showing, onDismiss: {
                    if media == .video { preview = nil }
                }) {
                    if let preview, store.canEdit {
                        MediaLightbox(preview: preview) { showing = false }
                    } else {
                        VStack {
                            if let failure { Text(failure) } else { ProgressView() }
                            Button("閉じる") { showing = false }
                        }
                        .task { await load(path) }
                    }
                }
            } else {
                FilePreviewButton(store: store, peerID: peerID, workspaceID: session.workspaceID,
                                  path: path, sessionID: session.sessionID) { tile }
            }
        } else {
            tile
        }
    }

    private func cacheKey(_ path: String) -> NSString {
        [peerID, session.workspaceID, session.sessionID, path].joined(separator: "\0") as NSString
    }

    private func load(_ path: String) async {
        guard preview == nil, !loading else { return }
        guard store.connected, store.canEdit else {
            failure = "対象 PC への接続を確認してください。"
            return
        }
        loading = true
        defer { loading = false }
        do {
            let result = try await store.memberClient().filePreview(workspaceID: session.workspaceID,
                                                                     sessionID: session.sessionID, path: path, peerID: peerID)
            preview = result
            if thumbnail == nil, case .image(let data) = result,
               let image = await Task.detached(priority: .utility, operation: {
                   UIImage(data: data)?.preparingThumbnail(of: CGSize(width: 288, height: 288))
               }).value {
                Self.thumbnails.setObject(image, forKey: cacheKey(path))
                thumbnail = image
            }
        } catch { failure = FilePreview.errorMessage(error) }
    }
}

@MainActor
private final class ParsedMarkdown {
    enum Block {
        case prose([Line], [String])
        case media([String])
        case code(String, String)
    }

    enum Line {
        case heading(Int, AttributedString), quote(AttributedString), rule
        case list(String, AttributedString), text(AttributedString)

        init(_ line: String) {
            switch MarkdownBlock.Line(line) {
            case .heading(let level, let title): self = .heading(level, parseInline(title))
            case .quote(let quote): self = .quote(parseInline(quote))
            case .rule: self = .rule
            case .list(let marker, let value): self = .list(marker, parseInline(value))
            case .text(let value): self = .text(parseInline(value))
            }
        }
    }

    private static let cache: NSCache<NSString, ParsedMarkdown> = {
        let cache = NSCache<NSString, ParsedMarkdown>()
        cache.countLimit = 200
        return cache
    }()
    let blocks: [Block]

    private init(_ text: String, groupMedia: Bool) {
        blocks = MarkdownBlock.split(text, groupMedia: groupMedia).map { block in
            switch block {
            case .prose(let value):
                .prose(value.components(separatedBy: "\n").map(Line.init),
                       groupMedia ? FilePreview.localPaths(in: value) : [])
            case .media(let paths): .media(paths)
            case .code(let value, let language): .code(value, language)
            }
        }
    }

    static func parse(_ text: String, groupMedia: Bool, streaming: Bool) -> ParsedMarkdown {
        if streaming { return ParsedMarkdown(text, groupMedia: groupMedia) }
        let key = ((groupMedia ? "1" : "0") + text) as NSString
        if let parsed = cache.object(forKey: key) { return parsed }
        let parsed = ParsedMarkdown(text, groupMedia: groupMedia)
        cache.setObject(parsed, forKey: key)
        return parsed
    }
}

struct MarkdownContentView<References: View>: View {
    private let parsed: ParsedMarkdown
    let references: @MainActor ([String]) -> References

    init(text: String, groupMedia: Bool = false, streaming: Bool = false,
         @ViewBuilder references: @escaping @MainActor ([String]) -> References = { _ in EmptyView() }) {
        parsed = ParsedMarkdown.parse(text, groupMedia: groupMedia, streaming: streaming)
        self.references = references
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(Array(parsed.blocks.enumerated()), id: \.offset) { _, block in
                switch block {
                case .prose(let lines, let paths):
                    Prose(lines: lines)
                    if !paths.isEmpty { references(paths) }
                case .media(let paths):
                    references(paths)
                case .code(let text, let language):
                    CodeBlock(text: text, language: language)
                }
            }
        }
    }
}

func inlineMarkdown(_ line: String) -> Text {
    Text(parseInline(line))
}

private func parseInline(_ line: String) -> AttributedString {
    let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
    return (try? AttributedString(markdown: line, options: options)) ?? AttributedString(line)
}

private struct Prose: View {
    let lines: [ParsedMarkdown.Line]

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                switch line {
                case .heading(let level, let title):
                    Text(title).font(level <= 2 ? .title3.bold() : .headline)
                case .quote(let quote):
                    Text(quote).foregroundStyle(AppTheme.textMuted)
                        .padding(.leading, 10).overlay(alignment: .leading) {
                            Rectangle().fill(AppTheme.borderStrong).frame(width: 3)
                        }
                case .rule:
                    Divider()
                case .list(let marker, let value):
                    HStack(alignment: .firstTextBaseline) {
                        Text(verbatim: marker)
                        Text(value)
                    }
                case .text(let value):
                    Text(value)
                }
            }
        }
        .textSelection(.enabled)
    }
}

private struct CodeBlock: View {
    let text: String
    let language: String
    @State private var highlighted: AttributedString?

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(language.isEmpty ? "コード" : language)
                Spacer()
                Button("コピー", systemImage: "doc.on.doc") { UIPasteboard.general.string = text }
            }
            .font(.caption).padding(8).background(AppTheme.surfaceElevated)
            ScrollView(.horizontal) {
                (highlighted.map(Text.init) ?? Text(verbatim: text))
                    .font(.system(.callout, design: .monospaced)).textSelection(.enabled).padding(10)
            }
        }
        .background(AppTheme.bg, in: RoundedRectangle(cornerRadius: 8))
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .task(id: text) {
            highlighted = nil
            guard text.utf8.count <= 200_000 else { return }
            try? await Task.sleep(for: .milliseconds(120))
            guard !Task.isCancelled else { return }
            let result = await Self.highlight(text)
            if !Task.isCancelled { highlighted = result }
        }
    }

    nonisolated private static func highlight(_ text: String) async -> AttributedString? {
        highlightedCode(text)
    }
}

nonisolated func highlightedCode(_ text: String) -> AttributedString? {
    let tokens = CodeTokenizer.tokens(text)
    guard !tokens.isEmpty else { return nil }
    let result = NSMutableAttributedString(string: text)
    for token in tokens {
        if Task.isCancelled { return nil }
        let color: Color = switch token.kind {
        case .keyword: AppTheme.Syntax.keyword
        case .string: AppTheme.Syntax.string
        case .comment: AppTheme.Syntax.comment
        case .number: AppTheme.Syntax.number
        case .function: AppTheme.Syntax.function
        }
        result.addAttribute(.foregroundColor, value: UIColor(color), range: token.range)
    }
    return AttributedString(result)
}

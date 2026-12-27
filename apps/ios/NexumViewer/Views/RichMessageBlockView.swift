import SwiftUI
import NexumViewerCore

struct RichMessageBlockView: View {
    let item: TimelineItem
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary

    var body: some View {
        if !item.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            MarkdownContentView(text: item.text, groupMedia: store.canEdit) { paths in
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
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary
    let name: String
    let path: String?
    let kind: FileKind?
    let bytes: Int?
    let media: FilePreview.Media?
    @State private var preview: FilePreview?
    @State private var loading = false
    @State private var showing = false
    @State private var failure: String?

    private var tile: some View {
        let image: UIImage? = if case .image(let data) = preview { UIImage(data: data) } else { nil }
        return AttachmentTile(name: name, kind: kind, bytes: bytes, media: media, image: image)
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
                    if media == .image, FilePreview.canLoadThumbnail(path: path, role: store.role) {
                        await load(path)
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
        } catch { failure = FilePreview.errorMessage(error) }
    }
}

struct MarkdownContentView<References: View>: View {
    let text: String
    let groupMedia: Bool
    let references: @MainActor ([String]) -> References

    init(text: String, groupMedia: Bool = false,
         @ViewBuilder references: @escaping @MainActor ([String]) -> References = { _ in EmptyView() }) {
        self.text = text
        self.groupMedia = groupMedia
        self.references = references
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(Array(MarkdownBlock.split(text, groupMedia: groupMedia).enumerated()), id: \.offset) { _, block in
                switch block {
                case .prose(let text):
                    Prose(text: text)
                    if groupMedia { references(FilePreview.localPaths(in: text)) }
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
    let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
    return Text((try? AttributedString(markdown: line, options: options)) ?? AttributedString(line))
}

private struct Prose: View {
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(text.components(separatedBy: "\n").enumerated()), id: \.offset) { _, line in
                switch MarkdownBlock.Line(line) {
                case .heading(let level, let title):
                    inlineMarkdown(title).font(level <= 2 ? .title3.bold() : .headline)
                case .quote(let quote):
                    inlineMarkdown(quote).foregroundStyle(AppTheme.textMuted)
                        .padding(.leading, 10).overlay(alignment: .leading) {
                            Rectangle().fill(AppTheme.borderStrong).frame(width: 3)
                        }
                case .rule:
                    Divider()
                case .list(let marker, let value):
                    HStack(alignment: .firstTextBaseline) {
                        Text(verbatim: marker)
                        inlineMarkdown(value)
                    }
                case .text(let value):
                    inlineMarkdown(value)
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

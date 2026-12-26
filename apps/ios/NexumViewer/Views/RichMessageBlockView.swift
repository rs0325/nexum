import SwiftUI
import NexumViewerCore

struct RichMessageBlockView: View {
    let item: TimelineItem
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary

    var body: some View {
        ForEach(Array(MarkdownBlock.split(item.text).enumerated()), id: \.offset) { _, block in
            switch block {
            case .prose(let text):
                Prose(text: text)
                ForEach(FilePreview.localPaths(in: text), id: \.self) { path in
                    file((path as NSString).lastPathComponent, path, FileKind(path: path))
                }
            case .code(let text, let language):
                CodeBlock(text: text, language: language)
            }
        }
        ForEach(Array(item.attachments.enumerated()), id: \.offset) { _, attachment in
            file(attachment.name, attachment.path, attachment.kind)
        }
    }

    @ViewBuilder
    private func file(_ name: String, _ path: String?, _ kind: FileKind?) -> some View {
        let chip = Label(name, systemImage: kind == .directory ? "folder" : "doc")
            .font(.caption.bold()).foregroundStyle(AppTheme.file(kind))
            .padding(6).background(AppTheme.surfaceElevated, in: Capsule())
        if store.canEdit, let path {
            if FilePreview.canLoadThumbnail(path: path, role: store.role) {
                Thumbnail(store: store, peerID: peerID, session: session, path: path)
                    .id(path)
            }
            FilePreviewButton(store: store, peerID: peerID, workspaceID: session.workspaceID,
                              path: path, sessionID: session.sessionID) { chip }
        } else if store.canEdit {
            chip
        }
    }
}

private struct Thumbnail: View {
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary
    let path: String
    @State private var preview: FilePreview?

    var body: some View {
        VStack {
            if let preview { MediaPreviewView(preview: preview, thumbnail: true) }
        }
        .task(id: store.connected) {
            guard preview == nil, store.connected, store.canEdit else { return }
            preview = try? await store.memberClient().filePreview(workspaceID: session.workspaceID,
                                                                  sessionID: session.sessionID, path: path, peerID: peerID)
        }
    }
}

private struct Prose: View {
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(text.components(separatedBy: "\n").enumerated()), id: \.offset) { _, line in
                let hashes = line.prefix(while: { $0 == "#" }).count
                if (1...6).contains(hashes), line.dropFirst(hashes).first == " " {
                    markdown(String(line.dropFirst(hashes + 1))).font(hashes <= 2 ? .title3.bold() : .headline)
                } else if line.hasPrefix(">") {
                    markdown(String(line.dropFirst())).foregroundStyle(AppTheme.textMuted)
                        .padding(.leading, 10).overlay(alignment: .leading) {
                            Rectangle().fill(AppTheme.borderStrong).frame(width: 3)
                        }
                } else {
                    markdown(line)
                }
            }
        }
        .textSelection(.enabled)
    }

    private func markdown(_ line: String) -> Text {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        return Text((try? AttributedString(markdown: line, options: options)) ?? AttributedString(line))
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

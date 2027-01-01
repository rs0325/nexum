import SwiftUI
import UIKit
import ImageIO
import NexumViewerCore

struct RichMessageBlockView: View {
    let item: TimelineItem
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary

    var body: some View {
        if !item.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            MarkdownContentView(text: item.text, groupMedia: store.canEdit, allowLocalFiles: store.canEdit,
                                streaming: item.streaming) { paths in
                if store.canEdit {
                    FlowLayout(spacing: 8) {
                        ForEach(Array(paths.enumerated()), id: \.offset) { _, path in
                            if let display = FileLinkParser.displayPath(forRPCPath: path) {
                                let name = display.split(whereSeparator: { $0 == "/" || $0 == "\\" }).last.map(String.init)
                                RemoteTile(store: store, peerID: peerID, session: session, name: name ?? display,
                                           path: path, kind: FileKind(path: display), bytes: nil,
                                           media: FilePreview.media(displayPath: display), displayPath: display)
                                    .id(path)
                            }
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

@MainActor
func clearMessageCaches() {
    RemoteTile.thumbnails.removeAllObjects()
    ParsedMarkdown.cache.removeAllObjects()
}

private struct RemoteTile: View {
    private static let thumbnailLoader = ThumbnailLoadCoordinator<UIImage?>()
    static let thumbnails: NSCache<NSString, UIImage> = {
        let cache = NSCache<NSString, UIImage>()
        cache.countLimit = 100
        cache.totalCostLimit = 24 * 1024 * 1024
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
    var displayPath: String? = nil
    @Environment(\.openMediaLightbox) private var openMediaLightbox
    @State private var thumbnail: UIImage?
    @State private var showingDirectory = false

    private var tile: some View {
        AttachmentTile(name: name, kind: kind, bytes: bytes, media: media, image: thumbnail)
    }

    var body: some View {
        if let path {
            if kind == .directory {
                Button { showingDirectory = true } label: { tile }
                    .buttonStyle(.plain)
                    .sheet(isPresented: $showingDirectory) {
                        NavigationStack {
                            WorkspaceFilesView(store: store, peerID: peerID, workspaceID: session.workspaceID,
                                               sessionID: session.sessionID, initialPath: path)
                                .toolbar { Button("閉じる") { showingDirectory = false } }
                        }
                    }
            } else if let media {
                Button {
                    KeyboardDismiss.close()
                    openMediaLightbox?(.init(source: .remote(peerID: peerID, workspaceID: session.workspaceID,
                                                              sessionID: session.sessionID, path: path,
                                                              displayPath: displayPath, media: media)))
                } label: { tile }
                .buttonStyle(.plain)
                .task(id: store.connected) {
                    if media == .image, thumbnail == nil,
                       FilePreview.canLoadThumbnail(path: path, role: store.role, pathIsNormalized: displayPath != nil) {
                        await loadThumbnail(path)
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

    private func loadThumbnail(_ path: String) async {
        let workspaceID = session.workspaceID
        let sessionID = session.sessionID
        let cacheKey = [peerID, workspaceID, sessionID, path].joined(separator: "\0")
        if let cached = Self.thumbnails.object(forKey: cacheKey as NSString) {
            thumbnail = cached
            return
        }
        guard store.connected, let client = try? store.memberClient() else { return }

        let key = ThumbnailLoadCoordinator<UIImage?>.Key(peerID: peerID, workspaceID: workspaceID,
                                                         sessionID: sessionID, path: path)
        do {
            let image = try await Self.thumbnailLoader.load(key) { [peerID, displayPath] in
                let decoded: CGImage
                do {
                    let preview = try await client.filePreview(workspaceID: workspaceID, sessionID: sessionID,
                                                               path: path, peerID: peerID, displayPath: displayPath)
                    try Task.checkCancellation()
                    guard case .image(let data) = preview, let image = Self.downsample(data) else { return nil }
                    decoded = image
                }
                return try await Self.cacheThumbnail(decoded, key: cacheKey)
            }
            guard !Task.isCancelled, store.canEdit else { return }
            thumbnail = image
        } catch {
            // 取得できない場合も、種類とファイル名を表示するタイルは利用できる。
        }
    }

    nonisolated private static func downsample(_ data: Data) -> CGImage? {
        let sourceOptions = [kCGImageSourceShouldCache: false] as CFDictionary
        let thumbnailOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: 288,
            kCGImageSourceShouldCacheImmediately: true,
        ]
        guard let source = CGImageSourceCreateWithData(data as CFData, sourceOptions) else { return nil }
        return CGImageSourceCreateThumbnailAtIndex(source, 0, thumbnailOptions as CFDictionary)
    }

    private static func cacheThumbnail(_ decoded: CGImage, key: String) throws -> UIImage {
        try Task.checkCancellation()
        let image = UIImage(cgImage: decoded)
        thumbnails.setObject(image, forKey: key as NSString, cost: decoded.bytesPerRow * decoded.height)
        return image
    }
}

@MainActor
private final class ParsedMarkdown {
    enum Block {
        case prose([Line], [String])
        case media([String])
        case code(String, String)
        case table(ParsedTable, [String])
    }

    enum Line {
        case heading(Int, AttributedString), quote(AttributedString), rule
        case list(String, AttributedString), text(AttributedString)

        init(_ line: String, allowLocalFiles: Bool) {
            switch MarkdownBlock.Line(line) {
            case .heading(let level, let title): self = .heading(level, parseInline(title, allowLocalFiles: allowLocalFiles))
            case .quote(let quote): self = .quote(parseInline(quote, allowLocalFiles: allowLocalFiles))
            case .rule: self = .rule
            case .list(let marker, let value): self = .list(marker, parseInline(value, allowLocalFiles: allowLocalFiles))
            case .text(let value): self = .text(parseInline(value, allowLocalFiles: allowLocalFiles))
            }
        }
    }

    static let cache: NSCache<NSString, ParsedMarkdown> = {
        let cache = NSCache<NSString, ParsedMarkdown>()
        cache.countLimit = 200
        cache.totalCostLimit = 16 * 1024 * 1024
        return cache
    }()
    let blocks: [Block]

    private init(_ text: String, groupMedia: Bool, allowLocalFiles: Bool, streaming: Bool) {
        blocks = MarkdownBlock.split(text, groupMedia: groupMedia, streaming: streaming).map { block in
            switch block {
            case .prose(let value):
                return .prose(value.components(separatedBy: "\n").map { Line($0, allowLocalFiles: allowLocalFiles) },
                              groupMedia ? FilePreview.mediaPaths(in: value) : [])
            case .media(let paths):
                return .media(paths)
            case .code(let value, let language):
                return .code(value, language)
            case .table(let table):
                let rows = [table.headers] + table.rows
                let paths = groupMedia ? FilePreview.mediaPaths(in: rows.joined().joined(separator: "\n")) : []
                return .table(ParsedTable(rows: rows, alignments: table.alignments, allowLocalFiles: allowLocalFiles), paths)
            }
        }
    }

    static func parse(_ text: String, groupMedia: Bool, allowLocalFiles: Bool, streaming: Bool) -> ParsedMarkdown {
        if streaming { return ParsedMarkdown(text, groupMedia: groupMedia, allowLocalFiles: allowLocalFiles, streaming: true) }
        let key = ((groupMedia ? "1" : "0") + (allowLocalFiles ? "1" : "0") + text) as NSString
        if let parsed = cache.object(forKey: key) { return parsed }
        let parsed = ParsedMarkdown(text, groupMedia: groupMedia, allowLocalFiles: allowLocalFiles, streaming: false)
        cache.setObject(parsed, forKey: key, cost: key.length * MemoryLayout<UInt16>.stride)
        return parsed
    }
}

struct MarkdownContentView<References: View>: View {
    private let parsed: ParsedMarkdown
    let references: @MainActor ([String]) -> References

    init(text: String, groupMedia: Bool = false, allowLocalFiles: Bool = false, streaming: Bool = false,
         @ViewBuilder references: @escaping @MainActor ([String]) -> References = { _ in EmptyView() }) {
        parsed = ParsedMarkdown.parse(text, groupMedia: groupMedia, allowLocalFiles: allowLocalFiles, streaming: streaming)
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
                case .table(let table, let paths):
                    MarkdownTableView(table: table)
                    if !paths.isEmpty { references(paths) }
                }
            }
        }
    }
}

func inlineMarkdown(_ line: String, allowLocalFiles: Bool = false) -> some View {
    Text(parseInline(line, allowLocalFiles: allowLocalFiles))
        .tint(AppTheme.link)
}

private func parseInline(_ line: String, allowLocalFiles: Bool) -> AttributedString {
    var attributed = FileLinkParser.parseInlineMarkdown(line, allowLocalFiles: allowLocalFiles)
    for range in attributed.runs.compactMap({ $0.link == nil ? nil : $0.range }) {
        attributed[range].foregroundColor = AppTheme.link
        attributed[range].underlineStyle = .single
    }
    return attributed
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
        .tint(AppTheme.link)
    }
}

@MainActor
private struct ParsedTable {
    let alignments: [MarkdownBlock.ColumnAlignment]
    let widths: [CGFloat]
    private let rows: [[String]]
    private let parsedRows: [[AttributedString]]?
    private let allowLocalFiles: Bool

    init(rows: [[String]], alignments: [MarkdownBlock.ColumnAlignment], allowLocalFiles: Bool) {
        self.rows = rows
        self.alignments = alignments
        self.allowLocalFiles = allowLocalFiles
        parsedRows = rows.count <= 200 / alignments.count ? rows.map { row in
            row.map { parseInline($0, allowLocalFiles: allowLocalFiles) }
        } : nil

        let headerFont = UIFont.systemFont(ofSize: 13, weight: .semibold)
        let bodyFont = UIFont.monospacedDigitSystemFont(ofSize: 13, weight: .regular)
        var widths = Array(repeating: CGFloat(72), count: alignments.count)
        for (index, row) in rows.prefix(41).enumerated() {
            let font = index == 0 ? headerFont : bodyFont
            for (column, cell) in row.enumerated() {
                let visibleText = String((parsedRows?[index][column] ?? parseInline(cell, allowLocalFiles: allowLocalFiles)).characters)
                let width = (visibleText as NSString).size(withAttributes: [.font: font]).width
                widths[column] = max(widths[column], min(220, ceil(width) + 20))
            }
        }
        self.widths = widths
    }

    var rowIndices: Range<Int> { rows.indices }

    func cell(row: Int, column: Int) -> AttributedString {
        parsedRows?[row][column] ?? parseInline(rows[row][column], allowLocalFiles: allowLocalFiles)
    }
}

private struct MarkdownTableView: View {
    let table: ParsedTable
    @ScaledMetric(relativeTo: .footnote) private var widthScale: CGFloat = 1
    @State private var availableWidth: CGFloat = 0

    var body: some View {
        let baseWidth = table.widths.reduce(0, +)
        let scale = max(widthScale, availableWidth / baseWidth)
        let widths = table.widths.map { $0 * scale }
        HorizontalScrollBlock {
            LazyVStack(spacing: 0) {
                row(0, widths: widths)
                    .font(.footnote.weight(.semibold))
                    .background(AppTheme.surfaceElevated)
                    .overlay(alignment: .bottom) {
                        Rectangle().fill(AppTheme.borderStrong).frame(height: 1)
                    }
                ForEach(table.rowIndices.dropFirst(), id: \.self) { index in
                    row(index, widths: widths)
                        .font(.footnote.monospacedDigit())
                        .overlay(alignment: .bottom) {
                            if index < table.rowIndices.upperBound - 1 {
                                Rectangle().fill(AppTheme.border).frame(height: 0.5)
                            }
                        }
                }
            }
            .frame(width: baseWidth * scale)
            .foregroundStyle(AppTheme.text)
            .textSelection(.enabled)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(AppTheme.bg)
        .overlay {
            RoundedRectangle(cornerRadius: 8).strokeBorder(AppTheme.border, lineWidth: 1)
                .allowsHitTesting(false)
        }
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { availableWidth = $0 }
    }

    private func row(_ index: Int, widths: [CGFloat]) -> some View {
        MarkdownTableRow(widths: widths) {
            ForEach(widths.indices, id: \.self) { column in
                let alignment: (Alignment, TextAlignment) = switch table.alignments[column] {
                case .leading: (.topLeading, .leading)
                case .center: (.top, .center)
                case .trailing: (.topTrailing, .trailing)
                }
                Text(table.cell(row: index, column: column))
                    .tint(AppTheme.link)
                    .multilineTextAlignment(alignment.1)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: alignment.0)
                    .overlay(alignment: .trailing) {
                        if column < widths.count - 1 {
                            Rectangle().fill(AppTheme.border).frame(width: 0.5)
                        }
                    }
            }
        }
    }
}

private struct MarkdownTableRow: Layout {
    let widths: [CGFloat]

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let height = zip(subviews, widths).map { subview, width in
            subview.sizeThatFits(ProposedViewSize(width: width, height: nil)).height
        }.max() ?? 0
        return CGSize(width: widths.reduce(0, +), height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        for (subview, width) in zip(subviews, widths) {
            subview.place(at: CGPoint(x: x, y: bounds.minY), anchor: .topLeading,
                          proposal: ProposedViewSize(width: width, height: bounds.height))
            x += width
        }
    }
}

private struct HorizontalScrollBlock<Content: View>: View {
    private final class FrameBox {
        var frame: CGRect?
    }

    @Environment(\.horizontalScrollRegions) private var regions
    @Environment(\.workbenchPage) private var page
    @State private var id = UUID()
    @State private var frameBox = FrameBox()
    @ViewBuilder let content: () -> Content

    var body: some View {
        ScrollView(.horizontal, showsIndicators: true) {
            content()
                .onGeometryChange(for: CGRect?.self) { geometry in
                    guard let viewport = geometry.bounds(of: .scrollView(axis: .horizontal)), !viewport.isEmpty,
                          geometry.size.width > viewport.width + 1 else { return nil }
                    let visible = geometry.bounds(of: .scrollView(axis: .vertical))
                        .map { viewport.intersection($0) } ?? viewport
                    guard !visible.isEmpty else { return nil }
                    // 子の座標で取得した可視領域を、ドロワーのジェスチャーと同じ座標へ移す。
                    let origin = geometry.frame(in: .named("workbench")).origin
                    return visible.offsetBy(dx: origin.x, dy: origin.y)
                } action: { frame in
                    frameBox.frame = frame
                    register(frame)
                }
        }
        .scrollBounceBehavior(.basedOnSize, axes: .horizontal)
        .onAppear { register(frameBox.frame) }
        .onDisappear { regions?.remove(id) }
    }

    private func register(_ frame: CGRect?) {
        if let frame {
            regions?.update(id, frame: frame, page: page)
        } else {
            regions?.remove(id)
        }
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
            HorizontalScrollBlock {
                (highlighted.map(Text.init) ?? Text(verbatim: text))
                    .font(.system(.callout, design: .monospaced))
                    .fixedSize(horizontal: true, vertical: false)
                    .textSelection(.enabled)
                    .padding(10)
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

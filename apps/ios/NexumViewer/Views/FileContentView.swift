import SwiftUI
import NexumViewerCore

struct FilePreviewButton<Content: View>: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let path: String
    let sessionID: String?
    @ViewBuilder let label: () -> Content
    @State private var showing = false

    var body: some View {
        if store.canEdit {
            Button { showing = true } label: { label() }
                .buttonStyle(.plain)
                .sheet(isPresented: $showing) {
                    if store.canEdit {
                        NavigationStack {
                            FileContentView(store: store, peerID: peerID, workspaceID: workspaceID,
                                            path: path, sessionID: sessionID)
                                .toolbar {
                                    ToolbarItem(placement: .cancellationAction) {
                                        Button("閉じる", systemImage: "xmark") { showing = false }
                                    }
                                }
                        }
                        .mediaLightboxHost(store: store)
                    }
                }
        }
    }
}

struct FileContentView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let path: String
    var sessionID: String? = nil
    var displayPath: String? = nil
    var startLine: Int? = nil
    var endLine: Int? = nil
    @State private var directoryListing: FsListDirResult?
    @State private var preview: FilePreview?
    @State private var failure: String?
    @State private var wrap = true

    var body: some View {
        if store.canEdit {
            if let directoryListing {
                WorkspaceFilesView(store: store, peerID: peerID, workspaceID: workspaceID, sessionID: sessionID,
                                   initialPath: path, initialListing: directoryListing)
            } else {
                fileBody
            }
        }
    }

    private var fileBody: some View {
        VStack(spacing: 0) {
            ScrollView(.horizontal) {
                Text(verbatim: (displayPath ?? path).replacingOccurrences(of: "\\", with: "/")
                    .split(separator: "/").joined(separator: "  ›  "))
                    .font(.caption).foregroundStyle(AppTheme.textMuted).padding(10)
            }
            .defaultScrollAnchor(.trailing)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(AppTheme.surfaceElevated)
            Divider()
            if let failure {
                ContentUnavailableView(failure, systemImage: "exclamationmark.triangle")
            } else if let preview {
                switch preview {
                case .text(let text, let truncated):
                    VStack {
                        if truncated {
                            Label("2 MiB を超えたため、検索・コピーは表示部分のみです。", systemImage: "exclamationmark.triangle")
                                .foregroundStyle(.orange)
                        }
                        CodeText(text: text, wrap: wrap, truncated: truncated, startLine: startLine, endLine: endLine)
                    }
                    .toolbar {
                        Toggle("折り返し", systemImage: "return", isOn: $wrap).toggleStyle(.button)
                        Button("本文をコピー", systemImage: "doc.on.doc") { UIPasteboard.general.string = text }
                    }
                case .metadata(let bytes, let mime, let truncated):
                    ContentUnavailableView(truncated ? "上限を超えたため情報のみ表示します" : "この形式は iOS でプレビューできません",
                                           systemImage: "doc", description: Text("\(mime ?? "バイナリ") · \(bytes) バイト"))
                case .image, .video:
                    MediaPreviewView(preview: preview)
                }
            } else { ProgressView() }
        }
        .background(AppTheme.bg)
        .navigationTitle(((displayPath ?? path).replacingOccurrences(of: "\\", with: "/") as NSString).lastPathComponent)
        .navigationBarTitleDisplayMode(.inline)
        .task { await load() }
    }

    private func load() async {
        guard preview == nil, store.canEdit else { return }
        failure = nil
        do {
            let client = try store.memberClient()
            do {
                preview = try await loadPreview(client)
            } catch PeerClientError.rpcFailure(let rpc) where
                        displayPath != nil && rpc.code == "invalid_params" &&
                        rpc.message == "target path must be a regular file" {
                try Task.checkCancellation()
                guard store.canEdit else { return }
                directoryListing = try? await client.listDirectory(workspaceID: workspaceID, sessionID: sessionID,
                                                                    path: path, peerID: peerID)
                if directoryListing == nil { throw PeerClientError.rpcFailure(rpc) }
            }
        } catch {
            if !Task.isCancelled { failure = FilePreview.errorMessage(error) }
        }
    }

    private func loadPreview(_ client: PeerClient) async throws -> FilePreview {
        do {
            return try await client.filePreview(workspaceID: workspaceID, sessionID: sessionID, path: path,
                                                peerID: peerID, displayPath: displayPath)
        } catch PeerClientError.rpcFailure(let rpc) where
                    displayPath != nil && rpc.code == "invalid_params" &&
                    rpc.message == "image preview target must be a regular file" {
            // 画像プレビューを先に試した場合も、readFile の応答に基づいてディレクトリか判断する。
            _ = try await client.readFile(workspaceID: workspaceID, sessionID: sessionID,
                                          path: path, maxBytes: 1, peerID: peerID)
            throw PeerClientError.rpcFailure(rpc)
        }
    }
}

private struct CodeText: View {
    let text: String
    let wrap: Bool
    let truncated: Bool
    let startLine: Int?
    let endLine: Int?
    @State private var lines: [Substring] = []
    @State private var query = ""
    @State private var matches: [Int] = []
    @State private var current = 0

    var body: some View {
        ScrollViewReader { proxy in
            HStack {
                Image(systemName: "magnifyingglass")
                TextField("本文を検索", text: $query)
                    .autocorrectionDisabled()
                    .textInputAutocapitalization(.never)
                if !query.isEmpty {
                    Text(matches.isEmpty ? "0" : "\(current + 1)/\(matches.count)").font(.caption)
                    Button("前の行", systemImage: "chevron.up") { move(-1, proxy) }
                    Button("次の行", systemImage: "chevron.down") { move(1, proxy) }
                }
            }
            .labelStyle(.iconOnly)
            .padding(10)
            .background(AppTheme.surface)
            let highlight = text.utf8.count <= 200_000
            ScrollView(wrap ? .vertical : [.vertical, .horizontal]) {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(lines.indices, id: \.self) { i in
                        HStack(alignment: .top, spacing: 8) {
                            Text(String(i + 1))
                                .foregroundStyle(AppTheme.textMuted)
                                .frame(minWidth: 56, alignment: .trailing)
                                .background(AppTheme.surfaceElevated)
                            let line = String(lines[i])
                            let code = highlight ? highlightedCode(line) : nil
                            (code.map(Text.init) ?? Text(verbatim: line))
                                .fixedSize(horizontal: !wrap, vertical: true)
                                .textSelection(.enabled)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(lineBackground(i))
                        .id(i)
                    }
                }
                .font(.system(.callout, design: .monospaced))
            }
            .task {
                guard lines.isEmpty else { return }
                let split = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
                lines = truncated && split.last?.isEmpty == true ? Array(split.dropLast()) : split
            }
            .onChange(of: lines.count) {
                if let startLine, startLine > 0, startLine <= lines.count, query.isEmpty {
                    proxy.scrollTo(startLine - 1, anchor: .center)
                }
            }
            .task(id: query) {
                matches = []
                current = 0
                guard !query.isEmpty else { return }
                try? await Task.sleep(for: .milliseconds(180))
                guard !Task.isCancelled else { return }
                matches = lines.indices.filter { lines[$0].localizedCaseInsensitiveContains(query) }
                move(0, proxy)
            }
        }
    }

    private func lineBackground(_ index: Int) -> Color {
        if matches.indices.contains(current), matches[current] == index {
            return AppTheme.attention.opacity(0.25)
        }
        if let startLine, index + 1 >= startLine, index + 1 <= (endLine ?? startLine) {
            return AppTheme.running.opacity(0.18)
        }
        return .clear
    }

    private func move(_ step: Int, _ proxy: ScrollViewProxy) {
        guard !matches.isEmpty else { return }
        current = (current + step + matches.count) % matches.count
        proxy.scrollTo(matches[current], anchor: .topLeading)
    }
}

struct ScopedFileTarget: Identifiable {
    let id = UUID()
    let peerID: String
    let workspaceID: String
    let sessionID: String?
    let target: FileLinkTarget
}

private struct FileLinkOpenKey: EnvironmentKey {
    static let defaultValue: (@MainActor (ScopedFileTarget) -> Bool)? = nil
}

private extension EnvironmentValues {
    var openScopedFile: (@MainActor (ScopedFileTarget) -> Bool)? {
        get { self[FileLinkOpenKey.self] }
        set { self[FileLinkOpenKey.self] = newValue }
    }
}

extension View {
    func fileLinkPreviewSheet(store: PeerDirectoryStore) -> some View {
        modifier(FileLinkPreviewSheet(store: store))
    }

    func fileLinkScope(peerID: String, workspaceID: String, sessionID: String?, allowLocalFiles: Bool) -> some View {
        modifier(FileLinkScope(peerID: peerID, workspaceID: workspaceID, sessionID: sessionID,
                               allowLocalFiles: allowLocalFiles))
    }
}

private struct FileLinkScope: ViewModifier {
    let peerID: String
    let workspaceID: String
    let sessionID: String?
    let allowLocalFiles: Bool
    @Environment(\.openScopedFile) private var openFile

    func body(content: Content) -> some View {
        content.environment(\.openURL, OpenURLAction { url in
            if FileLinkParser.isAllowedExternalURL(url) { return .systemAction }
            guard allowLocalFiles, let target = FileLinkParser.decodeInternalURL(url),
                  openFile?(ScopedFileTarget(peerID: peerID, workspaceID: workspaceID, sessionID: sessionID,
                                             target: target)) == true else { return .discarded }
            return .handled
        })
    }
}

private struct FileLinkPreviewSheet: ViewModifier {
    let store: PeerDirectoryStore
    @State private var selected: ScopedFileTarget?

    func body(content: Content) -> some View {
        content
            .environment(\.openScopedFile, { request in
                guard store.canEdit, selected == nil else { return false }
                KeyboardDismiss.close()
                selected = request
                return true
            })
            .sheet(item: $selected) { request in
                if store.canEdit {
                    NavigationStack {
                        preview(request)
                            .toolbar {
                                ToolbarItem(placement: .cancellationAction) {
                                    Button("閉じる", systemImage: "xmark") { selected = nil }
                                }
                            }
                    }
                    .mediaLightboxHost(store: store)
                }
            }
            .onChange(of: store.canEdit) {
                if !store.canEdit { selected = nil }
            }
    }

    @ViewBuilder private func preview(_ request: ScopedFileTarget) -> some View {
        let target = request.target
        if target.isDirectoryHint {
            WorkspaceFilesView(store: store, peerID: request.peerID, workspaceID: request.workspaceID,
                               sessionID: request.sessionID, initialPath: target.rpcPath)
        } else {
            FileContentView(store: store, peerID: request.peerID, workspaceID: request.workspaceID,
                            path: target.rpcPath, sessionID: request.sessionID, displayPath: target.displayPath,
                            startLine: target.startLine, endLine: target.endLine)
        }
    }
}

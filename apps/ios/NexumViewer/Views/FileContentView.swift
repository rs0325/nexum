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
                    }
                }
        }
    }
}

private struct FileContentView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let path: String
    var sessionID: String? = nil
    @State private var preview: FilePreview?
    @State private var failure: String?
    @State private var wrap = true

    var body: some View {
        if store.canEdit {
            VStack(spacing: 0) {
                ScrollView(.horizontal) {
                    Text(verbatim: path.replacingOccurrences(of: "\\", with: "/")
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
                            CodeText(text: text, wrap: wrap)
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
            .navigationTitle((path.replacingOccurrences(of: "\\", with: "/") as NSString).lastPathComponent)
            .navigationBarTitleDisplayMode(.inline)
            .task {
                guard preview == nil else { return }
                failure = nil
                do {
                    preview = try await store.memberClient().filePreview(workspaceID: workspaceID, sessionID: sessionID,
                                                                         path: path, peerID: peerID)
                } catch { failure = FilePreview.errorMessage(error) }
            }
        }
    }

}

private struct CodeText: View {
    let text: String
    let wrap: Bool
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
                        .background(matches.indices.contains(current) && matches[current] == i
                                    ? AppTheme.attention.opacity(0.25) : Color.clear)
                    }
                }
                .font(.system(.callout, design: .monospaced))
            }
            .task {
                lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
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

    private func move(_ step: Int, _ proxy: ScrollViewProxy) {
        guard !matches.isEmpty else { return }
        current = (current + step + matches.count) % matches.count
        proxy.scrollTo(matches[current], anchor: .topLeading)
    }
}

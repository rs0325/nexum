import SwiftUI
import NexumViewerCore

struct SessionTimelineView: View {
    let directory: PeerDirectoryStore
    let peerID: String
    let pcName: String
    let session: ViewerSessionSummary
    @State private var timeline: SessionTimelineStore?
    @State private var settings = false
    @State private var following = true

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Label(pcName, systemImage: "desktopcomputer").lineLimit(1)
                Spacer()
                SessionStatusBadge(status: session.status)
            }
            .font(.subheadline)
            .padding(.horizontal)
            .padding(.vertical, 8)
            Divider()
            if directory.canEdit {
                let key = PeerSessionID(peerID: peerID, sessionID: session.sessionID)
                let pending = directory.pendingAttentions.filter { $0.session == key }
                if !pending.isEmpty {
                    ScrollView {
                        VStack(alignment: .leading) {
                            ForEach(pending) { item in
                                AttentionActionCard(store: directory, pending: item)
                                Divider()
                            }
                        }
                        .padding(.horizontal)
                    }
                    .frame(maxHeight: 220)
                    .background(.thinMaterial)
                }
            }
            if let timeline {
                if timeline.isLoading {
                    ProgressView("会話を読み込み中").frame(maxHeight: .infinity)
                } else if timeline.items.isEmpty, let error = timeline.error {
                    ContentUnavailableView {
                        Label("会話を読み込めませんでした", systemImage: "exclamationmark.triangle")
                    } description: {
                        Text(error)
                    } actions: {
                        retryButton(timeline)
                    }
                } else if timeline.isEmpty && !timeline.hasMore {
                    ContentUnavailableView("会話はまだありません", systemImage: "bubble.left")
                } else {
                    if let error = timeline.error {
                        HStack {
                            Text(error).font(.callout).foregroundStyle(.red)
                            Spacer()
                            retryButton(timeline).controlSize(.small)
                        }
                        .padding(.horizontal)
                        .padding(.vertical, 8)
                    }
                    messages(timeline)
                }
                if directory.canEdit {
                    if let pending = timeline.pendingPrompt {
                        Text(pending.isEmpty ? "添付を送信中…" : "送信中… " + pending).lineLimit(2).font(.caption).foregroundStyle(.secondary)
                    }
                    let driver = directory.catalog(peerID).drivers.first { $0.driverID == session.driverID }
                    SessionComposerView(store: directory, timeline: timeline, peerID: peerID, session: session,
                                        supportsSteer: driver?.capabilities.supportsMidTurnSteer == true)
                }
            }
        }
        .navigationTitle(session.title)
        .navigationBarTitleDisplayMode(.inline)
        .sheet(isPresented: $settings) {
            if directory.canEdit {
                SessionSettingsSheet(store: directory, peerID: peerID, session: session, options: SessionOptions(session))
            }
        }
        .toolbar {
            if directory.canEdit {
                Button("セッション設定", systemImage: "slider.horizontal.3") { settings = true }
            }
            if let timeline {
                if timeline.isResyncing {
                    ProgressView("再同期中")
                } else {
                    Button("会話を更新", systemImage: "arrow.clockwise") {
                        Task { await timeline.refresh() }
                    }
                    .disabled(!directory.connected || timeline.isLoading || timeline.isLoadingOlder)
                }
            }
        }
        .task {
            let store = directory.openTimeline(peerID: peerID, sessionID: session.sessionID)
            timeline = store
            if directory.connected { await store.refresh() }
        }
    }

    private func retryButton(_ timeline: SessionTimelineStore) -> some View {
        Button("再試行") {
            Task { await timeline.refresh() }
        }
        .buttonStyle(.bordered)
        .disabled(!directory.connected || timeline.isResyncing || timeline.isLoadingOlder)
    }

    private func messages(_ store: SessionTimelineStore) -> some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: 12) {
                    if store.hasMore {
                        Button(store.isLoadingOlder ? "読み込み中…" : "過去のメッセージを読み込む") {
                            following = false
                            let anchor = store.items.first?.id
                            Task {
                                await store.loadOlder()
                                if let anchor { proxy.scrollTo(anchor, anchor: .top) }
                            }
                        }
                        .disabled(!directory.connected || store.isLoadingOlder || store.isResyncing)
                    }
                    ForEach(store.items) { item in
                        TimelineMessageView(item: item)
                        if directory.canEdit, item.kind == .user || item.kind == .assistant {
                            let links = item.attachmentPaths + FilePreview.mediaPaths(in: item.text)
                            ForEach(Array(links.enumerated()), id: \.offset) { _, path in
                                NavigationLink {
                                    FileContentView(store: directory, peerID: peerID, workspaceID: session.workspaceID,
                                                    path: path, sessionID: session.sessionID)
                                } label: {
                                    Label((path.replacingOccurrences(of: "\\", with: "/") as NSString).lastPathComponent,
                                          systemImage: "doc.viewfinder")
                                }
                            }
                        }
                    }
                    Color.clear.frame(height: 1).id("bottom")
                }
                .padding()
                .onGeometryChange(for: CGFloat.self) { geometry in
                    geometry.frame(in: .scrollView).maxY - (geometry.bounds(of: .scrollView)?.height ?? 0)
                } action: { distance in
                    if distance < 32 && !store.isLoadingOlder { following = true }
                }
            }
            .defaultScrollAnchor(.bottom)
            .simultaneousGesture(DragGesture().onChanged { value in
                if value.translation.height > 8 { following = false }
            })
            .onChange(of: store.revision) {
                if following { proxy.scrollTo("bottom", anchor: .bottom) }
            }
            .overlay(alignment: .bottomTrailing) {
                if !following {
                    Button("最下部へ", systemImage: "arrow.down") {
                        following = true
                        proxy.scrollTo("bottom", anchor: .bottom)
                    }
                    .labelStyle(.iconOnly)
                    .buttonStyle(.borderedProminent)
                    .buttonBorderShape(.circle)
                    .padding()
                }
            }
        }
    }
}

private struct TimelineMessageView: View {
    let item: TimelineItem

    var body: some View {
        switch item.kind {
        case .user, .assistant:
            let user = item.kind == .user
            VStack(alignment: .leading, spacing: 8) {
                Text(user ? "あなた" : (item.streaming ? "応答中…" : "アシスタント"))
                    .font(.caption.bold()).foregroundStyle(.secondary)
                ForEach(Array(MarkdownBlock.split(item.text).enumerated()), id: \.offset) { _, block in
                    switch block {
                    case .prose(let text):
                        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
                        Text((try? AttributedString(markdown: text, options: options)) ?? AttributedString(text))
                    case .code(let text):
                        ScrollView(.horizontal) {
                            Text(verbatim: text).font(.system(.callout, design: .monospaced)).padding(10)
                        }
                        .background(.background, in: RoundedRectangle(cornerRadius: 8))
                    }
                }
            }
            .textSelection(.enabled)
            .padding(12)
            .background((user ? Color.accentColor : Color.secondary).opacity(0.12), in: RoundedRectangle(cornerRadius: 16))
            .padding(user ? .leading : .trailing, 28)
            .frame(maxWidth: .infinity, alignment: user ? .trailing : .leading)
        case .thought, .tool:
            DisclosureGroup(item.kind == .thought ? "思考ログ" : "ツール実行") {
                Text(verbatim: item.text).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
            }
            .font(.callout)
        case .notice, .error:
            Text(verbatim: item.text).font(.caption).foregroundStyle(item.kind == .error ? Color.red : Color.secondary)
        }
    }
}

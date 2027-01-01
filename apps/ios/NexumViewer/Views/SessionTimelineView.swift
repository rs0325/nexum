import SwiftUI
import NexumViewerCore

struct SessionTimelineView: View {
    let directory: PeerDirectoryStore
    let peerID: String
    let pcName: String
    let session: ViewerSessionSummary
    let visible: Bool
    let composing: FocusState<Bool>.Binding
    let openDrawer: () -> Void
    let openInspector: () -> Void
    let beginAttachment: () -> Void
    @State private var following = true
    private enum ScrollPosition: Equatable { case bottom, nearBottom, away }
    @State private var scrollPosition: ScrollPosition = .bottom

    private struct SyncTrigger: Equatable {
        let timeline: ObjectIdentifier
        let epoch: UInt64
        let connected: Bool
        let visible: Bool
    }

    var body: some View {
        let key = PeerSessionID(peerID: peerID, sessionID: session.sessionID)
        let timeline = directory.openTimeline(peerID: peerID, sessionID: session.sessionID)
        VStack(spacing: 0) {
            let pending = directory.pendingAttentions.filter { $0.session == key }
            TopBar(title: session.title, subtitle: pcName, openDrawer: openDrawer,
                   onTitleTap: directory.canEdit ? openInspector : nil) {
                SessionStatusBadge(status: session.status, blocking: pending.contains { SessionTone.blocksTurn($0.item) })
                if timeline.isResyncing {
                    ProgressView("再同期中")
                } else {
                    Button("会話を更新", systemImage: "arrow.clockwise") {
                        Task { await timeline.refresh() }
                    }
                    .disabled(!directory.connected || timeline.isLoading || timeline.isLoadingOlder)
                }
            }
            .layoutPriority(2)
            if timeline.isLoading {
                ProgressView("会話を読み込み中")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .contentShape(Rectangle())
                    .onTapGesture { dismissKeyboard() }
            } else if timeline.items.isEmpty, let error = timeline.error {
                ContentUnavailableView {
                    Label("会話を読み込めませんでした", systemImage: "exclamationmark.triangle")
                } description: {
                    Text(error)
                } actions: {
                    retryButton(timeline)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .contentShape(Rectangle())
                .onTapGesture { dismissKeyboard() }
            } else if timeline.isEmpty && !timeline.hasMore {
                ContentUnavailableView("会話はまだありません", systemImage: "bubble.left")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .contentShape(Rectangle())
                    .onTapGesture { dismissKeyboard() }
            } else {
                if let error = timeline.error {
                    HStack {
                        Text(error).font(.callout).foregroundStyle(.red)
                        Spacer()
                        retryButton(timeline).controlSize(.small)
                    }
                    .padding(.horizontal)
                    .padding(.vertical, 8)
                    .contentShape(Rectangle())
                    .onTapGesture { dismissKeyboard() }
                }
                messages(timeline)
                    .fileLinkScope(peerID: peerID, workspaceID: session.workspaceID, sessionID: session.sessionID,
                                   allowLocalFiles: directory.canEdit)
                    .frame(minHeight: 56, maxHeight: .infinity)
            }
            if directory.canEdit {
                if let pending = timeline.pendingPrompt {
                    Text(pending.isEmpty ? "添付を送信中…" : "送信中… " + pending).lineLimit(2).font(.caption).foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity)
                        .contentShape(Rectangle())
                        .onTapGesture { dismissKeyboard() }
                }
                let driver = directory.catalog(peerID).drivers.first { $0.driverID == session.driverID }
                SessionComposerView(store: directory, timeline: timeline, peerID: peerID, session: session,
                                    supportsSteer: driver?.capabilities.supportsMidTurnSteer == true,
                                    composing: composing, beginAttachment: beginAttachment)
                    .layoutPriority(1)
            }
        }
        .frame(maxHeight: .infinity, alignment: .top)
        .fileLinkPreviewSheet(store: directory)
        .task(id: SyncTrigger(timeline: ObjectIdentifier(timeline), epoch: directory.connectionEpoch,
                              connected: directory.connected, visible: visible)) {
            if visible, !Task.isCancelled { directory.setActiveSession(key) }
        }
    }

    private func dismissKeyboard() {
        if composing.wrappedValue { composing.wrappedValue = false }
        KeyboardDismiss.close()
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
                    ForEach(store.rows) { row in
                        let item = row.first
                        if item.isWork {
                            WorkProgressGroup(items: row.items)
                        } else if item.kind == .user || item.kind == .assistant {
                            MessageCard(item: item, store: directory, peerID: peerID, session: session)
                        } else {
                            Text(verbatim: item.text).font(.caption)
                                .foregroundStyle(item.kind == .error ? AppTheme.error : AppTheme.textMuted)
                        }
                    }
                    Color.clear.frame(height: 1).id("bottom")
                }
                .padding()
                .onGeometryChange(for: ScrollPosition.self) { geometry in
                    let distance = geometry.frame(in: .scrollView).maxY - (geometry.bounds(of: .scrollView)?.height ?? 0)
                    return distance < 32 ? .bottom : distance <= 240 ? .nearBottom : .away
                } action: { position in
                    scrollPosition = position
                    if position == .bottom && !store.isLoadingOlder && !following { following = true }
                }
            }
            .defaultScrollAnchor(.bottom)
            .scrollDismissesKeyboard(.interactively)
            .simultaneousGesture(TapGesture().onEnded {
                if composing.wrappedValue { dismissKeyboard() }
            })
            .simultaneousGesture(DragGesture().onChanged { value in
                if following && value.translation.height > 20 && scrollPosition != .bottom { following = false }
            })
            .onChange(of: store.revision) {
                if following { proxy.scrollTo("bottom", anchor: .bottom) }
            }
            .overlay(alignment: .bottomTrailing) {
                if !following && scrollPosition == .away {
                    Button("最下部へ", systemImage: "arrow.down") {
                        following = true
                        proxy.scrollTo("bottom", anchor: .bottom)
                    }
                    .labelStyle(.iconOnly)
                    .buttonStyle(.borderedProminent)
                    .tint(AppTheme.accent)
                    .foregroundStyle(AppTheme.textInverse)
                    .buttonBorderShape(.circle)
                    .padding()
                }
            }
        }
    }
}

private struct WorkProgressGroup: View {
    let items: ArraySlice<TimelineItem>
    @State private var expanded: Bool

    init(items: ArraySlice<TimelineItem>) {
        self.items = items
        _expanded = State(initialValue: items.contains(where: \.streaming))
    }

    var body: some View {
        let running = items.contains(where: \.streaming)
        DisclosureGroup(isExpanded: $expanded) {
            ForEach(items) { item in
                if let tool = item.tool {
                    DisclosureGroup {
                        Text(verbatim: tool.arguments).textSelection(.enabled)
                        if !tool.output.isEmpty { Text(verbatim: tool.output).textSelection(.enabled) }
                    } label: {
                        VStack(alignment: .leading) {
                            HStack {
                                Text(item.text).bold()
                                switch tool.status {
                                case .running: Text("実行中").foregroundStyle(AppTheme.running)
                                case .completed: Text("完了").foregroundStyle(AppTheme.done)
                                case .error: Text("エラー").foregroundStyle(AppTheme.error)
                                }
                            }
                            Text(verbatim: tool.summary).lineLimit(1).foregroundStyle(AppTheme.textMuted)
                        }
                    }
                } else if item.kind == .thought {
                    DisclosureGroup {
                        Text(verbatim: item.text).textSelection(.enabled)
                    } label: {
                        VStack(alignment: .leading) {
                            Text("思考プロセス").bold()
                            Text(verbatim: item.text.prefix(512).split(whereSeparator: \.isWhitespace).joined(separator: " "))
                                .lineLimit(1).foregroundStyle(AppTheme.textMuted)
                        }
                    }
                } else {
                    Text(verbatim: item.text).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                }
            }
        } label: {
            Label(running ? "作業中（\(items.count)件）" : "作業経過（\(items.count)件）",
                  systemImage: running ? "ellipsis.circle" : "list.bullet")
        }
        .font(.callout)
        .onChange(of: running) {
            if !running { expanded = false }
        }
    }
}

private struct MessageCard: View {
    let item: TimelineItem
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary
    @State private var collapsed = false

    var body: some View {
        let user = item.kind == .user
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Button { collapsed.toggle() } label: {
                    Label(user ? "あなた" : (item.streaming ? "応答中…" : "アシスタント"),
                          systemImage: collapsed ? "chevron.right" : "chevron.down")
                }
                Spacer()
                if !item.text.isEmpty {
                    Button("本文をコピー", systemImage: "doc.on.doc") {
                        UIPasteboard.general.string = item.text
                    }.labelStyle(.iconOnly)
                }
            }
            .font(.subheadline.bold())
            .foregroundStyle(AppTheme.textMuted)
            if !collapsed {
                RichMessageBlockView(item: item, store: store, peerID: peerID, session: session)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(user ? AppTheme.userCardBg : AppTheme.surface, in: RoundedRectangle(cornerRadius: 12))
        .overlay { RoundedRectangle(cornerRadius: 12).stroke(user ? AppTheme.userCardBorder : AppTheme.border) }
    }
}

import SwiftUI
import NexumViewerCore

struct DirectoryView: View {
    let store: PeerDirectoryStore
    @Environment(\.horizontalSizeClass) private var size
    @State private var selectedPC: String?
    @State private var showingGroup = false

    var body: some View {
        if size == .regular {
            NavigationSplitView {
                computers(selection: $selectedPC)
            } detail: {
                if let selectedPC {
                    NavigationStack { workspaces(selectedPC) }.id(selectedPC)
                } else {
                    ContentUnavailableView("PC を選択してください", systemImage: "desktopcomputer")
                }
            }
        } else {
            NavigationStack {
                computers(selection: nil)
                    .navigationDestination(for: String.self) { id in workspaces(id) }
            }
        }
    }

    private func computers(selection: Binding<String?>?) -> some View {
        List(selection: selection) {
            ForEach(store.members, id: \.peerID) { pc in
                NavigationLink(value: pc.peerID) {
                    VStack(alignment: .leading, spacing: 6) {
                        Label(pc.displayName, systemImage: "desktopcomputer")
                            .font(.headline)
                        let online = pc.status == "online"
                        Badge(text: online ? "オンライン" : "オフライン", color: online ? .green : .secondary)
                    }
                }
            }
        }
        .overlay {
            if store.members.isEmpty {
                ContentUnavailableView("PC がありません", systemImage: "desktopcomputer")
            }
        }
        .navigationTitle("PC 一覧")
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button("グループ情報", systemImage: "person.2.circle") { showingGroup = true }
            }
        }
        .sheet(isPresented: $showingGroup) { GroupStatusSheet(store: store) }
        .directoryRefresh(store)
    }

    private func workspaces(_ id: String) -> some View {
        let list = store.workspaces[id] ?? []
        return List(list, id: \.workspaceID) { workspace in
            NavigationLink {
                SessionList(store: store, peerID: id, space: workspace)
            } label: {
                Label(workspace.name, systemImage: "folder")
            }
        }
        .overlay {
            if list.isEmpty {
                ContentUnavailableView("ワークスペースがありません", systemImage: "folder")
            }
        }
        .navigationTitle(store.members.first { $0.peerID == id }?.displayName ?? "ワークスペース")
        .directoryRefresh(store)
        .modifier(CreateSessionLink(store: store, peerID: id, workspace: "__scratch__"))
    }
}

private struct CreateSessionLink: ViewModifier {
    let store: PeerDirectoryStore
    let peerID: String
    let workspace: String
    @State private var creating = false
    @State private var created: String?

    func body(content: Content) -> some View {
        content
            .toolbar {
                if store.canEdit {
                    Button("新規セッション", systemImage: "plus") { creating = true }
                        .disabled(!store.connected)
                }
            }
            .sheet(isPresented: $creating) {
                if store.canEdit {
                    SessionCreateSheet(store: store, peerID: peerID, created: { created = $0 }, workspace: workspace)
                }
            }
            .navigationDestination(item: $created) { id in
                SessionDetail(store: store, peerID: peerID, sessionID: id)
            }
    }
}

private struct SessionList: View {
    let store: PeerDirectoryStore
    let peerID: String
    let space: ViewerWorkspaceSummary
    @State private var completed = false
    @State private var deleting: ViewerSessionSummary?
    @State private var failure: String?

    var body: some View {
        let items = (store.sessions[peerID] ?? []).filter {
            $0.workspaceID == space.workspaceID && (!store.canEdit || ($0.completedAtMs != nil) == completed)
        }
        List {
            if store.canEdit {
                if space.isScratch != true {
                    NavigationLink {
                        WorkspaceFilesView(store: store, peerID: peerID, workspaceID: space.workspaceID)
                    } label: { Label("ファイル", systemImage: "folder") }
                    if space.isGitRepo {
                        NavigationLink {
                            WorktreeDiffView(store: store, peerID: peerID, workspaceID: space.workspaceID)
                        } label: { Label("Worktree と差分", systemImage: "arrow.triangle.branch") }
                    }
                }
                Picker("状態", selection: $completed) {
                    Text("進行中").tag(false)
                    Text("完了").tag(true)
                }
                .pickerStyle(.segmented)
            }
            if let failure { Text(failure).foregroundStyle(.red) }
            if items.isEmpty {
                ContentUnavailableView("セッションがありません", systemImage: "bubble.left.and.bubble.right")
            }
            ForEach(items, id: \.sessionID) { item in
                NavigationLink {
                    SessionDetail(store: store, peerID: peerID, sessionID: item.sessionID)
                } label: {
                    SessionSummary(item: item)
                }
                .swipeActions(allowsFullSwipe: false) {
                    if store.canEdit {
                        Button("削除", role: .destructive) { deleting = item }
                        Button(completed ? "進行中に戻す" : "完了") {
                            Task {
                                failure = nil
                                do { try await store.toggleCompleted(item, peerID: peerID) }
                                catch { failure = sessionErrorMessage(error) }
                            }
                        }
                        .tint(.blue)
                    }
                }
            }
        }
        .confirmationDialog("「\(deleting?.title ?? "")」を削除しますか？",
                            isPresented: Binding(get: { deleting != nil && store.canEdit },
                                                 set: { if !$0 { deleting = nil } }),
                            titleVisibility: .visible, presenting: deleting) { item in
            Button("削除", role: .destructive) {
                Task {
                    failure = nil
                    do { try await store.delete(item, peerID: peerID) }
                    catch { failure = sessionErrorMessage(error) }
                }
            }
        }
        .navigationTitle(space.name)
        .directoryRefresh(store)
        .modifier(CreateSessionLink(store: store, peerID: peerID,
                                    workspace: space.isScratch == true ? "__scratch__" : space.workspaceID))
    }
}

private extension View {
    @MainActor
    func directoryRefresh(_ store: PeerDirectoryStore) -> some View {
        refreshable { await store.refresh() }
    }
}

private struct Badge: View {
    let text: String
    let color: Color

    var body: some View {
        Text(text)
            .font(.caption.bold())
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .foregroundStyle(color)
            .background(color.opacity(0.12), in: Capsule())
    }
}

struct SessionStatusBadge: View {
    let status: String

    private var color: Color {
        switch status.lowercased() {
        case "running": .green
        case "waiting": .orange
        case "error": .red
        case "idle": .blue
        default: .secondary
        }
    }

    var body: some View {
        Badge(text: status.capitalized, color: color)
    }
}

private struct SessionSummary: View {
    let item: ViewerSessionSummary

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(item.title).font(.headline)
            Text(item.modelOverride ?? "既定モデル（\(item.driverID)）")
                .font(.subheadline).foregroundStyle(.secondary)
            HStack {
                SessionStatusBadge(status: item.status)
                Spacer()
                Text(Date(timeIntervalSince1970: Double(item.updatedAtMs) / 1000),
                     format: .dateTime.year().month().day().hour().minute())
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 4)
    }
}

private struct SessionDetail: View {
    let store: PeerDirectoryStore
    let peerID: String
    let sessionID: String

    var body: some View {
        if let item = store.sessions[peerID]?.first(where: { $0.sessionID == sessionID }),
           let pc = store.members.first(where: { $0.peerID == peerID }) {
            SessionTimelineView(directory: store, peerID: peerID, pcName: pc.displayName, session: item)
                .id(item.sessionID)
        } else {
            ContentUnavailableView("セッションを表示できません", systemImage: "bubble.left")
        }
    }
}

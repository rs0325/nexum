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
                sessions(id, workspace.workspaceID)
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
    }

    private func sessions(_ id: String, _ workspaceID: String) -> some View {
        let items = store.sessions[id]?.filter { $0.workspaceID == workspaceID } ?? []
        return List(items, id: \.sessionID) { item in
            NavigationLink {
                SessionDetail(store: store, peerID: id, sessionID: item.sessionID)
            } label: {
                SessionSummary(item: item)
            }
        }
        .overlay {
            if items.isEmpty {
                ContentUnavailableView("セッションがありません", systemImage: "bubble.left.and.bubble.right")
            }
        }
        .navigationTitle(store.workspaces[id]?.first { $0.workspaceID == workspaceID }?.name ?? "セッション")
        .directoryRefresh(store)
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

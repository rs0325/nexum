import SwiftUI
import NexumViewerCore

struct SidebarDrawerView: View {
    let store: PeerDirectoryStore
    @Binding var theme: String
    let active: PeerSessionID?
    let select: (PeerSessionID) -> Void
    let showInbox: () -> Void
    let close: () -> Void

    @State private var filter = ""
    @State private var fullText = false
    @State private var completed = false
    @State private var group = false
    @State private var sheet: WorkspaceSheet?
    @State private var deleting: (peer: String, item: ViewerSessionSummary)?
    @State private var failure: String?
    @State private var creating = false

    private struct WorkspaceSheet: Identifiable {
        enum Action { case create, files, diff }
        let id = UUID()
        let action: Action
        let peer: String
        let workspace: String
    }

    private var defaultPC: String? {
        store.onlinePCs.first { $0.peerID == active?.peerID }?.peerID ?? store.onlinePCs.first?.peerID
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("ワークスペース").font(.headline)
                Spacer()
                Button("閉じる", systemImage: "xmark", action: close).labelStyle(.iconOnly)
            }
            .padding(.horizontal)
            .frame(height: 40)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    if store.canEdit {
                        controls
                        if let failure { Text(failure).foregroundStyle(AppTheme.error) }
                    }
                    if store.canEdit && fullText {
                        FullTextSearch(select: select, store: store)
                    } else {
                        tree
                    }
                }
                .padding(12)
            }
            .refreshable { await store.refresh() }
            .scrollDismissesKeyboard(.interactively)
            footer
        }
        .font(.subheadline)
        .foregroundStyle(AppTheme.text)
        .background(AppTheme.surface)
        .sheet(isPresented: $group) { GroupStatusSheet(store: store) }
        .sheet(item: $sheet) { target in
            if store.canEdit {
                if target.action == .create {
                    SessionCreateSheet(store: store, peerID: target.peer, created: select, workspace: target.workspace)
                } else {
                    NavigationStack {
                        Group {
                            if target.action == .files {
                                WorkspaceFilesView(store: store, peerID: target.peer, workspaceID: target.workspace)
                            } else {
                                WorktreeDiffView(store: store, peerID: target.peer, workspaceID: target.workspace)
                            }
                        }
                        .toolbar { Button("閉じる") { sheet = nil } }
                    }
                }
            }
        }
        .confirmationDialog("「\(deleting?.item.title ?? "")」を削除しますか？",
                            isPresented: Binding(get: { deleting != nil && store.canEdit },
                                                 set: { if !$0 { deleting = nil } }),
                            titleVisibility: .visible, presenting: deleting) { target in
            Button("削除", role: .destructive) {
                Task {
                    failure = nil
                    do { try await store.delete(target.item, peerID: target.peer) }
                    catch { failure = sessionErrorMessage(error) }
                }
            }
        }
    }

    @ViewBuilder private var controls: some View {
        Picker("検索方法", selection: $fullText) {
            Text("絞り込み").tag(false)
            Text("全文検索").tag(true)
        }
        .pickerStyle(.segmented)
        if !fullText {
            HStack {
                Image(systemName: "magnifyingglass").foregroundStyle(AppTheme.textMuted)
                TextField("PC・ワークスペース・会話", text: $filter)
                if !filter.isEmpty {
                    Button("クリア", systemImage: "xmark.circle.fill") { filter = "" }.labelStyle(.iconOnly)
                }
            }
            .padding(10)
            .background(AppTheme.surfaceElevated, in: RoundedRectangle(cornerRadius: 8))
        }
        Button(action: showInbox) {
            HStack {
                Label("Inbox", systemImage: "tray")
                Spacer()
                let count = store.pendingAttentions.count
                if count > 0 {
                    Text("\(count)").font(.caption.bold()).padding(.horizontal, 8)
                        .foregroundStyle(.black).background(AppTheme.attention, in: Capsule())
                }
            }
            .padding(.vertical, 5)
            .contentShape(Rectangle())
        }
        if !fullText {
            HStack {
                Button("新規作成", systemImage: "plus") {
                    if let peer = defaultPC {
                        sheet = WorkspaceSheet(action: .create, peer: peer, workspace: "__scratch__")
                    }
                }
                Spacer()
                if creating {
                    ProgressView()
                } else {
                    Button("Scratch", systemImage: "square.and.pencil") { Task { await scratch() } }
                }
            }
            .buttonStyle(.bordered)
            .disabled(defaultPC == nil || creating)
            Picker("状態", selection: $completed) {
                Text("進行中").tag(false)
                Text("完了").tag(true)
            }
            .pickerStyle(.segmented)
        }
    }

    private func scratch() async {
        guard !creating, let peer = defaultPC else { return }
        failure = nil
        guard let driver = store.catalog(peer).drivers.first else {
            failure = "利用可能なドライバーがありません"
            return
        }
        creating = true
        defer { creating = false }
        var params = SessionCreateParams(driverID: driver.driverID)
        params.workspaceID = "__scratch__"
        do {
            let item = try await store.create(params, peerID: peer)
            select(PeerSessionID(peerID: peer, sessionID: item.sessionID))
        } catch { failure = sessionErrorMessage(error) }
    }

    @ViewBuilder private var tree: some View {
        let blocking = Set(store.pendingAttentions.filter { SessionTone.blocksTurn($0.item) }.map(\.session))
        if store.members.isEmpty { Text("PC がありません").foregroundStyle(AppTheme.textMuted) }
        ForEach(store.members, id: \.peerID) { pc in
            let peer = pc.peerID
            let online = store.connected && pc.status == "online"
            let all = filter.isEmpty || pc.displayName.localizedCaseInsensitiveContains(filter)
            let sessions = (store.sessions[peer] ?? []).filter { !store.canEdit || ($0.completedAtMs != nil) == completed }
            let groups = Dictionary(grouping: sessions, by: \.workspaceID)
            let spaces = (store.workspaces[peer] ?? []).filter { space in
                all || space.drawerName.localizedCaseInsensitiveContains(filter) ||
                    groups[space.workspaceID]?.contains { $0.title.localizedCaseInsensitiveContains(filter) } == true
            }
            if all || !spaces.isEmpty {
                HStack {
                    Label(pc.displayName, systemImage: "desktopcomputer").font(.caption.bold())
                    Spacer()
                    Circle().fill(online ? AppTheme.done : AppTheme.textMuted).frame(width: 7, height: 7)
                        .accessibilityLabel(online ? "オンライン" : "オフライン")
                }
                .foregroundStyle(AppTheme.textMuted)
                .padding(.top, 6)
                if spaces.isEmpty { Text("ワークスペースがありません").font(.caption) }
                ForEach(spaces, id: \.workspaceID) { space in
                    workspace(space, peer: peer, online: online)
                    let showAll = all || space.drawerName.localizedCaseInsensitiveContains(filter)
                    ForEach(groups[space.workspaceID] ?? [], id: \.sessionID) { item in
                        if showAll || item.title.localizedCaseInsensitiveContains(filter) {
                            let key = PeerSessionID(peerID: peer, sessionID: item.sessionID)
                            row(item, key: key, blocking: blocking.contains(key))
                        }
                    }
                }
            }
        }
    }

    private func workspace(_ space: ViewerWorkspaceSummary, peer: String, online: Bool) -> some View {
        let id = space.workspaceID
        return HStack {
            Text(AppTheme.monogram(space.drawerName)).font(.caption2.bold()).foregroundStyle(.white)
                .frame(width: 26, height: 26)
                .background(space.isScratch == true ? AppTheme.textMuted : AppTheme.workspaceColor(id),
                            in: RoundedRectangle(cornerRadius: 6))
            Text(space.drawerName).fontWeight(.semibold).lineLimit(1)
            Spacer()
            if store.canEdit {
                Button("新規セッション", systemImage: "plus") {
                    sheet = WorkspaceSheet(action: .create, peer: peer, workspace: space.isScratch == true ? "__scratch__" : id)
                }
                .disabled(!online)
                .labelStyle(.iconOnly)
                .frame(width: 32, height: 32)
                if space.isScratch != true || space.isGitRepo {
                    Menu {
                        if space.isScratch != true {
                            Button("ファイル", systemImage: "folder") {
                                sheet = WorkspaceSheet(action: .files, peer: peer, workspace: id)
                            }
                        }
                        if space.isGitRepo {
                            Button("Worktree と差分", systemImage: "arrow.triangle.branch") {
                                sheet = WorkspaceSheet(action: .diff, peer: peer, workspace: id)
                            }
                        }
                    } label: {
                        Image(systemName: "ellipsis").frame(width: 32, height: 32).contentShape(Rectangle())
                    }
                    .accessibilityLabel("ワークスペースの操作")
                    .disabled(!online)
                }
            }
        }
    }

    private func row(_ item: ViewerSessionSummary, key: PeerSessionID, blocking: Bool) -> some View {
        Button { select(key) } label: {
            VStack(alignment: .leading, spacing: 4) {
                Text(item.title).lineLimit(1)
                HStack {
                    SessionStatusBadge(status: item.status, blocking: blocking)
                    Spacer()
                    Text(Date(timeIntervalSince1970: Double(item.updatedAtMs) / 1000), style: .relative)
                        .font(.caption2).foregroundStyle(AppTheme.textMuted)
                }
            }
            .padding(8)
            .background(active == key ? AppTheme.surfaceSelected : Color.clear, in: RoundedRectangle(cornerRadius: 8))
            .contentShape(Rectangle())
        }
        .padding(.leading, 20)
        .contextMenu {
            if store.canEdit {
                Button(completed ? "進行中に戻す" : "完了") {
                    Task {
                        failure = nil
                        do { try await store.toggleCompleted(item, peerID: key.peerID) }
                        catch { failure = sessionErrorMessage(error) }
                    }
                }
                Button("削除", role: .destructive) { deleting = (key.peerID, item) }
            }
        }
    }

    private var footer: some View {
        HStack {
            Button { group = true } label: {
                HStack {
                    Circle().fill(store.connected ? AppTheme.done : AppTheme.attention).frame(width: 8, height: 8)
                    Text(store.statusText).font(.caption)
                }
                .padding(10)
                .background(AppTheme.accentSoft, in: Capsule())
            }
            Spacer()
            Button(theme == "dark" ? "ライトに切替" : "ダークに切替",
                   systemImage: theme == "dark" ? "sun.max" : "moon") {
                theme = theme == "dark" ? "light" : "dark"
            }
            .labelStyle(.iconOnly)
            .frame(width: 40, height: 40)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .background(AppTheme.surfaceElevated)
    }
}

private extension ViewerWorkspaceSummary {
    var drawerName: String { isScratch == true ? "Scratch" : name }
}

private struct FullTextSearch: View {
    let select: (PeerSessionID) -> Void
    let store: PeerDirectoryStore
    @State private var peerID: String?
    @State private var workspaceID: PeerWorkspaceID?
    @State private var query = ""
    @State private var hits: [PeerSearchHit] = []
    @State private var message: String?
    @State private var searching = false

    var body: some View {
        let workspaces = store.searchWorkspaces(peerID: peerID)
        VStack(alignment: .leading, spacing: 12) {
            Section {
                Picker("対象 PC", selection: $peerID) {
                    Text("すべてのオンライン PC").tag(String?.none)
                    ForEach(store.onlinePCs, id: \.peerID) { pc in
                        Text(pc.displayName).tag(Optional(pc.peerID))
                    }
                }
                Picker("ワークスペース", selection: $workspaceID) {
                    Text("すべて").tag(PeerWorkspaceID?.none)
                    ForEach(workspaces.sorted(by: { $0.value < $1.value }), id: \.key) { id, label in
                        Text(label).tag(Optional(id))
                    }
                }
                TextField("会話を検索", text: $query)
                    .textFieldStyle(.roundedBorder)
                    .submitLabel(.search)
                    .onSubmit(search)
                Button("検索", action: search).disabled(!ready)
            }
            .disabled(searching)
            if searching { ProgressView("検索中") }
            if let message { Text(message).foregroundStyle(AppTheme.textMuted) }
            ForEach(hits) { result in
                Button { select(result.session) } label: {
                    VStack(alignment: .leading, spacing: 5) {
                        Text(store.pcName(result.session.peerID)).font(.caption).foregroundStyle(AppTheme.textMuted)
                        Text(result.hit.sessionTitle).font(.headline)
                        Text(result.hit.snippet).lineLimit(4)
                    }
                }
            }
        }
        .onChange(of: peerID) { workspaceID = nil; clear() }
        .onChange(of: workspaceID) { clear() }
        .onChange(of: query) { clear() }
        .onChange(of: store.onlinePCs.map(\.peerID)) { _, ids in
            if let peerID, !ids.contains(peerID) { self.peerID = nil }
        }
        .onChange(of: workspaces) {
            if let workspaceID, workspaces[workspaceID] == nil { self.workspaceID = nil }
        }
    }

    private var ready: Bool {
        !searching && !store.onlinePCs.isEmpty && !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func clear() {
        hits = []
        message = nil
    }

    private func search() {
        guard store.canEdit, ready else { return }
        clear()
        searching = true
        Task { [peerID, workspaceID] in
            defer { searching = false }
            do {
                let result = try await store.search(query: query.trimmingCharacters(in: .whitespacesAndNewlines),
                                                    peerID: peerID, workspaceID: workspaceID)
                guard peerID == self.peerID, workspaceID == self.workspaceID else { return }
                hits = result.hits
                if !result.failures.isEmpty {
                    message = "検索できなかった PC：" + result.failures.joined(separator: "、")
                } else if hits.isEmpty {
                    message = "一致する会話はありません"
                }
            } catch { message = "検索できませんでした。接続を確認してください。" }
        }
    }
}

import SwiftUI
import NexumViewerCore

struct SessionSearchView: View {
    let store: PeerDirectoryStore
    @State private var peerID: String?
    @State private var workspaceID: String?
    @State private var query = ""
    @State private var hits: [PeerSearchHit] = []
    @State private var message: String?
    @State private var searching = false

    var body: some View {
        NavigationStack {
            List {
                Section {
                    Picker("対象 PC", selection: $peerID) {
                        Text("すべてのオンライン PC").tag(String?.none)
                        ForEach(store.onlinePCs, id: \.peerID) { pc in
                            Text(pc.displayName).tag(Optional(pc.peerID))
                        }
                    }
                    Picker("ワークスペース", selection: $workspaceID) {
                        Text("すべて").tag(String?.none)
                        ForEach(workspaces.sorted(by: { $0.key < $1.key }), id: \.key) { id, label in
                            Text(label).tag(Optional(id))
                        }
                    }
                    TextField("会話を検索", text: $query)
                        .submitLabel(.search)
                        .onSubmit(search)
                    Button("検索", action: search).disabled(!ready)
                }
                .disabled(searching)
                if searching { ProgressView("検索中") }
                if let message { Text(message).foregroundStyle(.secondary) }
                ForEach(hits) { result in
                    NavigationLink(value: result.session) {
                        VStack(alignment: .leading, spacing: 5) {
                            Text(store.pcName(result.session.peerID)).font(.caption).foregroundStyle(.secondary)
                            Text(result.hit.sessionTitle).font(.headline)
                            Text(result.hit.snippet).lineLimit(4)
                        }
                    }
                }
            }
            .navigationTitle("会話検索")
            .navigationDestination(for: PeerSessionID.self) { SessionDestination(store: store, id: $0) }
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
    }

    private var workspaces: [String: String] {
        var labels: [String: String] = [:]
        for pc in store.onlinePCs where peerID == nil || peerID == pc.peerID {
            for workspace in store.workspaces[pc.peerID] ?? [] {
                labels[workspace.workspaceID] = peerID == nil ? pc.displayName + " ・ " + workspace.name : workspace.name
            }
        }
        return labels
    }

    private var ready: Bool {
        !searching && !store.onlinePCs.isEmpty && !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func clear() {
        hits = []
        message = nil
    }

    private func search() {
        guard ready else { return }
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

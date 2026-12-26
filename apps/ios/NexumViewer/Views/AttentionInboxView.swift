import SwiftUI
import NexumViewerCore

struct AttentionInboxView: View {
    let store: PeerDirectoryStore

    let select: (PeerSessionID) -> Void

    @Binding var history: Bool
    @State private var workspace: PeerWorkspaceID?

    var body: some View {
        if store.canEdit {
            let spaces = store.searchWorkspaces(peerID: nil)
            let items = store.inboxItems(includeHistory: history, workspace: workspace)
            VStack(spacing: 8) {
                VStack(spacing: 8) {
                    Picker("対応状況", selection: $history) {
                        Text("未対応").tag(false)
                        Text("すべて").tag(true)
                    }
                    .pickerStyle(.segmented)
                    .padding(.horizontal)
                    Picker("ワークスペース", selection: $workspace) {
                        Text("全ワークスペース").tag(PeerWorkspaceID?.none)
                        ForEach(spaces.sorted(by: { $0.value < $1.value }), id: \.key) { id, label in
                            Text(label).tag(Optional(id))
                        }
                    }
                }
                .contentShape(Rectangle())
                .onTapGesture { KeyboardDismiss.close() }
                ScrollView {
                    LazyVStack(spacing: 12) {
                        ForEach(items) { pending in
                            VStack(alignment: .leading, spacing: 12) {
                                Button { select(pending.session) } label: {
                                    let peer = pending.session.peerID
                                    let title = store.sessions[peer]?.first { $0.sessionID == pending.session.sessionID }?.title
                                    Label(store.pcName(peer) + " ・ " + (title ?? "会話を開く"), systemImage: "bubble.left")
                                        .font(.subheadline).foregroundStyle(AppTheme.running)
                                }
                                .buttonStyle(.plain)
                                AttentionActionCard(store: store, pending: pending)
                            }
                            .padding(14)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(AppTheme.surface, in: RoundedRectangle(cornerRadius: 12))
                            .overlay { RoundedRectangle(cornerRadius: 12).stroke(AppTheme.border) }
                            .contentShape(Rectangle())
                            .onTapGesture { KeyboardDismiss.close() }
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .contentShape(Rectangle())
                .onTapGesture { KeyboardDismiss.close() }
                .scrollDismissesKeyboard(.interactively)
                .refreshable { await store.refreshAttentions(includeHistory: history) }
                .overlay {
                    if items.isEmpty {
                        ContentUnavailableView(history ? "項目はありません" : "未対応の項目はありません", systemImage: "tray")
                            .allowsHitTesting(false)
                    }
                }
            }
            .onChange(of: history, initial: true) { store.inboxHistoryVisible = history }
            .onDisappear { store.inboxHistoryVisible = false }
            .task(id: history) { if history { await store.refreshAttentions(includeHistory: true) } }
            .onChange(of: spaces) {
                if let workspace, spaces[workspace] == nil { self.workspace = nil }
            }
        }
    }
}

extension PeerDirectoryStore {
    func pcName(_ id: String) -> String {
        members.first { $0.peerID == id }?.displayName ?? id
    }
}

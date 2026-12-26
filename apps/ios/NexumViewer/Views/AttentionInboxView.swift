import SwiftUI
import NexumViewerCore

struct AttentionInboxView: View {
    let store: PeerDirectoryStore

    let select: (PeerSessionID) -> Void

    var body: some View {
        Group {
            let items = store.pendingAttentions
            List(items) { pending in
                VStack(alignment: .leading, spacing: 12) {
                    Button { select(pending.session) } label: {
                        let peer = pending.session.peerID
                        let title = store.sessions[peer]?.first { $0.sessionID == pending.session.sessionID }?.title
                        Label(store.pcName(peer) + " ・ " + (title ?? "会話を開く"), systemImage: "bubble.left")
                            .font(.subheadline)
                    }
                    .buttonStyle(.plain)
                    AttentionActionCard(store: store, pending: pending)
                }
                .padding(.vertical, 6)
                .listRowBackground(AppTheme.surface)
            }
            .overlay {
                if items.isEmpty {
                    ContentUnavailableView("未対応の項目はありません", systemImage: "tray")
                        .allowsHitTesting(false)
                }
            }
            .listStyle(.plain)
            .scrollContentBackground(.hidden)
            .refreshable { await store.refreshAttentions() }
        }
    }
}

extension PeerDirectoryStore {
    func pcName(_ id: String) -> String {
        members.first { $0.peerID == id }?.displayName ?? id
    }
}

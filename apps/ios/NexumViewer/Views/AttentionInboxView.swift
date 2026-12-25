import SwiftUI
import NexumViewerCore

struct AttentionInboxView: View {
    let store: PeerDirectoryStore

    var body: some View {
        NavigationStack {
            let items = store.pendingAttentions
            List(items) { pending in
                VStack(alignment: .leading, spacing: 12) {
                    NavigationLink(value: pending.session) {
                        let peer = pending.session.peerID
                        let title = store.sessions[peer]?.first { $0.sessionID == pending.session.sessionID }?.title
                        Label(store.pcName(peer) + " ・ " + (title ?? "会話を開く"), systemImage: "bubble.left")
                            .font(.subheadline)
                    }
                    .buttonStyle(.plain)
                    AttentionActionCard(store: store, pending: pending)
                }
                .padding(.vertical, 6)
            }
            .overlay {
                if items.isEmpty {
                    ContentUnavailableView("未対応の項目はありません", systemImage: "tray")
                        .allowsHitTesting(false)
                }
            }
            .navigationTitle("Inbox")
            .navigationDestination(for: PeerSessionID.self) { SessionDestination(store: store, id: $0) }
            .refreshable { await store.refreshAttentions() }
        }
    }
}

extension PeerDirectoryStore {
    func pcName(_ id: String) -> String {
        members.first { $0.peerID == id }?.displayName ?? id
    }
}

struct SessionDestination: View {
    let store: PeerDirectoryStore
    let id: PeerSessionID
    @State private var refreshed = false

    var body: some View {
        if let session = store.sessions[id.peerID]?.first(where: { $0.sessionID == id.sessionID }) {
            SessionTimelineView(directory: store, peerID: id.peerID, pcName: store.pcName(id.peerID), session: session)
        } else if refreshed {
            ContentUnavailableView("セッションを取得できませんでした", systemImage: "bubble.left")
        } else {
            ProgressView().task {
                await store.refresh(peerID: id.peerID)
                refreshed = true
            }
        }
    }
}

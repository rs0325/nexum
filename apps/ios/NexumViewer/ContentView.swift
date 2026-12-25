import SwiftUI
import NexumViewerCore

struct ContentView: View {
    let store: PeerDirectoryStore
    @Environment(\.scenePhase) private var phase
    @State private var backgrounded = false

    var body: some View {
        VStack(spacing: 0) {
            if store.status == .revoked || (store.joined && (!store.connected || store.message != nil)) {
                ConnectionStatusBanner(store: store)
                Divider()
            }
            if store.joined {
                if store.canEdit {
                    TabView {
                        DirectoryView(store: store)
                            .tabItem { Label("PC / セッション", systemImage: "desktopcomputer") }
                        AttentionInboxView(store: store)
                            .tabItem { Label("Inbox", systemImage: "tray") }
                            .badge(store.pendingAttentions.count)
                        SessionSearchView(store: store)
                            .tabItem { Label("検索", systemImage: "magnifyingglass") }
                    }
                } else {
                    DirectoryView(store: store)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else {
                JoinGroupView(store: store)
            }
        }
        .onChange(of: phase) { _, value in
            if value == .background { backgrounded = store.joined }
            if value == .active && backgrounded {
                backgrounded = false
                Task { await store.reconnect() }
            }
        }
    }
}

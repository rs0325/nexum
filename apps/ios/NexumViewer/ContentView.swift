import SwiftUI
import NexumViewerCore

struct ContentView: View {
    let store: PeerDirectoryStore
    @Environment(\.scenePhase) private var phase
    @State private var backgrounded = false

    var body: some View {
        if store.joined {
            VStack(spacing: 0) {
                ConnectionStatusBanner(store: store)
                Divider()
                DirectoryView(store: store)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            .onChange(of: phase) { _, value in
                if value == .background { backgrounded = true }
                if value == .active && backgrounded {
                    backgrounded = false
                    Task { await store.reconnect() }
                }
            }
        } else {
            JoinGroupView(store: store)
        }
    }
}

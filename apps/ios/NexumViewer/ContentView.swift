import SwiftUI
import NexumViewerCore

struct ContentView: View {
    let store: PeerDirectoryStore

    var body: some View {
        if store.joined {
            DirectoryView(store: store)
                .safeAreaInset(edge: .top, spacing: 0) {
                    ConnectionStatusBanner(store: store)
                }
        } else {
            JoinGroupView(store: store)
        }
    }
}

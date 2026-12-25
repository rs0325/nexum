import SwiftUI
import NexumViewerCore

@main
struct NexumViewerApp: App {
    @State private var store = PeerDirectoryStore(client: PeerClient(
        store: KeychainPeerTokenStore(service: Bundle.main.bundleIdentifier!)
    ))

    var body: some Scene {
        WindowGroup {
            ContentView(store: store)
                .task { await store.restore() }
        }
    }
}

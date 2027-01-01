import SwiftUI
import NexumViewerCore

@main
struct NexumViewerApp: App {
    @State private var store: PeerDirectoryStore

    init() {
        let client = PeerClient(
            store: KeychainPeerTokenStore(service: Bundle.main.bundleIdentifier!)
        )
        _store = State(initialValue: PeerDirectoryStore(
            client: client,
            drafts: ViewerDraftStore(),
            cacheDirectory: nil
        ))
    }

    var body: some Scene {
        WindowGroup {
            ContentView(store: store)
                .task { await store.restore() }
        }
    }
}

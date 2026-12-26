import SwiftUI
import NexumViewerCore

struct WorkspaceFilesView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    var path: String? = nil
    @State private var listing: FsListDirResult?
    @State private var failure: String?

    var body: some View {
        if store.canEdit {
            List {
                if let failure { Text(failure).foregroundStyle(.red) }
                if let listing {
                    if listing.truncated { Text("一覧の一部のみ表示しています。").foregroundStyle(.orange) }
                    if listing.entries.isEmpty { Text("空のフォルダです") }
                    ForEach(listing.entries, id: \.path) { entry in
                        NavigationLink {
                            if entry.kind == .directory {
                                WorkspaceFilesView(store: store, peerID: peerID, workspaceID: workspaceID, path: entry.path)
                            } else {
                                FileContentView(store: store, peerID: peerID, workspaceID: workspaceID, path: entry.path)
                            }
                        } label: {
                            Label(entry.name, systemImage: entry.kind == .directory ? "folder" : "doc")
                                .foregroundStyle(AppTheme.file(FileKind(path: entry.name, isDirectory: entry.kind == .directory)))
                        }
                    }
                } else if failure == nil { ProgressView() }
            }
            .navigationTitle(path == nil ? "ファイル" : listing?.relativePath ?? "フォルダ")
            .task { await load() }
            .refreshable { await load() }
        }
    }

    private func load() async {
        failure = nil
        do {
            listing = try await store.memberClient().listDirectory(workspaceID: workspaceID, path: path, peerID: peerID)
        } catch { failure = FilePreview.errorMessage(error) }
    }
}

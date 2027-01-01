import SwiftUI
import NexumViewerCore

struct WorkspaceFilesView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    var sessionID: String? = nil
    var initialPath: String? = nil
    var initialListing: FsListDirResult? = nil
    @State private var filter = ""
    @State private var revision = 0

    var body: some View {
        if store.canEdit {
            List {
                Directory(store: store, peerID: peerID, workspaceID: workspaceID, sessionID: sessionID,
                          path: initialPath, filter: filter, initialListing: revision == 0 ? initialListing : nil)
                    .id(revision)
            }
            .listStyle(.plain)
            .scrollContentBackground(.hidden)
            .background(AppTheme.surface)
            .searchable(text: $filter, prompt: "ファイル名で絞り込み")
            .navigationTitle("ファイル")
            .refreshable { revision += 1 }
        }
    }
}

private struct Directory: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let sessionID: String?
    let path: String?
    let filter: String
    var initialListing: FsListDirResult? = nil
    @State private var listing: FsListDirResult?
    @State private var expanded: Set<String> = []
    @State private var failure: String?

    var body: some View {
        Group {
            if let failure { Text(failure).foregroundStyle(AppTheme.error) }
            else if let listing = listing ?? initialListing {
                if listing.truncated { Text("一覧の一部のみ表示しています。").foregroundStyle(AppTheme.attention) }
                if listing.entries.isEmpty { Text("空のフォルダです").foregroundStyle(AppTheme.textMuted) }
                ForEach(listing.entries, id: \.path) { entry in
                    let folder = entry.kind == .directory
                    let label = Label(entry.name, systemImage: folder ? "folder" : "doc")
                        .foregroundStyle(AppTheme.file(FileKind(path: entry.name, isDirectory: folder)))
                    if folder {
                        let open = expanded.contains(entry.path)
                        DisclosureGroup(isExpanded: Binding(get: { expanded.contains(entry.path) }, set: { value in
                            if value { expanded.insert(entry.path) } else { expanded.remove(entry.path) }
                        })) {
                            if open {
                                Directory(store: store, peerID: peerID, workspaceID: workspaceID,
                                          sessionID: sessionID, path: entry.path, filter: filter)
                            }
                        } label: { label }
                    } else if filter.isEmpty || entry.name.localizedCaseInsensitiveContains(filter) {
                        FilePreviewButton(store: store, peerID: peerID, workspaceID: workspaceID,
                                          path: entry.path, sessionID: sessionID) { label }
                    }
                }
            } else {
                ProgressView().task { await load() }
            }
        }
        .listRowBackground(AppTheme.surface)
    }

    private func load() async {
        guard listing == nil, store.canEdit else { return }
        do {
            listing = try await store.memberClient().listDirectory(workspaceID: workspaceID, sessionID: sessionID,
                                                                   path: path, peerID: peerID)
        } catch { failure = FilePreview.errorMessage(error) }
    }
}

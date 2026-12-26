import SwiftUI
import NexumViewerCore

struct RightInspectorDrawerView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary
    @State var title: String
    let close: () -> Void
    @State private var confirming = false
    @State private var busy = false
    @State private var failure: String?

    var body: some View {
        NavigationStack {
            if store.canEdit {
                Form {
                    if let space = store.workspaces[peerID]?.first(where: { $0.workspaceID == session.workspaceID }) {
                        Section(space.name) {
                            if space.isScratch != true {
                                NavigationLink {
                                    WorkspaceFilesView(store: store, peerID: peerID, workspaceID: space.workspaceID,
                                                       sessionID: session.sessionID)
                                } label: { Label("ファイル", systemImage: "folder") }
                            }
                            if space.isGitRepo {
                                NavigationLink {
                                    WorktreeDiffView(store: store, peerID: peerID, workspaceID: space.workspaceID)
                                } label: { Label("Worktree と差分", systemImage: "arrow.triangle.branch") }
                            }
                        }
                    }
                    Section("セッション") {
                        TextField("タイトル", text: $title)
                        Button("タイトルを変更") {
                            perform {
                                var params = SessionUpdateParams(sessionID: session.sessionID)
                                params.title = title
                                _ = try await store.memberClient().updateSession(params, peerID: peerID)
                                await store.refresh(peerID: peerID)
                            }
                        }
                        .disabled(title == session.title || title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        Button("停止") {
                            perform {
                                _ = try await store.memberClient().stopSession(sessionID: session.sessionID, peerID: peerID)
                                await store.refresh(peerID: peerID)
                            }
                        }
                        Button("再起動") {
                            perform {
                                _ = try await store.memberClient().restartSession(sessionID: session.sessionID, peerID: peerID)
                                await store.refresh(peerID: peerID)
                            }
                        }
                        Button(session.completedAtMs == nil ? "完了にする" : "進行中に戻す") {
                            perform { try await store.toggleCompleted(session, peerID: peerID) }
                        }
                        Button("削除", role: .destructive) { confirming = true }
                            .confirmationDialog("「\(session.title)」を削除しますか？", isPresented: $confirming,
                                                titleVisibility: .visible) {
                                Button("削除", role: .destructive) {
                                    perform { try await store.delete(session, peerID: peerID) }
                                }
                            }
                    }
                    if let failure { Text(failure).foregroundStyle(.red) }
                }
                .scrollContentBackground(.hidden)
                .background(AppTheme.bg)
                .disabled(busy || !store.connected)
                .navigationTitle(session.title)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    Button("閉じる", systemImage: "xmark", action: close)
                }
            }
        }
    }

    private func perform(_ operation: @escaping @MainActor () async throws -> Void) {
        guard !busy else { return }
        busy = true
        Task {
            defer { busy = false }
            do {
                try await operation()
                close()
            } catch { failure = sessionErrorMessage(error) }
        }
    }
}

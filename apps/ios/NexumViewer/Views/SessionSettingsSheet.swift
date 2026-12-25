import SwiftUI
import NexumViewerCore

struct SessionSettingsSheet: View {
    let store: PeerDirectoryStore
    let peerID: String
    let session: ViewerSessionSummary
    @State var options: SessionOptions
    @State private var confirming = false
    @State private var busy = false
    @State private var failure: String?
    @Environment(\.dismiss) private var dismiss

    private var canSwitch: Bool {
        session.status == "idle" && session.driverID != "system" && !session.driverID.hasPrefix("import:")
    }

    var body: some View {
        NavigationStack {
            if store.canEdit {
                Form {
                    SessionOptionFields(options: $options, catalog: store.catalog(peerID), canSwitch: canSwitch)
                    Section {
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
                .navigationTitle("セッション設定")
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("閉じる") { dismiss() } }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("保存") { perform { try await save() } }
                            .disabled(options.driver != session.driverID && !canSwitch)
                    }
                }
                .disabled(busy || !store.connected)
                .interactiveDismissDisabled(busy)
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
                dismiss()
            } catch { failure = sessionErrorMessage(error) }
        }
    }

    private func save() async throws {
        var params = SessionUpdateParams(sessionID: session.sessionID)
        if options.title != session.title { params.title = options.title }
        if options.driver != session.driverID { params.driverID = options.driver }
        params.updateModel = options.model != session.modelOverride
        params.modelOverride = options.model
        params.updateReasoningEffort = options.effort != session.reasoningEffort
        params.reasoningEffort = options.effort
        params.updatePermissionMode = options.permission?.rawValue != session.permissionMode
        params.permissionMode = options.permission
        _ = try await store.memberClient().updateSession(params, peerID: peerID)
        await store.refresh(peerID: peerID)
    }
}

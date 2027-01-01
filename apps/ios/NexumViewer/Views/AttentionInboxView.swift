import SwiftUI
import NexumViewerCore

struct AttentionInboxView: View {
    let store: PeerDirectoryStore
    let select: (PeerSessionID) -> Void

    @Environment(\.isEnabled) private var enabled
    @Binding var opening: PendingAttention.ID?
    @State private var error: String?
    @Binding var history: Bool
    @State private var workspace: PeerWorkspaceID?

    var body: some View {
        if store.canEdit {
            let spaces = store.searchWorkspaces(peerID: nil)
            let items = store.inboxItems(includeHistory: history, workspace: workspace)
            VStack(spacing: 8) {
                VStack(spacing: 8) {
                    Picker("対応状況", selection: $history) {
                        Text("未対応").tag(false)
                        Text("すべて").tag(true)
                    }
                    .pickerStyle(.segmented)
                    .padding(.horizontal)
                    Picker("ワークスペース", selection: $workspace) {
                        Text("全ワークスペース").tag(PeerWorkspaceID?.none)
                        ForEach(spaces.sorted(by: { $0.value < $1.value }), id: \.key) { id, label in
                            Text(label).tag(Optional(id))
                        }
                    }
                }
                .background { dismissArea }
                if let error {
                    Text(error).font(.callout).foregroundStyle(AppTheme.error)
                }
                ScrollView {
                    LazyVStack(spacing: 12) {
                        ForEach(items) { pending in
                            VStack(alignment: .leading, spacing: 12) {
                                let id = pending.session
                                let session = store.sessions[id.peerID]?.first { $0.sessionID == id.sessionID }
                                let space = store.workspaces[id.peerID]?.first { $0.workspaceID == pending.item.workspaceID }
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(store.pcName(id.peerID) + " ・ " + (space?.name ?? pending.item.workspaceID))
                                        .font(.caption).foregroundStyle(AppTheme.textMuted)
                                    Text(session?.title ?? id.sessionID).font(.subheadline.bold())
                                    Button {
                                        KeyboardDismiss.close()
                                        error = nil
                                        if opening != nil {
                                            cancelOpening()
                                        } else if session != nil {
                                            select(id)
                                        } else {
                                            opening = pending.id
                                        }
                                    } label: {
                                        HStack(spacing: 6) {
                                            Label("セッションを開く", systemImage: "arrow.up.forward.square")
                                            if opening == pending.id { ProgressView().controlSize(.small) }
                                        }
                                    }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                }
                                AttentionActionCard(store: store, pending: pending)
                                    .disabled(opening != nil)
                            }
                            .padding(14)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background {
                                dismissArea.background(AppTheme.surface, in: RoundedRectangle(cornerRadius: 12))
                            }
                            .overlay { RoundedRectangle(cornerRadius: 12).stroke(AppTheme.border).allowsHitTesting(false) }
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background { dismissArea }
                .scrollDismissesKeyboard(.interactively)
                .refreshable { @MainActor in
                    cancelOpening()
                    await store.refreshAttentions(includeHistory: history)
                }
                .overlay {
                    if items.isEmpty {
                        ContentUnavailableView(history ? "項目はありません" : "未対応の項目はありません", systemImage: "tray")
                            .allowsHitTesting(false)
                    }
                }
            }
            .fileLinkPreviewSheet(store: store)
            .task(id: opening) {
                guard let request = opening else { return }
                guard let pending = items.first(where: { $0.id == request }) else {
                    opening = nil
                    error = "対象の項目が見つかりません。Inbox を更新してください。"
                    return
                }
                let id = pending.session
                await store.refresh(peerID: id.peerID)
                guard !Task.isCancelled, opening == request else { return }
                opening = nil
                guard enabled,
                      store.inboxItems(includeHistory: history, workspace: workspace).contains(where: {
                          $0.id == request && $0.session == id
                      }), store.sessions[id.peerID]?.contains(where: { $0.sessionID == id.sessionID }) == true else {
                    error = "セッションを確認できません。対象 PC の接続とセッションの有無を確認してください。"
                    return
                }
                select(id)
            }
            .onChange(of: enabled) { if !enabled { cancelOpening() } }
            .onChange(of: workspace) { cancelOpening() }
            .onChange(of: history, initial: true) {
                cancelOpening()
                store.inboxHistoryVisible = history
            }
            .onDisappear {
                opening = nil
                store.inboxHistoryVisible = false
            }
            .task(id: history) { if history { await store.refreshAttentions(includeHistory: true) } }
            .onChange(of: spaces) {
                if let workspace, spaces[workspace] == nil { self.workspace = nil }
            }
        }
    }

    private var dismissArea: some View {
        Color.clear.contentShape(Rectangle()).onTapGesture { KeyboardDismiss.close() }
    }

    private func cancelOpening() {
        guard opening != nil else { return }
        opening = nil
        error = "別の操作があったため、セッションを開く処理を中止しました。"
    }
}

extension PeerDirectoryStore {
    func pcName(_ id: String) -> String {
        members.first { $0.peerID == id }?.displayName ?? id
    }
}

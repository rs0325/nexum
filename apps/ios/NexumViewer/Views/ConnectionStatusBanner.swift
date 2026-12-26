import SwiftUI
import NexumViewerCore

extension PeerDirectoryStore {
    var statusText: String {
        switch status {
        case .connected(let https): https ? "接続済み · HTTPS" : "接続済み · LAN"
        case .connecting: "接続中"
        case .reconnecting(let count): "再接続中（\(count) 回目）"
        case .revoked: "失効済み"
        case .unjoined, .error: "切断"
        }
    }
}

struct ConnectionStatusBanner: View {
    let store: PeerDirectoryStore

    var body: some View {
        HStack {
            let warning = store.joined ? store.message ?? store.statusText : store.statusText
            Label(warning, systemImage: "exclamationmark.triangle.fill")
                .foregroundStyle(store.message == nil ? AppTheme.attention : AppTheme.error)
                .frame(maxWidth: .infinity, alignment: .leading)
            if store.joined {
                Button("再接続") { Task { await store.reconnect() } }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .fixedSize()
                    .disabled(store.busy)
            }
        }
        .lineLimit(1)
        .font(.footnote)
        .padding(.horizontal)
        .padding(.vertical, 4)
        .background(AppTheme.surfaceElevated)
    }
}

struct GroupStatusSheet: View {
    let store: PeerDirectoryStore
    @Environment(\.dismiss) private var dismiss
    @State private var leaving = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("グループ", value: store.groupName)
                    LabeledContent("オーナー", value: store.ownerName)
                    LabeledContent("ロール", value: store.role == .member ? "メンバー（操作可）" : "閲覧専用")
                    Label(store.statusText, systemImage: store.connected ? "checkmark.circle.fill" : "wifi.exclamationmark")
                        .foregroundStyle(store.connected ? AppTheme.done : AppTheme.attention)
                    if let message = store.message { Text(message).foregroundStyle(AppTheme.error) }
                }
                Section {
                    Button { Task { await store.reconnect() } } label: {
                        Label("再接続", systemImage: "arrow.clockwise")
                    }
                    Button("離脱", role: .destructive) { leaving = true }
                }
                .disabled(store.busy)
            }
            .scrollContentBackground(.hidden)
            .background(AppTheme.bg)
            .tint(AppTheme.accent)
            .navigationTitle("グループ情報")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("閉じる") { dismiss() }
                }
            }
        }
        .alert("グループから離脱しますか？", isPresented: $leaving) {
            Button("キャンセル", role: .cancel) {}
            Button("離脱", role: .destructive) { Task { await store.leave() } }
        } message: {
            Text("この端末の接続情報と Keychain の資格情報を消去します。再参加には新しい招待が必要です。")
        }
    }
}

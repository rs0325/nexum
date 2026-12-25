import SwiftUI
import NexumViewerCore

struct ConnectionStatusBanner: View {
    let store: PeerDirectoryStore
    @State private var leaving = false

    private var status: String {
        switch store.status {
        case .connected(let https): https ? "接続済み · HTTPS" : "接続済み · LAN"
        case .connecting: "接続中"
        case .reconnecting(let count): "再接続中（\(count) 回目）"
        case .revoked: "失効済み"
        default: "切断"
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                VStack(alignment: .leading, spacing: 4) {
                    Text(store.groupName).font(.headline)
                    Text("オーナー · \(store.ownerName)").foregroundStyle(.secondary)
                    Label(status, systemImage: store.connected ? "checkmark.circle.fill" : "wifi.exclamationmark")
                        .foregroundStyle(store.connected ? Color.green : Color.orange)
                }
                Spacer()
                Button { Task { await store.reconnect() } } label: {
                    Label("再接続", systemImage: "arrow.clockwise")
                }
                Button("離脱", role: .destructive) { leaving = true }
            }
            .buttonStyle(.bordered)
            .disabled(store.busy)
            if let message = store.message { Text(message).foregroundStyle(.red) }
        }
        .font(.subheadline)
        .padding()
        .background(.bar)
        .alert("グループから離脱しますか？", isPresented: $leaving) {
            Button("キャンセル", role: .cancel) {}
            Button("離脱", role: .destructive) { Task { await store.leave() } }
        } message: {
            Text("この端末の接続情報と Keychain の資格情報を消去します。再参加には新しい招待が必要です。")
        }
    }
}

import SwiftUI
import NexumViewerCore

struct JoinGroupView: View {
    let store: PeerDirectoryStore
    @State private var invite = ""
    @State private var name = "iOS"
    @State private var scanning = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Label("PC のグループに接続", systemImage: "display.2")
                        .font(.headline)
                    Text("招待の権限に応じて、PC のセッションを閲覧または操作できます。")
                        .foregroundStyle(AppTheme.textMuted)
                    if let message = store.message {
                        Label(message, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(AppTheme.error)
                    }
                }
                Section("PC で発行した招待") {
                    Button { scanning = true } label: {
                        Label("QR コードをスキャン", systemImage: "qrcode.viewfinder")
                    }
                    TextField("招待 URI", text: $invite, axis: .vertical)
                        .lineLimit(1...4)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    PasteButton(payloadType: String.self) { values in
                        if let value = values.first { invite = value }
                    }
                }
                Section("グループに表示する端末名") {
                    TextField("端末の表示名", text: $name)
                }
                Section {
                    if store.busy {
                        ProgressView("接続中…")
                    } else {
                        Button("グループに参加") {
                            Task { await store.join(inviteURI: invite, displayName: name) }
                        }
                        .buttonStyle(.borderedProminent)
                        .foregroundStyle(AppTheme.textInverse)
                        .disabled(invite.isEmpty || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
            }
            .disabled(store.busy)
            .scrollContentBackground(.hidden)
            .background(AppTheme.bg)
            .tint(AppTheme.accent)
            .navigationTitle(Bundle.main.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String ?? "グループ参加")
            .sheet(isPresented: $scanning) {
                QRScannerSheet { value in
                    invite = value
                    scanning = false
                }
            }
        }
    }
}

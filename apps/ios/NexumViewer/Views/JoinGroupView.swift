import SwiftUI
import NexumViewerCore

struct JoinGroupView: View {
    let store: PeerDirectoryStore
    @State private var invite = ""
    @State private var name = "iOS Viewer"
    @State private var scanning = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Label("PC のセッションを閲覧", systemImage: "display.2")
                        .font(.headline)
                    Text("閲覧専用です。この端末から PC の操作や推論は行いません。")
                        .foregroundStyle(.secondary)
                    if let message = store.message {
                        Label(message, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.red)
                    }
                }
                Section("PC で発行した Viewer 招待") {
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
                        .disabled(invite.isEmpty || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
            }
            .disabled(store.busy)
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

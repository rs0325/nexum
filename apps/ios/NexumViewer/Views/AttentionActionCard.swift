import SwiftUI
import NexumViewerCore

struct AttentionActionCard: View {
    let store: PeerDirectoryStore
    let pending: PendingAttention
    @Environment(\.scenePhase) private var phase
    @State private var secret = SecretDraft()
    @State private var selected: [Int: [Int]] = [:]
    @State private var other: [Int: String] = [:]
    @State private var sending = false
    @State private var failed = false

    private var item: AttentionItem { pending.item }
    private var allowsSecret: Bool { store.allowsSecret(pending.session.peerID) && phase == .active }

    var body: some View {
        let details = AttentionPayloadFormatter(item)
        VStack(alignment: .leading, spacing: 10) {
            Text(AttentionPayloadFormatter.displayText(item.title) ?? "要対応").font(.headline)
            if details.dangerous {
                Label("危険な操作です。内容を確認してください", systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.red)
            }
            if let description = AttentionPayloadFormatter.displayText(item.description),
               description != item.payloadJSON {
                Text(description)
            }
            if let command = details.command { detail("コマンド", command) }
            if let path = details.path { detail("対象パス", path) }
            if let sql = details.sql { detail("SQL", sql) }
            if details.requiresLocalAnswer {
                Text("この質問への秘密情報の入力は対象 PC 上で直接行ってください")
            } else if item.kind == .secretInput {
                if allowsSecret {
                    SecureField("秘密情報", text: $secret.value)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .privacySensitive()
                    Button("送信") { send(secret.take()) }.disabled(secret.value.isEmpty)
                } else {
                    Text("秘密情報の入力は HTTPS 接続時または対象 PC 上で直接行ってください")
                }
            } else if item.kind == .clarificationQuestion &&
                        (details.questions.count > 1 || details.questions.first?.multi == true || item.options.isEmpty) {
                questions(details)
            } else if item.kind == .toolApproval || (item.options.isEmpty && item.kind != .agentTask) {
                Button("承認") { send(.approve) }
                if item.kind == .toolApproval && (item.options.isEmpty || item.options.contains {
                    $0.optionID == "approve_always" || $0.tone == .approveAlways
                }) {
                    Button("常に承認") { send(.approveAlways) }
                }
                Button("拒否", role: .destructive) { send(.deny(reason: nil)) }
            } else {
                if let prompt = details.questions.first?.text, prompt != item.title { Text(prompt) }
                ForEach(item.options, id: \.optionID) { option in
                    if let label = AttentionPayloadFormatter.displayText(option.label) {
                        Button(label) { send(.selectOption(option.optionID)) }
                        if let note = AttentionPayloadFormatter.displayText(option.description) {
                            Text(note).font(.caption)
                        }
                    }
                }
                if item.kind == .clarificationQuestion || item.kind == .agentTask {
                    TextField("自由回答", text: Binding(get: { other[0] ?? "" }, set: { other[0] = $0 }), axis: .vertical)
                    Button("回答する") { send(.textResponse(other[0] ?? "")) }
                        .disabled(other[0, default: ""].trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            Button("回答せず閉じる") { send(nil) }.tint(.secondary)
            if failed { Text("送信できませんでした。接続と対応状況を確認してください。").foregroundStyle(.red) }
        }
        .buttonStyle(.bordered)
        .textFieldStyle(.roundedBorder)
        .disabled(sending || !store.canEdit || !store.connected)
        .onChange(of: allowsSecret) { secret.value = "" }
        .onChange(of: item.payloadJSON) {
            selected = [:]
            other = [:]
            secret.value = ""
        }
        .onDisappear { secret.value = "" }
    }

    private func detail(_ name: String, _ content: String) -> some View {
        VStack(alignment: .leading) {
            Text(name).font(.caption).foregroundStyle(.secondary)
            Text(content).font(.system(.body, design: .monospaced)).textSelection(.enabled)
        }
    }

    @ViewBuilder private func questions(_ details: AttentionPayloadFormatter) -> some View {
        ForEach(details.questions.indices, id: \.self) { i in
            let question = details.questions[i]
            Text(question.text + (question.multi ? "（複数選択可）" : ""))
            ForEach(question.options.indices, id: \.self) { j in
                let checked = selected[i, default: []].contains(j)
                Button {
                    if !question.multi {
                        selected[i] = [j]
                        other[i] = ""
                    } else if checked {
                        selected[i]?.removeAll { $0 == j }
                    } else {
                        selected[i, default: []].append(j)
                    }
                } label: {
                    Label(question.options[j], systemImage: checked ? "checkmark.circle.fill" : "circle")
                }
            }
            TextField("自由回答", text: Binding(get: { other[i] ?? "" }, set: { value in
                if !question.multi { selected[i] = [] }
                other[i] = value
            }))
        }
        let response = details.response(selected: selected, other: other)
        Button("回答する") {
            if let response { send(.textResponse(response)) }
        }.disabled(response == nil)
    }

    private func send(_ decision: AttentionDecision?) {
        secret.value = ""
        failed = false
        sending = true
        Task {
            defer { sending = false }
            do { try await store.respond(pending, decision: decision) }
            catch { failed = true }
        }
    }
}

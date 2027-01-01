import SwiftUI
import UIKit
import NexumViewerCore

struct AttentionActionCard: View {
    let store: PeerDirectoryStore
    let pending: PendingAttention
    @Environment(\.scenePhase) private var phase
    @Environment(\.isEnabled) private var enabled
    @State private var secret = SecretDraft()
    @State private var selectedOptionID: String?
    @State private var selected: [Int: [Int]] = [:]
    @State private var other: [Int: String] = [:]
    @FocusState private var otherFocused: Bool
    @State private var sending = false
    @State private var failed = false

    private var item: AttentionItem { pending.item }
    private var allowsSecret: Bool { enabled && store.allowsSecret(pending.session.peerID) && phase == .active }

    @ViewBuilder var body: some View {
        if store.canEdit { card }
    }

    private var card: some View {
        let details = AttentionPayloadFormatter(item)
        return VStack(alignment: .leading, spacing: 10) {
            Text(item.status.rawValue.capitalized)
                .font(.caption.bold())
                .foregroundStyle(item.status == .pending ? AppTheme.attention : AppTheme.textMuted)
            inlineMarkdown(AttentionPayloadFormatter.displayText(item.title) ?? "要対応", allowLocalFiles: store.canEdit)
                .font(.headline)
            if details.dangerous {
                Label("危険な操作です。内容を確認してください", systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.red)
            }
            if let description = AttentionPayloadFormatter.displayText(item.description),
               description != item.payloadJSON {
                MarkdownContentView(text: description, allowLocalFiles: store.canEdit)
            }
            if let command = details.command { detail("コマンド", command) }
            if let path = details.path { detail("対象パス", path) }
            if let sql = details.sql { detail("SQL", sql) }
            if item.status == .pending {
                actions(details)
                    .disabled(sending || !store.canEdit || !store.connected)
            }
        }
        .fileLinkScope(peerID: pending.session.peerID, workspaceID: item.workspaceID,
                       sessionID: pending.session.sessionID, allowLocalFiles: store.canEdit)
        .buttonStyle(.bordered)
        .textFieldStyle(.roundedBorder)
        .onChange(of: allowsSecret) { secret.value = "" }
        .onChange(of: item.status) {
            selectedOptionID = nil
            secret.value = ""
        }
        .onChange(of: item.payloadJSON) {
            selectedOptionID = nil
            selected = [:]
            other = [:]
            secret.value = ""
        }
        .onChange(of: item.options.map(\.optionID)) { _, ids in
            if let selectedOptionID, !ids.contains(selectedOptionID) { self.selectedOptionID = nil }
        }
        .onDisappear { secret.value = "" }
    }

    @ViewBuilder private func actions(_ details: AttentionPayloadFormatter) -> some View {
        if details.requiresLocalAnswer {
            Text("この質問への秘密情報の入力は対象 PC 上で直接行ってください")
        } else if item.kind == .secretInput {
            if allowsSecret {
                SecureField("秘密情報", text: $secret.value)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .privacySensitive()
                    .simultaneousGesture(dismissKeyboardGesture)
                Button("送信") { send(secret.take()) }.disabled(secret.value.isEmpty)
            } else {
                Text("秘密情報は Hub への直接 WSS 接続時、または対象 PC で入力してください")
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
            if let prompt = details.questions.first?.text, prompt != item.title {
                MarkdownContentView(text: prompt, allowLocalFiles: store.canEdit)
                    .environment(\.isEnabled, enabled)
            }
            ForEach(item.options, id: \.optionID) { option in
                if let label = AttentionPayloadFormatter.optionLabel(option) {
                    let checked = selectedOptionID == option.optionID
                    Button {
                        selectedOptionID = checked ? nil : option.optionID
                        other[0] = ""
                        otherFocused = false
                    } label: {
                        Label(label, systemImage: checked ? "checkmark.circle.fill" : "circle")
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .tint(checked ? AppTheme.running : nil)
                    if let note = AttentionPayloadFormatter.displayText(option.description) {
                        MarkdownContentView(text: note, allowLocalFiles: store.canEdit).font(.caption)
                            .environment(\.isEnabled, enabled)
                    }
                }
            }
            let allowsFreeText = item.kind == .clarificationQuestion || item.kind == .agentTask
            if allowsFreeText {
                TextField("自由回答", text: Binding(get: { other[0] ?? "" }, set: { value in
                    if !value.isEmpty { selectedOptionID = nil }
                    other[0] = value
                }), axis: .vertical)
                .focused($otherFocused)
                .simultaneousGesture(dismissKeyboardGesture)
            }
            let decision = AttentionPayloadFormatter.optionDecision(
                selectedOptionID: selectedOptionID, options: item.options,
                freeText: other[0] ?? "", allowsFreeText: allowsFreeText
            )
            Button("回答する") {
                guard let decision else { return }
                otherFocused = false
                send(decision)
            }
            .buttonStyle(.borderedProminent)
            .tint(AppTheme.accent)
            .foregroundStyle(AppTheme.textInverse)
            .disabled(decision == nil)
        }
        Button("回答せず閉じる") { send(nil) }.tint(.secondary)
        if failed { Text("送信できませんでした。接続と対応状況を確認してください。").foregroundStyle(.red) }
    }

    private func detail(_ name: String, _ content: String) -> some View {
        VStack(alignment: .leading) {
            Text(name).font(.caption).foregroundStyle(.secondary)
            Text(verbatim: content).font(.system(.callout, design: .monospaced)).textSelection(.enabled)
                .padding(10).frame(maxWidth: .infinity, alignment: .leading)
                .background(AppTheme.bg, in: RoundedRectangle(cornerRadius: 8))
        }
    }

    @ViewBuilder private func questions(_ details: AttentionPayloadFormatter) -> some View {
        ForEach(details.questions.indices, id: \.self) { i in
            let question = details.questions[i]
            MarkdownContentView(text: question.text, allowLocalFiles: store.canEdit)
                .environment(\.isEnabled, enabled)
            if question.multi { Text("複数選択可").font(.caption) }
            ForEach(question.options.indices, id: \.self) { j in
                let checked = selected[i, default: []].contains(j)
                Button {
                    otherFocused = false
                    if !question.multi {
                        selected[i] = checked ? [] : [j]
                        other[i] = ""
                    } else if checked {
                        selected[i]?.removeAll { $0 == j }
                    } else {
                        selected[i, default: []].append(j)
                    }
                } label: {
                    Label(question.options[j], systemImage: question.multi
                          ? (checked ? "checkmark.square.fill" : "square")
                          : (checked ? "checkmark.circle.fill" : "circle"))
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                if let note = question.optionDescriptions[j] {
                    MarkdownContentView(text: note, allowLocalFiles: store.canEdit).font(.caption)
                        .environment(\.isEnabled, enabled)
                }
            }
            TextField("自由回答", text: Binding(get: { other[i] ?? "" }, set: { value in
                if !question.multi { selected[i] = [] }
                other[i] = value
            }))
            .focused($otherFocused)
            .simultaneousGesture(dismissKeyboardGesture)
        }
        let response = details.response(selected: selected, other: other)
        Button("回答する") {
            if let response { send(.textResponse(response)) }
        }.disabled(response == nil)
    }

    private var dismissKeyboardGesture: some Gesture {
        DragGesture(minimumDistance: 12, coordinateSpace: .local).onChanged { value in
            let translation = value.translation
            if translation.height > 24 && translation.height > abs(translation.width) * 1.2 {
                dismissKeyboard()
            }
        }
    }

    private func dismissKeyboard() {
        otherFocused = false
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    }

    private func send(_ decision: AttentionDecision?) {
        secret.value = ""
        failed = false
        sending = true
        Task {
            defer { sending = false }
            guard store.canEdit, item.status == .pending else { return }
            if case .secretResponse = decision, !allowsSecret { failed = true; return }
            do { try await store.respond(pending, decision: decision) }
            catch { failed = true }
        }
    }
}

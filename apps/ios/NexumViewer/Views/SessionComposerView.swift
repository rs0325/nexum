import SwiftUI
import PhotosUI
import NexumViewerCore

struct SessionComposerView: View {
    let store: PeerDirectoryStore
    let timeline: SessionTimelineStore
    let peerID: String
    let session: ViewerSessionSummary
    let supportsSteer: Bool
    let composing: FocusState<Bool>.Binding
    @State private var prompt = ""
    @State private var photo: PhotosPickerItem?
    @State private var importing = false
    @State private var attachments: [Chip] = []
    @State private var suggestions: [String] = []
    @State private var failure: String?
    @State private var busy = false

    private struct Chip: Identifiable {
        let item: StagedAttachment
        let resized: Bool
        var id: String { item.attachmentID }
    }

    private var action: ComposerAction {
        return .resolve(role: store.role, status: session.status,
                        supportsSteer: supportsSteer)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Divider()
            if let failure {
                Text(failure).font(.caption).foregroundStyle(.red).lineLimit(4)
            }
            if action == .interruptOnly { Text("このドライバーは途中介入に対応していません。").font(.caption) }
            if action == .disabled { Text("設定からセッションを再起動してください。").font(.caption) }
            if !attachments.isEmpty {
                ScrollView(.horizontal) {
                    HStack {
                        ForEach(attachments) { chip in
                            Button {
                                attachments.removeAll { $0.id == chip.id }
                            } label: {
                                HStack {
                                    Text(chip.item.displayName)
                                    if chip.resized {
                                        Text("縮小済み").font(.caption2.bold()).padding(4)
                                            .background(.green.opacity(0.15), in: Capsule())
                                    }
                                    Image(systemName: "xmark.circle")
                                }
                            }
                            .accessibilityHint("添付を外す")
                        }
                    }
                }
            }
            if let token = PromptCompletion(prompt), !suggestions.isEmpty {
                ScrollView(.horizontal) {
                    HStack {
                        ForEach(suggestions, id: \.self) { value in
                            Button(value) { prompt = token.inserting(value, into: prompt) }
                                .buttonStyle(.bordered)
                        }
                    }
                }
            }
            HStack(alignment: .bottom) {
                PhotosPicker(selection: $photo, matching: .images) {
                    Label("写真", systemImage: "photo")
                }
                Button("ファイル", systemImage: "paperclip") { importing = true }
                TextField("メッセージ・@ファイル・$スキル", text: $prompt, axis: .vertical)
                    .lineLimit(1...5)
                    .focused(composing)
                    .textFieldStyle(.roundedBorder)
                if session.status == "running" {
                    Button("中断", systemImage: "stop.circle.fill", role: .destructive) {
                        run {
                            let result = try await store.memberClient().cancelTurn(sessionID: session.sessionID, peerID: peerID)
                            if !result.cancelled { failure = "中断できるターンがありません。" }
                        }
                    }
                }
                if busy {
                    ProgressView()
                } else {
                    Button(action == .steer ? "途中介入" : "送信",
                           systemImage: action == .steer ? "arrow.turn.up.right" : "arrow.up.circle.fill") {
                        run { try await submit() }
                    }
                    .disabled(!action.canSubmit(prompt, hasAttachments: !attachments.isEmpty))
                }
            }
            .labelStyle(.iconOnly)
            .imageScale(.large)
            .controlSize(.large)
            .buttonStyle(.borderless)
            .frame(minHeight: 44)
        }
        .disabled(busy || !store.connected)
        .padding(.horizontal)
        .padding(.bottom, 6)
        .task(id: prompt) { await complete() }
        .onChange(of: photo) {
            guard let photo else { return }
            self.photo = nil
            run {
                guard let data = try await photo.loadTransferable(type: Data.self) else {
                    throw AttachmentStagingHelper.PhotoError.invalid
                }
                try await stage(AttachmentStagingHelper.photo(data))
            }
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.data]) { result in
            run { try await stage(AttachmentStagingHelper.file(result.get())) }
        }
    }

    private func run(_ operation: @escaping @MainActor () async throws -> Void) {
        guard !busy else { return }
        failure = nil
        busy = true
        Task {
            defer { busy = false }
            do { try await operation() }
            catch { failure = sessionErrorMessage(error) }
        }
    }

    private func complete() async {
        suggestions = []
        guard let token = PromptCompletion(prompt), store.connected else { return }
        do {
            try await Task.sleep(for: .milliseconds(220))
            let client = try store.memberClient()
            let values: [String]
            if token.file {
                values = try await client.searchFiles(workspaceID: session.workspaceID, query: token.query,
                                                      limit: 8, peerID: peerID).files.map(\.relativePath)
            } else {
                values = try await client.listSkills(workspaceID: session.workspaceID, query: token.query,
                                                    peerID: peerID).skills.map(\.name)
            }
            if !Task.isCancelled { suggestions = Array(values.prefix(8)) }
        } catch {
            if !Task.isCancelled { failure = sessionErrorMessage(error) }
        }
    }

    private func stage(_ file: AttachmentStagingHelper) async throws {
        try AttachmentLimit.check(file.data.count)
        let item = try await store.memberClient().stageAttachment(
            sessionID: session.sessionID, fileName: file.name, mimeType: file.mime,
            dataBase64: file.data.base64EncodedString(), peerID: peerID)
        attachments.append(Chip(item: item, resized: file.resized))
    }

    private func submit() async throws {
        let mode = action
        guard mode.canSubmit(prompt, hasAttachments: !attachments.isEmpty) else { return }
        let client = try store.memberClient()
        let inputs = attachments.map { PromptAttachmentInput.staged(attachmentID: $0.id) }
        try await timeline.submit(prompt) {
            if mode == .steer {
                return try await client.steer(sessionID: session.sessionID, prompt: prompt,
                                              attachments: inputs, peerID: peerID).acceptedSeqID
            }
            return try await client.sendTurn(sessionID: session.sessionID, prompt: prompt,
                                             attachments: inputs, peerID: peerID).acceptedSeqID
        }
        prompt = ""
        attachments = []
    }
}

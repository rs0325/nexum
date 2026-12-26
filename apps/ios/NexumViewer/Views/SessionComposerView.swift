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
    let beginAttachment: () -> Void
    @Binding var prompt: String
    @State private var choosingPhoto = false
    @State private var choosingModel = false
    @State private var options = SessionOptions()
    @State private var photo: PhotosPickerItem?
    @State private var importing = false
    @State private var attachments: [Chip] = []
    @State private var suggestions: [String] = []
    @State private var failure: String?
    @State private var busy = false

    private struct Chip: Identifiable {
        let item: StagedAttachment
        let resized: Bool
        let thumbnail: UIImage?
        var id: String { item.attachmentID }
    }

    private var action: ComposerAction {
        return .resolve(role: store.role, status: session.status,
                        supportsSteer: supportsSteer)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let failure {
                Text(failure).font(.caption).foregroundStyle(.red).lineLimit(4)
            }
            if action == .interruptOnly { Text("このドライバーは途中介入に対応していません。").font(.caption) }
            if action == .disabled { Text("設定からセッションを再起動してください。").font(.caption) }
            if !attachments.isEmpty {
                attachmentBar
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
            TextField("メッセージ・@ファイル・$スキル", text: $prompt, axis: .vertical)
                .lineLimit(1...5)
                .focused(composing)
                .textFieldStyle(.plain)
                .padding(.vertical, 6)
            HStack(spacing: 8) {
                Menu {
                    Button("写真", systemImage: "photo") {
                        beginAttachment()
                        choosingPhoto = true
                    }
                    Button("ファイル", systemImage: "paperclip") {
                        beginAttachment()
                        importing = true
                    }
                } label: {
                    Label("添付", systemImage: "plus.circle").labelStyle(.iconOnly)
                }
                ScrollView(.horizontal) {
                    HStack(spacing: 6) {
                        modelPill
                        permissionPill
                    }
                    .font(.caption.bold())
                }
                .scrollIndicators(.hidden)
                if session.status == "running" {
                    Button("中断", systemImage: "stop.circle.fill", role: .destructive) {
                        run {
                            let result = try await store.memberClient().cancelTurn(sessionID: session.sessionID, peerID: peerID)
                            if !result.cancelled { failure = "中断できるターンがありません。" }
                        }
                    }
                    .labelStyle(.iconOnly)
                    .foregroundStyle(AppTheme.error)
                }
                if busy {
                    ProgressView()
                } else {
                    Button(action == .steer ? "途中介入" : "送信",
                           systemImage: action == .steer ? "arrow.turn.up.right" : "arrow.up.circle.fill") {
                        run { try await submit() }
                    }
                    .labelStyle(.iconOnly)
                    .disabled(!action.canSubmit(prompt, hasAttachments: !attachments.isEmpty))
                }
            }
            .imageScale(.large)
            .controlSize(.large)
            .buttonStyle(.borderless)
            .frame(minHeight: 44)
        }
        .disabled(busy || !store.connected)
        .padding(10)
        .background(AppTheme.surface, in: RoundedRectangle(cornerRadius: 18))
        .overlay { RoundedRectangle(cornerRadius: 18).stroke(AppTheme.borderStrong) }
        .scrollDismissesKeyboard(.interactively)
        .simultaneousGesture(DragGesture(minimumDistance: 12, coordinateSpace: .local).onChanged { value in
            if composing.wrappedValue && value.translation.height > 24 &&
                value.translation.height > abs(value.translation.width) * 1.2 {
                composing.wrappedValue = false
                KeyboardDismiss.close()
            }
        })
        .padding(.horizontal, 10)
        .photosPicker(isPresented: $choosingPhoto, selection: $photo, matching: .images)
        .sheet(isPresented: $choosingModel) {
            NavigationStack {
                Form {
                    ModelFields(options: $options, catalog: store.catalog(peerID), canSwitch: session.canSwitchDriver)
                }
                .navigationTitle("モデルと推論レベル")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("キャンセル") { choosingModel = false }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("適用") {
                            choosingModel = false
                            update(options.modelUpdate(for: session))
                        }
                        .disabled(!store.canEdit || !store.connected || busy ||
                                  (options.driver != session.driverID && !session.canSwitchDriver))
                    }
                }
            }
            .presentationDetents([.medium, .large])
        }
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

    private var attachmentBar: some View {
        ScrollView(.horizontal) {
            HStack {
                ForEach(attachments) { chip in
                    Button {
                        attachments.removeAll { $0.id == chip.id }
                    } label: {
                        HStack {
                            if let image = chip.thumbnail {
                                Image(uiImage: image).resizable().scaledToFill()
                                    .frame(width: 36, height: 36).clipShape(RoundedRectangle(cornerRadius: 6))
                            }
                            VStack(alignment: .leading) {
                                Text(chip.item.displayName).lineLimit(1)
                                Text(ByteCountFormatter.string(fromByteCount: Int64(clamping: chip.item.byteLength), countStyle: .file))
                                    .font(.caption2).foregroundStyle(AppTheme.textMuted)
                            }
                            if chip.resized {
                                Text("縮小済み").font(.caption2.bold()).padding(4)
                                    .background(.green.opacity(0.15), in: Capsule())
                            }
                            Image(systemName: "xmark.circle")
                        }
                    }
                    .padding(6)
                    .background(AppTheme.surfaceElevated, in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityHint("添付を外す")
                }
            }
        }
    }

    private var modelPill: some View {
        let meta = store.catalog(peerID).metadata(driver: session.driverID, model: session.modelOverride,
                                                  effort: session.reasoningEffort)
        return Button {
            options = SessionOptions(session)
            choosingModel = true
        } label: {
            VStack(alignment: .leading, spacing: 1) {
                Text(meta.provider).font(.caption2).foregroundStyle(AppTheme.textMuted)
                Text("\(meta.model) · \(meta.effort)")
            }
            .lineLimit(1).frame(maxWidth: 155)
            .padding(.horizontal, 12).padding(.vertical, 5)
            .background(AppTheme.surfaceSelected, in: Capsule())
        }
        .accessibilityLabel("\(meta.provider)・\(meta.model)・\(meta.effort)")
    }

    private var permissionPill: some View {
        let current = session.permissionMode.flatMap(PermissionMode.init(rawValue:))
        return Menu {
            ForEach(PermissionMode.choices, id: \.self) { mode in
                Button(role: mode == .fullAccess ? .destructive : nil) {
                    var params = SessionUpdateParams(sessionID: session.sessionID)
                    params.updatePermissionMode = true
                    params.permissionMode = mode
                    update(params)
                } label: {
                    if mode == current { Label(mode.label, systemImage: "checkmark") }
                    else { Text(mode.label) }
                }
            }
        } label: {
            Text(current?.label ?? "権限・既定")
                .foregroundStyle(current == .fullAccess ? AppTheme.error : AppTheme.text)
                .padding(8).background(AppTheme.surfaceSelected, in: Capsule())
        }
    }

    private func update(_ params: SessionUpdateParams) {
        run {
            _ = try await store.memberClient().updateSession(params, peerID: peerID)
            await store.refresh(peerID: peerID)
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
        beginAttachment()
        try AttachmentLimit.check(file.data.count)
        let item = try await store.memberClient().stageAttachment(
            sessionID: session.sessionID, fileName: file.name, mimeType: file.mime,
            dataBase64: file.data.base64EncodedString(), peerID: peerID)
        let thumbnail = UIImage(data: file.data)?.preparingThumbnail(of: CGSize(width: 96, height: 96))
        attachments.append(Chip(item: item, resized: file.resized, thumbnail: thumbnail))
    }

    private func submit() async throws {
        let mode = action
        guard mode.canSubmit(prompt, hasAttachments: !attachments.isEmpty) else { return }
        let client = try store.memberClient()
        let inputs = attachments.map { PromptAttachmentInput.staged(attachmentID: $0.id) }
        let submitted = prompt
        try await timeline.submit(submitted) {
            if mode == .steer {
                return try await client.steer(sessionID: session.sessionID, prompt: submitted,
                                              attachments: inputs, peerID: peerID).acceptedSeqID
            }
            return try await client.sendTurn(sessionID: session.sessionID, prompt: submitted,
                                             attachments: inputs, peerID: peerID).acceptedSeqID
        }
        if prompt == submitted { prompt = "" }
        attachments = []
    }
}

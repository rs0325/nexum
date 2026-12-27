import SwiftUI
import PhotosUI
import UniformTypeIdentifiers
import NexumViewerCore

struct ComposerAttachment: Identifiable {
    let item: StagedAttachment
    let thumbnail: UIImage?
    let preview: FilePreview?
    var media: FilePreview.Media? {
        switch preview {
        case .image: .image
        case .video: .video
        default: nil
        }
    }
    var id: String { item.attachmentID }
}

struct SessionComposerView: View {
    let store: PeerDirectoryStore
    let timeline: SessionTimelineStore
    let peerID: String
    let session: ViewerSessionSummary
    let supportsSteer: Bool
    let composing: FocusState<Bool>.Binding
    let beginAttachment: () -> Void
    @Binding var prompt: String
    @Binding var attachments: [ComposerAttachment]
    @State private var choosingPhoto = false
    @State private var choosingModel = false
    @State private var options = SessionOptions()
    @State private var photos: [PhotosPickerItem] = []
    @State private var importing = false
    @State private var composerWidth: CGFloat = 300
    @State private var enlarged: ComposerAttachment?
    @State private var suggestions: [String] = []
    @State private var failure: String?
    @State private var busy = false

    private var action: ComposerAction {
        return .resolve(role: store.role, status: session.status,
                        supportsSteer: supportsSteer)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let failure {
                ViewThatFits(in: .vertical) {
                    Text(failure).fixedSize(horizontal: false, vertical: true)
                    ScrollView { Text(failure) }
                }
                .font(.caption).foregroundStyle(.red)
                .frame(maxHeight: 80, alignment: .topLeading)
            }
            if action == .interruptOnly { Text("このドライバーは途中介入に対応していません。").font(.caption) }
            if action == .disabled { Text("設定からセッションを再起動してください。").font(.caption) }
            if !attachments.isEmpty {
                attachmentBar.clipped()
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
                .lineLimit(1...10)
                .scrollDismissesKeyboard(.never)
                .focused(composing)
                .textFieldStyle(.plain)
                .padding(.vertical, 6)
                .layoutPriority(1)
            HStack(spacing: 8) {
                Menu {
                    Button("写真・動画", systemImage: "photo") {
                        beginAttachment()
                        choosingPhoto = true
                    }
                    Button("ファイル", systemImage: "paperclip") {
                        beginAttachment()
                        importing = true
                    }
                } label: {
                    Image(systemName: "plus.circle")
                        .font(.system(size: 30))
                        .imageScale(.medium)
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel("添付")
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
                    Button {
                        submit()
                    } label: {
                        Image(systemName: action == .steer ? "arrow.turn.up.right" : "arrow.up.circle.fill")
                            .font(.system(size: 34))
                            .imageScale(.medium)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .accessibilityLabel(action == .steer ? "途中介入" : "送信")
                    .disabled(!action.canSubmit(prompt, hasAttachments: !attachments.isEmpty))
                }
            }
            .imageScale(.large)
            .controlSize(.large)
            .buttonStyle(.borderless)
            .frame(minHeight: 44)
            .disabled(busy || !store.connected)
            .contentShape(Rectangle())
            .simultaneousGesture(dismissKeyboardGesture)
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { composerWidth = $0 }
        .padding(10)
        .background(AppTheme.surface, in: RoundedRectangle(cornerRadius: 18))
        .overlay { RoundedRectangle(cornerRadius: 18).stroke(AppTheme.borderStrong) }
        .overlay(alignment: .top) {
            Color.clear.frame(height: 10)
                .contentShape(Rectangle())
                .simultaneousGesture(dismissKeyboardGesture)
                .allowsHitTesting(composing.wrappedValue)
        }
        .padding(.horizontal, 10)
        .photosPicker(isPresented: $choosingPhoto, selection: $photos, matching: .any(of: [.images, .videos]))
        .fullScreenCover(item: $enlarged) { attachment in
            if let preview = attachment.preview { MediaLightbox(preview: preview) { enlarged = nil } }
        }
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
        .onChange(of: photos) { _, selection in
            guard !selection.isEmpty else { return }
            photos = []
            run {
                await stageBatch(selection) { photo in
                    if photo.supportedContentTypes.contains(where: { $0.conforms(to: .movie) }) {
                        guard let video = try await photo.loadTransferable(type: AttachmentStagingHelper.self) else {
                            throw AttachmentStagingHelper.PhotoError.invalidVideo
                        }
                        return video
                    }
                    guard let data = try await photo.loadTransferable(type: Data.self) else {
                        throw AttachmentStagingHelper.PhotoError.invalid
                    }
                    return try await AttachmentStagingHelper.photo(data)
                }
            }
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.data], allowsMultipleSelection: true) { result in
            run { try await stageBatch(result.get(), load: AttachmentStagingHelper.file) }
        }
    }

    private var dismissKeyboardGesture: some Gesture {
        DragGesture(minimumDistance: 12).onChanged { value in
            if composing.wrappedValue && value.translation.height > 24 &&
                value.translation.height > abs(value.translation.width) * 1.2 {
                composing.wrappedValue = false
                KeyboardDismiss.close()
            }
        }
    }

    @ViewBuilder private var attachmentBar: some View {
        let columns = max(1, Int((composerWidth + 8) / (AttachmentTile.side + 8)))
        let rows = (attachments.count + columns - 1) / columns
        let fullHeight = CGFloat(rows) * (AttachmentTile.side + 8) - 8
        let maxHeight = composing.wrappedValue ? AttachmentTile.side : AttachmentTile.side * 2 + 8
        if rows == 1 {
            tiles.frame(height: fullHeight, alignment: .topLeading)
                .contentShape(Rectangle())
                .simultaneousGesture(dismissKeyboardGesture)
        } else if fullHeight <= maxHeight {
            tiles.frame(height: fullHeight, alignment: .topLeading)
        } else {
            ScrollView(.vertical) { tiles }.frame(height: maxHeight)
        }
    }

    private var tiles: some View {
        FlowLayout(spacing: 8) {
            ForEach(attachments) { attachment in
                let item = attachment.item
                ZStack(alignment: .topTrailing) {
                    Button {
                        composing.wrappedValue = false
                        KeyboardDismiss.close()
                        enlarged = attachment
                    } label: {
                        AttachmentTile(name: item.displayName,
                                       kind: FileKind(path: item.displayName, isDirectory: item.kind == .directory),
                                       bytes: Int(exactly: item.byteLength), media: attachment.media,
                                       image: attachment.thumbnail)
                    }
                    .disabled(attachment.preview == nil)
                    Button {
                        attachments.removeAll { $0.id == attachment.id }
                    } label: {
                        Image(systemName: "xmark").font(.caption.bold()).foregroundStyle(.white)
                            .frame(width: 22, height: 22).background(.black.opacity(0.65), in: Circle())
                            .frame(width: 28, height: 28).contentShape(Rectangle())
                    }
                    .accessibilityLabel(item.displayName + " の添付を外す")
                }
                .buttonStyle(.plain)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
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

    private func stageBatch<Item: Sendable>(_ items: [Item], load: (Item) async throws -> AttachmentStagingHelper) async {
        var errors: [String] = []
        for (index, item) in items.enumerated() {
            do { try await stage(load(item)) }
            catch { errors.append("\(index + 1)件目：\(sessionErrorMessage(error))") }
        }
        if !errors.isEmpty {
            failure = "\(errors.count)件の添付に失敗しました。\n" + errors.joined(separator: "\n")
        }
    }

    private func stage(_ file: AttachmentStagingHelper) async throws {
        beginAttachment()
        try AttachmentLimit.check(file.data.count)
        let item = try await store.memberClient().stageAttachment(
            sessionID: session.sessionID, fileName: file.name, mimeType: file.mime,
            dataBase64: file.data.base64EncodedString(), peerID: peerID)
        let thumbnail: UIImage?
        let preview: FilePreview?
        if FilePreview.media(path: file.name, mimeType: file.mime) == .video {
            thumbnail = await file.videoThumbnail()
            preview = .video(file.data, extensionName: file.videoExtension)
        } else if let image = UIImage(data: file.data) {
            thumbnail = image.preparingThumbnail(of: CGSize(width: 576, height: 576))
            preview = .image(file.data)
        } else {
            thumbnail = nil
            preview = nil
        }
        attachments.append(ComposerAttachment(item: item, thumbnail: thumbnail, preview: preview))
    }

    private func submit() {
        let mode = action
        guard !busy, store.connected, mode.canSubmit(prompt, hasAttachments: !attachments.isEmpty) else { return }
        let inputs = attachments.map { PromptAttachmentInput.staged(attachmentID: $0.id) }
        let submitted = prompt
        run {
            let client = try store.memberClient()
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
}

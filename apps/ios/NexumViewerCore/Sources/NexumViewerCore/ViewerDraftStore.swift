import Foundation
import Observation

/// PC に登録済みの添付を再送するための情報。
public struct PersistedAttachmentDraft: Codable, Hashable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let path: String
    public let kind: PromptAttachmentKind
    public let byteLength: UInt64
    public let mimeType: String?

    public init(_ attachment: StagedAttachment) {
        id = attachment.attachmentID
        name = attachment.displayName
        path = attachment.stagedPath
        kind = attachment.kind
        byteLength = attachment.byteLength
        mimeType = attachment.mimeType
    }
}

public struct SessionDraft: Codable, Equatable, Sendable {
    public var text: String
    public var attachments: [PersistedAttachmentDraft]
    public var updatedAtMs: Int64
}

public struct QuestionChoiceSignature: Codable, Equatable, Sendable {
    public let prompt: String
    public let options: [String]

    public init(prompt: String, options: [String]) {
        self.prompt = prompt
        self.options = options
    }
}

public struct AttentionDraft: Codable, Equatable, Sendable {
    public var selectedOptionID: String? = nil
    public var selected: [Int: [Int]] = [:]
    public var other: [Int: String] = [:]
    public var questionSignatures: [QuestionChoiceSignature] = []
    public var updatedAtMs: Int64 = 0

    public init() {}

    fileprivate var isEmpty: Bool { selectedOptionID == nil && selected.isEmpty && other.isEmpty }
}

@MainActor @Observable
public final class ViewerDraftStore {
    static let byteLimit = 5 * 1024 * 1024
    static let retentionMs: Int64 = 30 * 24 * 60 * 60 * 1_000

    private struct Snapshot: Codable, Equatable {
        var sessions: [PeerSessionID: SessionDraft] = [:]
        var attentions: [PendingAttention.ID: AttentionDraft] = [:]
    }

    /// メディアのプレビューはアプリの実行中だけ保持する。
    public struct AttachmentPreview {
        public let media: FilePreview
        public let thumbnail: Data?

        public init(media: FilePreview, thumbnail: Data?) {
            self.media = media
            self.thumbnail = thumbnail
        }
    }

    public var activeSessionKey: PeerSessionID?
    public private(set) var scopeID: UUID?
    public private(set) var storageMessage: String?
    private var snapshot = Snapshot()
    private var previews: [PeerSessionID: [String: AttachmentPreview]] = [:]
    private let directory: URL?
    private let now: () -> Int64
    private let debounceNanoseconds: UInt64
    private var file: URL?

    @ObservationIgnored private var writeGeneration: UInt64 = 0
    @ObservationIgnored private(set) var pendingWrite: Task<Void, Never>?
    @ObservationIgnored private var needsWrite = false

    public init(storageDirectory: URL? = nil,
                now: @escaping () -> Int64 = { Int64(Date().timeIntervalSince1970 * 1_000) },
                debounceNanoseconds: UInt64 = 300_000_000) {
        directory = storageDirectory ?? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first?.appendingPathComponent("viewer-drafts", isDirectory: true)
        self.now = now
        self.debounceNanoseconds = debounceNanoseconds
    }

    /// スコープ切替前に保存し、切替先の下書きだけを読み込む。
    public func configure(groupID: String, selfPeerID: String) {
        let hash = PeerTransportPolicy.sha256("\(groupID.utf8.count):\(groupID)\(selfPeerID)")
        let url = directory?.appendingPathComponent("drafts-\(hash).json")
        guard scopeID == nil || file != url else { return }
        flushNow()
        scopeID = UUID()
        storageMessage = nil
        activeSessionKey = nil
        previews = [:]
        file = url
        snapshot = Snapshot()
        needsWrite = false
        if let url, let data = try? Data(contentsOf: url),
           let saved = try? JSONDecoder().decode(Snapshot.self, from: data) {
            snapshot = saved
            needsWrite = true
            flushNow()
        }
    }

    public func sessionDraft(key: PeerSessionID) -> SessionDraft? { snapshot.sessions[key] }

    public func setSessionText(_ text: String, key: PeerSessionID) {
        guard scopeID != nil, (sessionDraft(key: key)?.text ?? "") != text else { return }
        updateSession(key) { $0.text = text }
    }

    public func appendAttachment(_ attachment: PersistedAttachmentDraft, preview: AttachmentPreview?, key: PeerSessionID) {
        guard scopeID != nil else { return }
        if let preview { previews[key, default: [:]][attachment.id] = preview }
        updateSession(key) { $0.attachments.append(attachment) }
    }

    public func attachmentPreview(id: String, key: PeerSessionID) -> AttachmentPreview? { previews[key]?[id] }

    public func removeAttachment(id: String, key: PeerSessionID) {
        guard sessionDraft(key: key)?.attachments.contains(where: { $0.id == id }) == true else { return }
        previews[key]?[id] = nil
        updateSession(key) { $0.attachments.removeAll { $0.id == id } }
        flushNow()
    }

    /// 送信後に変わった本文と、新しく添付したファイルを残す。
    public func clearSubmittedSessionDraft(key: PeerSessionID, submittedText: String, submittedAttachmentIDs: Set<String>) {
        guard snapshot.sessions[key] != nil else { return }
        for id in submittedAttachmentIDs { previews[key]?[id] = nil }
        updateSession(key) {
            if $0.text == submittedText { $0.text = "" }
            $0.attachments.removeAll { submittedAttachmentIDs.contains($0.id) }
        }
        flushNow()
    }

    public func removeSessionDraft(key: PeerSessionID) {
        previews[key] = nil
        guard snapshot.sessions.removeValue(forKey: key) != nil else { return }
        needsWrite = true
        flushNow()
    }

    public func attentionDraft(id: PendingAttention.ID) -> AttentionDraft? { snapshot.attentions[id] }

    /// 通常回答のうち、現在の質問に対応する入力だけを保持する。
    func editAttentionDraft(id: PendingAttention.ID, optionIDs: Set<String>, questions: [QuestionChoiceSignature],
                            edit: (inout AttentionDraft) -> Void) {
        guard scopeID != nil else { return }
        var draft = snapshot.attentions[id] ?? AttentionDraft()
        draft = Self.reconcileAttentionDraft(draft, optionIDs: optionIDs, questions: questions)
        edit(&draft)
        draft.other = draft.other.filter { !$0.value.isEmpty }
        draft.selected = draft.selected.filter { !$0.value.isEmpty }
        if draft.isEmpty {
            removeAttentionDraft(id: id)
        } else if snapshot.attentions[id] != draft {
            draft.updatedAtMs = now()
            snapshot.attentions[id] = draft
            scheduleWrite()
        }
    }

    func reconcileStoredAttentionDraft(id: PendingAttention.ID, optionIDs: Set<String>, questions: [QuestionChoiceSignature]) {
        guard let draft = snapshot.attentions[id] else { return }
        let updated = Self.reconcileAttentionDraft(draft, optionIDs: optionIDs, questions: questions)
        guard updated != draft else { return }
        snapshot.attentions[id] = updated.isEmpty ? nil : updated
        needsWrite = true
        flushNow()
    }

    public func removeAttentionDraft(id: PendingAttention.ID) {
        guard snapshot.attentions.removeValue(forKey: id) != nil else { return }
        needsWrite = true
        flushNow()
    }

    /// 質問文と選択肢を照合し、変更後も一意に特定できる回答を引き継ぐ。
    public nonisolated static func reconcileAttentionDraft(_ draft: AttentionDraft, optionIDs: Set<String>,
                                               questions: [QuestionChoiceSignature]) -> AttentionDraft {
        var result = draft
        if let id = result.selectedOptionID, !optionIDs.contains(id) { result.selectedOptionID = nil }
        guard draft.questionSignatures != questions else { return result }

        result.selected = [:]
        result.other = [:]
        result.questionSignatures = questions
        for (index, question) in questions.enumerated() {
            let matches = draft.questionSignatures.indices.filter { draft.questionSignatures[$0].prompt == question.prompt }
            guard matches.count == 1, let oldIndex = matches.first,
                  questions.filter({ $0.prompt == question.prompt }).count == 1 else { continue }
            result.other[index] = draft.other[oldIndex]
            let oldOptions = draft.questionSignatures[oldIndex].options
            let selected = (draft.selected[oldIndex] ?? []).compactMap { old -> Int? in
                guard oldOptions.indices.contains(old) else { return nil }
                let label = oldOptions[old]
                let matches = question.options.indices.filter { question.options[$0] == label }
                guard oldOptions.filter({ $0 == label }).count == 1, matches.count == 1 else { return nil }
                return matches.first
            }
            if !selected.isEmpty { result.selected[index] = selected }
        }
        return result
    }

    /// 保留中の保存を取り消し、現在のスコープのメモリと保存ファイルを消去する。
    public func clearAllAndDeleteStorage() {
        cancelWrite()
        scopeID = nil
        activeSessionKey = nil
        snapshot = Snapshot()
        previews = [:]
        needsWrite = false
        storageMessage = nil
        if let file {
            do { try deleteFile(file) }
            catch { storageMessage = "端末の下書きを削除できませんでした。" }
        }
        file = nil
    }

    private func updateSession(_ key: PeerSessionID, edit: (inout SessionDraft) -> Void) {
        var draft = snapshot.sessions[key] ?? SessionDraft(text: "", attachments: [], updatedAtMs: 0)
        edit(&draft)
        draft.updatedAtMs = now()
        snapshot.sessions[key] = draft.text.isEmpty && draft.attachments.isEmpty ? nil : draft
        if snapshot.sessions[key] == nil { previews[key] = nil }
        scheduleWrite()
    }

    private func scheduleWrite() {
        cancelWrite()
        needsWrite = true
        let generation = writeGeneration
        let delay = debounceNanoseconds
        pendingWrite = Task { [weak self] in
            do { try await Task.sleep(nanoseconds: delay) } catch { return }
            guard let self, self.writeGeneration == generation else { return }
            self.flushNow()
        }
    }

    private func cancelWrite() {
        writeGeneration &+= 1
        pendingWrite?.cancel()
        pendingWrite = nil
    }

    /// MainActor 上で同期的に保存し、削除と書き込みが交差しないようにする。
    public func flushNow() {
        cancelWrite()
        guard needsWrite else { return }
        guard let file else {
            storageMessage = "端末に下書きを保存できませんでした。"
            return
        }
        do {
            let data = try pruneAndEncode()
            if let data {
                var directory = file.deletingLastPathComponent()
                try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
                var values = URLResourceValues()
                values.isExcludedFromBackup = true
                try directory.setResourceValues(values)
                #if os(iOS)
                try data.write(to: file, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
                #else
                try data.write(to: file, options: .atomic)
                #endif
                var saved = file
                try saved.setResourceValues(values)
            } else {
                try deleteFile(file)
            }
            needsWrite = false
        } catch {
            storageMessage = "端末に下書きを保存できませんでした。"
        }
    }

    private func deleteFile(_ file: URL) throws {
        do { try FileManager.default.removeItem(at: file) }
        catch let error as CocoaError where error.code == .fileNoSuchFile {}
    }

    private enum DraftKey {
        case session(PeerSessionID), attention(PendingAttention.ID)

        func remove(from snapshot: inout Snapshot) {
            switch self {
            case .session(let key): snapshot.sessions[key] = nil
            case .attention(let id): snapshot.attentions[id] = nil
            }
        }
    }

    private func pruneAndEncode() throws -> Data? {
        let cutoff = now() - Self.retentionMs
        var saved = snapshot
        saved.sessions = saved.sessions.filter { $0.value.updatedAtMs >= cutoff }
        saved.attentions = saved.attentions.filter { $0.value.updatedAtMs >= cutoff }
        let encoder = JSONEncoder()
        var data = try encoder.encode(saved)
        storageMessage = nil
        var memoryOnly: SessionDraft?
        if data.count > Self.byteLimit, let key = activeSessionKey, let active = saved.sessions[key],
           try encoder.encode(Snapshot(sessions: [key: active])).count > Self.byteLimit {
            memoryOnly = saved.sessions.removeValue(forKey: key)
            data = try encoder.encode(saved)
            storageMessage = "入力が下書きの保存上限を超えています。アプリを終了する前に内容を控えてください。"
        }
        if data.count > Self.byteLimit {
            let order = (saved.sessions.compactMap { key, draft -> (DraftKey, Int64)? in
                key == activeSessionKey ? nil : (.session(key), draft.updatedAtMs)
            } + saved.attentions.map { (DraftKey.attention($0.key), $0.value.updatedAtMs) })
                .sorted { $0.1 < $1.1 }
            // 上限に収まる最小の削除件数を探す。
            var lower = 1
            var upper = order.count
            while lower < upper {
                let middle = lower + (upper - lower) / 2
                var candidate = saved
                for (key, _) in order.prefix(middle) { key.remove(from: &candidate) }
                if try encoder.encode(candidate).count <= Self.byteLimit { upper = middle }
                else { lower = middle + 1 }
            }
            for (key, _) in order.prefix(lower) { key.remove(from: &saved) }
            data = try encoder.encode(saved)
            if storageMessage == nil { storageMessage = "保存容量の上限に達したため、古い下書きを削除しました。" }
        }
        let empty = saved.sessions.isEmpty && saved.attentions.isEmpty
        if let key = activeSessionKey, let memoryOnly { saved.sessions[key] = memoryOnly }
        if saved != snapshot { snapshot = saved }
        previews = previews.filter { saved.sessions[$0.key] != nil }
        return empty ? nil : data
    }
}

import Foundation
import XCTest
@testable import NexumViewerCore

@MainActor
final class ViewerDraftStoreTests: XCTestCase {
    private let session = PeerSessionID(peerID: "pc", sessionID: "s")
    private let attention = PendingAttention.ID(peerID: "pc", attentionID: "a")
    private let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    private func makeStore(groupID: String = "group", now: @escaping () -> Int64 = { 10_000 },
                           delay: UInt64 = 300_000_000) -> ViewerDraftStore {
        addTeardownBlock { [directory] in try? FileManager.default.removeItem(at: directory) }
        let store = ViewerDraftStore(storageDirectory: directory, now: now, debounceNanoseconds: delay)
        store.configure(groupID: groupID, selfPeerID: "viewer")
        return store
    }

    private func files() -> [URL] {
        (try? FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)) ?? []
    }

    private func attachment(_ id: String) throws -> PersistedAttachmentDraft {
        let json = #"{"attachment_id":"\#(id)","display_name":"photo.png","staged_path":"staged/photo.png","kind":"text_file","mime_type":"image/png","byte_length":128}"#
        return PersistedAttachmentDraft(try JSONDecoder().decode(StagedAttachment.self, from: Data(json.utf8)))
    }

    func testRestoresSessionAndInboxWithoutMediaBytes() throws {
        let store = makeStore()
        let uploaded = try attachment("up")
        let bytes = Data([1, 3, 5, 7])
        store.setSessionText("下書き", key: session)
        store.appendAttachment(uploaded, preview: .init(media: .image(bytes), thumbnail: bytes), key: session)
        let single = PendingAttention.ID(peerID: "other-pc", attentionID: "a")
        store.editAttentionDraft(id: single, optionIDs: ["yes"], questions: []) { $0.selectedOptionID = "yes" }
        let questions = [QuestionChoiceSignature(prompt: "対象は？", options: ["A", "B"])]
        store.editAttentionDraft(id: attention, optionIDs: [], questions: questions) {
            $0.selected = [0: [0, 1]]
            $0.other = [0: "補足"]
        }
        store.flushNow()

        let json = try Data(contentsOf: XCTUnwrap(files().first))
        XCTAssertFalse(String(decoding: json, as: UTF8.self).contains(bytes.base64EncodedString()))
        XCTAssertEqual(store.attachmentPreview(id: uploaded.id, key: session)?.media, .image(bytes))
        let restored = makeStore()
        XCTAssertEqual(restored.sessionDraft(key: session)?.text, "下書き")
        XCTAssertEqual(restored.sessionDraft(key: session)?.attachments, [uploaded])
        XCTAssertNil(restored.attachmentPreview(id: uploaded.id, key: session))
        XCTAssertEqual(restored.attentionDraft(id: single)?.selectedOptionID, "yes")
        XCTAssertEqual(restored.attentionDraft(id: attention)?.questionSignatures, questions)
        XCTAssertEqual(restored.attentionDraft(id: attention)?.selected, [0: [0, 1]])
        XCTAssertEqual(restored.attentionDraft(id: attention)?.other, [0: "補足"])
    }

    func testDebounceAndImmediateFlush() async throws {
        let store = makeStore(delay: 20_000_000)
        store.setSessionText("最初", key: session)
        let first = try XCTUnwrap(store.pendingWrite)
        store.setSessionText("更新後", key: session)
        let latest = try XCTUnwrap(store.pendingWrite)
        XCTAssertTrue(first.isCancelled)
        XCTAssertTrue(files().isEmpty)
        await latest.value
        XCTAssertEqual(makeStore().sessionDraft(key: session)?.text, "更新後")

        store.setSessionText("アプリ切替直前", key: session)
        store.flushNow()
        XCTAssertEqual(makeStore().sessionDraft(key: session)?.text, "アプリ切替直前")
    }

    func testPendingWritesCannotRestoreClearedDrafts() async throws {
        let store = makeStore(delay: 20_000_000)
        store.setSessionText("保存済み", key: session)
        store.flushNow()
        XCTAssertEqual(makeStore().sessionDraft(key: session)?.text, "保存済み")
        store.setSessionText("削除前の編集", key: session)
        let beforeDeletion = try XCTUnwrap(store.pendingWrite)
        store.removeSessionDraft(key: session)
        await beforeDeletion.value
        XCTAssertNil(makeStore().sessionDraft(key: session))

        store.setSessionText("送信前", key: session)
        store.flushNow()
        store.setSessionText("送信内容", key: session)
        let beforeSubmission = try XCTUnwrap(store.pendingWrite)
        store.clearSubmittedSessionDraft(key: session, submittedText: "送信内容", submittedAttachmentIDs: [])
        await beforeSubmission.value
        XCTAssertNil(makeStore().sessionDraft(key: session))

        store.editAttentionDraft(id: attention, optionIDs: ["a"], questions: []) { $0.selectedOptionID = "a" }
        store.flushNow()
        store.editAttentionDraft(id: attention, optionIDs: ["b"], questions: []) { $0.selectedOptionID = "b" }
        let beforeResponse = try XCTUnwrap(store.pendingWrite)
        store.removeAttentionDraft(id: attention)
        await beforeResponse.value
        XCTAssertNil(makeStore().attentionDraft(id: attention))

        store.setSessionText("離脱前", key: session)
        store.flushNow()
        store.setSessionText("離脱直前", key: session)
        let beforeLeave = try XCTUnwrap(store.pendingWrite)
        store.clearAllAndDeleteStorage()
        store.configure(groupID: "other", selfPeerID: "viewer")
        store.setSessionText("切替後", key: session)
        let afterSwitch = try XCTUnwrap(store.pendingWrite)
        await beforeLeave.value
        await afterSwitch.value
        XCTAssertNil(makeStore().sessionDraft(key: session))
        XCTAssertEqual(files().count, 1)
        XCTAssertEqual(makeStore(groupID: "other").sessionDraft(key: session)?.text, "切替後")
    }

    func testSubmissionClearsOnlySubmittedContent() throws {
        let store = makeStore()
        let sent = try attachment("sent")
        let added = try attachment("added")
        store.setSessionText("送信前", key: session)
        store.appendAttachment(sent, preview: nil, key: session)
        store.setSessionText("送信前＋追記", key: session)
        store.appendAttachment(added, preview: nil, key: session)
        store.clearSubmittedSessionDraft(key: session, submittedText: "送信前", submittedAttachmentIDs: [sent.id])

        let draft = makeStore().sessionDraft(key: session)
        XCTAssertEqual(draft?.text, "送信前＋追記")
        XCTAssertEqual(draft?.attachments, [added])
        store.clearSubmittedSessionDraft(key: session, submittedText: "送信前＋追記", submittedAttachmentIDs: [])
        XCTAssertEqual(store.sessionDraft(key: session)?.text, "")
        XCTAssertEqual(store.sessionDraft(key: session)?.attachments, [added])
        store.clearSubmittedSessionDraft(key: session, submittedText: "", submittedAttachmentIDs: [added.id])
        XCTAssertNil(store.sessionDraft(key: session))
    }

    func testCapacityEvictsOldestAcrossSessionAndInboxProtectingActiveSession() throws {
        var now: Int64 = 1
        let store = makeStore(now: { now })
        let large = String(repeating: "a", count: 2_000_000)
        let old = PeerSessionID(peerID: "other-pc", sessionID: "s")
        let recent = PeerSessionID(peerID: "pc", sessionID: "new")
        store.activeSessionKey = session
        store.setSessionText(large, key: session)
        now += 1
        store.editAttentionDraft(id: attention, optionIDs: [], questions: [.init(prompt: "質問", options: [])]) {
            $0.other[0] = large
        }
        now += 1
        store.setSessionText(large, key: old)
        now += 1
        store.setSessionText(large, key: recent)
        store.flushNow()

        XCTAssertNil(store.sessionDraft(key: old))
        XCTAssertNil(store.attentionDraft(id: attention))
        XCTAssertEqual(store.sessionDraft(key: session)?.text, large)
        XCTAssertEqual(makeStore().sessionDraft(key: recent)?.text, large)
        let file = try XCTUnwrap(files().first)
        XCTAssertLessThanOrEqual(try Data(contentsOf: file).count, ViewerDraftStore.byteLimit)
    }

    func testActiveDraftLargerThanDiskLimitRemainsWholeInMemory() {
        let store = makeStore()
        let long = String(repeating: "x", count: ViewerDraftStore.byteLimit)
        store.activeSessionKey = session
        store.setSessionText(long, key: session)
        store.flushNow()

        XCTAssertEqual(store.sessionDraft(key: session)?.text, long)
        XCTAssertNotNil(store.storageMessage)
        XCTAssertNil(makeStore().sessionDraft(key: session))
    }

    func testRetentionPrunesOnLoadAndSave() {
        var now: Int64 = 1
        let store = makeStore(now: { now })
        store.setSessionText("期限切れ", key: session)
        store.editAttentionDraft(id: attention, optionIDs: ["yes"], questions: []) { $0.selectedOptionID = "yes" }
        now += ViewerDraftStore.retentionMs
        let recent = PeerSessionID(peerID: "pc", sessionID: "new")
        store.setSessionText("有効", key: recent)
        store.flushNow()
        XCTAssertNotNil(store.sessionDraft(key: session))
        now += 1
        let restored = makeStore(now: { now })
        XCTAssertNil(restored.sessionDraft(key: session))
        XCTAssertNil(restored.attentionDraft(id: attention))
        XCTAssertEqual(restored.sessionDraft(key: recent)?.text, "有効")

        store.setSessionText("更新", key: recent)
        store.flushNow()
        XCTAssertNil(store.sessionDraft(key: session))
        XCTAssertNil(store.attentionDraft(id: attention))
    }

    func testReconcileByOptionIDQuestionAndOptionLabel() {
        let store = makeStore()
        let before = [
            QuestionChoiceSignature(prompt: "色", options: ["赤", "青", "緑", "白"]),
            QuestionChoiceSignature(prompt: "数", options: ["一", "二"]),
            QuestionChoiceSignature(prompt: "形", options: ["丸"])
        ]
        let after = [
            QuestionChoiceSignature(prompt: "数", options: ["二", "一"]),
            QuestionChoiceSignature(prompt: "色", options: ["青", "青", "赤", "黄"]),
            QuestionChoiceSignature(prompt: "大きさ", options: ["小"])
        ]
        store.editAttentionDraft(id: attention, optionIDs: [], questions: before) {
            $0.selected = [0: [0, 1, 2], 1: [1], 2: [0]]
            $0.other = [0: "その他の色", 2: "旧質問への回答"]
        }
        let original = store.attentionDraft(id: attention)
        store.reconcileStoredAttentionDraft(id: attention, optionIDs: [], questions: before)
        XCTAssertEqual(store.attentionDraft(id: attention), original)
        store.reconcileStoredAttentionDraft(id: attention, optionIDs: [], questions: after)
        XCTAssertEqual(store.attentionDraft(id: attention)?.selected, [0: [0], 1: [2]])
        XCTAssertEqual(store.attentionDraft(id: attention)?.other, [1: "その他の色"])
        XCTAssertEqual(store.attentionDraft(id: attention)?.updatedAtMs, original?.updatedAtMs)

        let single = PendingAttention.ID(peerID: "pc", attentionID: "single")
        store.editAttentionDraft(id: single, optionIDs: ["yes", "no"], questions: []) { $0.selectedOptionID = "yes" }
        store.reconcileStoredAttentionDraft(id: single, optionIDs: ["yes", "later"], questions: [])
        XCTAssertEqual(store.attentionDraft(id: single)?.selectedOptionID, "yes")
        store.reconcileStoredAttentionDraft(id: single, optionIDs: ["later"], questions: [])
        XCTAssertNil(store.attentionDraft(id: single))
    }

    func testScopeIsolationAndCorruptJSONRecovery() throws {
        let store = makeStore()
        store.setSessionText("元のスコープ", key: session)
        store.configure(groupID: "group", selfPeerID: "another/viewer")
        XCTAssertNil(store.sessionDraft(key: session))
        store.setSessionText("別の端末", key: session)
        store.configure(groupID: "../other", selfPeerID: "another/viewer")
        XCTAssertNil(store.sessionDraft(key: session))
        store.setSessionText("別のグループ", key: session)
        store.configure(groupID: "group", selfPeerID: "viewer")
        XCTAssertEqual(store.sessionDraft(key: session)?.text, "元のスコープ")
        XCTAssertEqual(files().count, 3)

        for file in files() { try Data("{".utf8).write(to: file) }
        let restored = makeStore()
        XCTAssertNil(restored.sessionDraft(key: session))
        restored.setSessionText("復旧後", key: session)
        restored.flushNow()
        XCTAssertEqual(makeStore().sessionDraft(key: session)?.text, "復旧後")
    }
}

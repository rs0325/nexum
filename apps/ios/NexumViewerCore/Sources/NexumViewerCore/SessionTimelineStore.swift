import Foundation
import Observation

public struct TimelineAttachment: Equatable {
    public let name: String
    public let path: String?
    public let kind: FileKind?
    public let byteLength: Int?
    public let mimeType: String?

    public var media: FilePreview.Media? {
        guard kind != .directory else { return nil }
        return FilePreview.media(path: name, mimeType: mimeType)
            ?? path.flatMap { FilePreview.media(path: $0) }
            ?? (kind == .image ? .image : nil)
    }
}

public struct TimelineTool: Equatable {
    public enum Status: String, Codable, Sendable { case running, completed, error }
    public let callID: String
    public let arguments: String
    public fileprivate(set) var status = Status.running
    public fileprivate(set) var output = ""

    public var summary: String {
        let line = arguments.prefix(512).split(whereSeparator: \.isWhitespace).joined(separator: " ")
        return line.count > 100 ? String(line.prefix(99)) + "…" : line
    }
}

public struct TimelineItem: Identifiable, Equatable {
    public enum Kind: String, Codable, Sendable { case user, assistant, thought, tool, notice, error }
    public let id: String
    public let kind: Kind
    public let turnID: String?
    public fileprivate(set) var text: String
    public fileprivate(set) var streaming = false
    public fileprivate(set) var attachments: [TimelineAttachment] = []
    public fileprivate(set) var tool: TimelineTool?
    public fileprivate(set) var createdAtMs: Int64?
    public var isWork: Bool { kind == .thought || kind == .tool }
}

/// 同一ターンで連続する作業経過を一行にまとめる。
public struct TimelineRow: Identifiable {
    public let items: ArraySlice<TimelineItem>
    public var first: TimelineItem { items[items.startIndex] }
    public var id: String { first.id }
}

@MainActor @Observable
public final class SessionTimelineStore {
    public private(set) var items: [TimelineItem] = []
    public private(set) var rows: [TimelineRow] = []
    public private(set) var isLoading = false
    public private(set) var isLoadingOlder = false
    public private(set) var isResyncing = false
    public private(set) var error: String?
    public private(set) var revision = 0
    public private(set) var pendingPrompt: String?
    private var pendingSequence: UInt64?
    private(set) var sending = false

    /// 仮表示は履歴の外に置き、応答より先に配信されたメッセージも照合する。
    /// send は送信または途中介入で受理されたユーザーメッセージの accepted_seq_id を返す。
    public func submit(_ preview: String, send: () async throws -> UInt64) async throws {
        guard !sending else { throw PeerClientError.invalidResponse }
        onSubmit()
        sending = true
        pendingPrompt = preview
        defer {
            sending = false
            pendingPrompt = nil
            pendingSequence = nil
        }
        pendingSequence = try await send()
        if !receivedPending { await refresh() }
    }

    private var receivedPending: Bool {
        guard let pendingSequence else { return false }
        return pendingSequence <= (syncedSeqID ?? 0) || live.contains { $0.seqID == pendingSequence }
    }

    public var hasMore: Bool { before != nil }
    public var isEmpty: Bool { items.isEmpty && !isLoading && error == nil }

    let peerID: String
    private let sessionID: String
    private let fetch: @MainActor (UInt64?, UInt64?) async throws -> ViewerSessionEventsResult
    private struct LiveEvent: Equatable {
        let seqID: UInt64?
        let event: PeerJSON
    }
    private static let maxOlderChunkAttempts = 8
    private var before: UInt64?
    private var history: [ViewerAgentEvent] = []
    private var restoredBase: [TimelineItem] = []
    private var restoredSeqID: UInt64?
    private var live: [LiveEvent] = []
    private var syncedSeqID: UInt64?
    private var lastLiveSeqID: UInt64?
    private var stagedSeqID: UInt64?
    private struct CallKey: Hashable {
        let turn: String?
        let call: String
    }
    private var calls: [CallKey: Int] = [:]
    private var streamingIndices: [Int] = []
    private var loaded = false
    private var restoredDisplay = false
    private var invalidated = false
    private var savedServerUpdatedAtMs: Int64 = .min
    private let serverUpdatedAtMs: @MainActor () -> Int64
    private var writeSnapshot: (@MainActor (CachedTimelineSnapshot) -> Void)?
    private let onSubmit: @MainActor () -> Void
    private let onSynced: @MainActor () -> Void
    private let currentEpoch: @MainActor () -> UInt64?
    private let retryNanoseconds: [UInt64]
    @ObservationIgnored private var refreshTask: (epoch: UInt64, task: Task<Void, Never>)?
    @ObservationIgnored private var olderTask: Task<Void, Never>?
    private var syncGeneration: UInt64 = 0

    init(peerID: String, sessionID: String, currentEpoch: @escaping @MainActor () -> UInt64? = { 0 },
         retryNanoseconds: [UInt64] = [600_000_000, 1_500_000_000],
         snapshot: CachedTimelineSnapshot? = nil,
         serverUpdatedAtMs: @escaping @MainActor () -> Int64 = { .min },
         writeSnapshot: (@MainActor (CachedTimelineSnapshot) -> Void)? = nil,
         onSubmit: @escaping @MainActor () -> Void = {},
         onSynced: @escaping @MainActor () -> Void = {},
         fetch: @escaping @MainActor (UInt64?, UInt64?) async throws -> ViewerSessionEventsResult) {
        self.peerID = peerID
        self.sessionID = sessionID
        self.currentEpoch = currentEpoch
        self.retryNanoseconds = Array(retryNanoseconds.prefix(2))
        self.fetch = fetch
        self.serverUpdatedAtMs = serverUpdatedAtMs
        self.onSubmit = onSubmit
        self.onSynced = onSynced
        attachCache(snapshot: snapshot, write: writeSnapshot)
    }

    func attachCache(snapshot: CachedTimelineSnapshot?, write: (@MainActor (CachedTimelineSnapshot) -> Void)?) {
        writeSnapshot = write
        if let snapshot {
            items = snapshot.items.map(Self.restoreItem)
            restoredDisplay = !items.isEmpty
            if snapshot.isCompleteTail, let seq = snapshot.syncedAfterSeqID, seq > 0 {
                syncedSeqID = UInt64(seq)
                if snapshot.hasMore { before = snapshot.beforeSeqID.flatMap { UInt64(exactly: $0) } }
                restoredBase = items
                restoredSeqID = syncedSeqID
                savedServerUpdatedAtMs = snapshot.serverUpdatedAtMs
                loaded = true
                indexRestoredItems(from: 0)
            }
            updateRows()
        }
    }

    /// 最後に保存を確認したイベント以降を取り直す。取得中は同じ処理の完了を待つ。
    public func refresh() async {
        guard !Task.isCancelled else { return }
        if let refreshTask, refreshTask.epoch == currentEpoch(), !refreshTask.task.isCancelled {
            await refreshTask.task.value
            return
        }
        guard let task = startRefresh() else { return }
        await withTaskCancellationHandler {
            await task.value
        } onCancel: {
            task.cancel()
        }
    }

    @discardableResult
    func startRefresh(priority: TaskPriority? = nil) -> Task<Void, Never>? {
        guard !invalidated, let epoch = currentEpoch() else { return nil }
        if let refreshTask {
            if refreshTask.epoch == epoch, !refreshTask.task.isCancelled { return refreshTask.task }
            cancelSync()
        }
        let generation = syncGeneration
        let older = olderTask
        let task = Task(priority: priority) { @MainActor in
            defer {
                if self.syncGeneration == generation {
                    self.refreshTask = nil
                    self.isLoading = false
                    self.isResyncing = false
                }
            }
            await older?.value
            guard self.canApply(epoch) else { return }
            self.isLoading = !self.loaded && self.items.isEmpty
            self.isResyncing = !self.isLoading
            var retries = self.retryNanoseconds.makeIterator()
            while self.canApply(epoch) {
                do {
                    try await self.load(older: false, epoch: epoch)
                    self.onSynced()
                    return
                } catch {
                    guard self.canApply(epoch), !(error is CancellationError) else { return }
                    guard Self.isRetryable(error), let delay = retries.next() else {
                        self.error = "会話を更新できませんでした。"
                        return
                    }
                    do { try await Task.sleep(nanoseconds: delay) }
                    catch { return }
                }
            }
        }
        refreshTask = (epoch, task)
        return task
    }

    func cancelSync() {
        syncGeneration &+= 1
        refreshTask?.task.cancel()
        olderTask?.cancel()
        refreshTask = nil
        olderTask = nil
        isLoading = false
        isResyncing = false
        isLoadingOlder = false
    }

    func invalidate() {
        cancelSync()
        invalidated = true
        writeSnapshot = nil
        items.removeAll()
        rows.removeAll()
        history.removeAll()
        live.removeAll()
        restoredBase.removeAll()
        calls.removeAll()
        streamingIndices.removeAll()
        before = nil
        pendingPrompt = nil
    }

    func saveForBackground() {
        if !items.isEmpty, stagedSeqID != nil || (!live.isEmpty && (loaded || !restoredDisplay)) {
            saveSnapshot(complete: false)
        }
    }

    /// 既読範囲の直前のチャンクを追加する。取得中の重複要求は無視する。
    public func loadOlder() async {
        guard !invalidated, hasMore, olderTask == nil, refreshTask == nil, !Task.isCancelled,
              let epoch = currentEpoch() else { return }
        let generation = syncGeneration
        isLoadingOlder = true
        let task = Task { @MainActor in
            defer {
                if self.syncGeneration == generation {
                    self.olderTask = nil
                    self.isLoadingOlder = false
                }
            }
            do { try await self.load(older: true, epoch: epoch) }
            catch {
                if self.canApply(epoch), !(error is CancellationError) {
                    self.error = "過去の会話を取得できませんでした。"
                }
            }
        }
        olderTask = task
        await withTaskCancellationHandler {
            await task.value
        } onCancel: {
            task.cancel()
        }
    }

    private func canApply(_ epoch: UInt64) -> Bool {
        !invalidated && !Task.isCancelled && currentEpoch() == epoch
    }

    private static func isRetryable(_ error: any Error) -> Bool {
        switch error {
        case PeerClientError.disconnected, PeerClientError.rpcTimeout:
            true
        case PeerClientError.rpcFailure(let failure):
            failure.code == "peer_unavailable"
        case let url as URLError:
            [.timedOut, .networkConnectionLost, .notConnectedToInternet, .cannotConnectToHost].contains(url.code)
        default:
            false
        }
    }

    private func fetchPage(_ before: UInt64?, _ after: UInt64?, epoch: UInt64) async throws -> ViewerSessionEventsResult {
        guard canApply(epoch) else { throw CancellationError() }
        let page = try await fetch(before, after)
        guard canApply(epoch) else { throw CancellationError() }
        return page
    }

    private func load(older: Bool, epoch: UInt64) async throws {
        guard canApply(epoch) else { throw CancellationError() }
        error = nil
        let start = live.count
        var cursor: UInt64?
        var batch: [ViewerAgentEvent] = []
        let baseCursor = syncedSeqID
        var latestCursor = syncedSeqID ?? history.last?.seqID
        let tail: Bool
        let serverVersion = serverUpdatedAtMs()
        let previousServerVersion = savedServerUpdatedAtMs

        if older {
            tail = true
            var upper = before
            var attempts = 0
            while let currentUpper = upper, attempts < Self.maxOlderChunkAttempts {
                attempts += 1
                var after: UInt64?
                var nextCursor: UInt64?
                repeat {
                    let page = try await fetchPage(currentUpper, after, epoch: epoch)
                    if after == nil, (page.olderItemCount ?? 0) > 0,
                       let candidate = page.oldestSeqID, candidate < currentUpper {
                        nextCursor = candidate
                    }
                    let events = page.events.filter { $0.sessionID == sessionID }
                    batch += events
                    guard page.hasMore else { break }
                    guard let last = page.nextAfterSeqID ?? events.last?.seqID, last > (after ?? 0) else {
                        throw PeerClientError.invalidResponse
                    }
                    after = last
                } while true
                cursor = nextCursor
                upper = nextCursor
                if !batch.isEmpty { break }
            }
        } else {
            var after = latestCursor
            var didStage = false
            tail = after == nil
            repeat {
                let page = try await fetchPage(nil, after, epoch: epoch)
                if after == nil, (page.olderItemCount ?? 0) > 0 {
                    cursor = page.oldestSeqID
                }
                let events = page.events.filter { event in
                    event.sessionID == sessionID && (baseCursor.map { event.seqID > $0 } ?? true)
                }
                batch += events
                if let pageEnd = page.nextAfterSeqID ?? events.last?.seqID {
                    latestCursor = max(latestCursor ?? 0, pageEnd)
                }
                if page.hasMore, !loaded, !restoredDisplay, !didStage, !batch.isEmpty {
                    stagedSeqID = latestCursor
                    rebuild(with: batch.sorted { $0.seqID < $1.seqID })
                    updateRows()
                    if !items.isEmpty {
                        didStage = true
                        isLoading = false
                        isResyncing = true
                    }
                    revision += 1
                }
                // has_more は同一範囲の後続ページ。過去ターンの有無は older_item_count が示す。
                guard page.hasMore else { break }
                guard let last = page.nextAfterSeqID ?? events.last?.seqID, last > (after ?? 0) else {
                    throw PeerClientError.invalidResponse
                }
                after = last
            } while true
        }

        if tail { before = cursor }
        stagedSeqID = nil
        let wasLoaded = loaded
        var seen = older && !batch.isEmpty ? Set(history.map(\.seqID)) : Set<UInt64>()
        let added = batch.sorted { $0.seqID < $1.seqID }.filter { seen.insert($0.seqID).inserted }
        let hadLive = !live.isEmpty
        var liveUnchanged = false
        if older {
            history.insert(contentsOf: added, at: 0)
        } else {
            for row in added { confirm(row.event, sequence: row.seqID) }
            history += added
            if let maxAdded = added.last?.seqID {
                latestCursor = max(latestCursor ?? 0, maxAdded)
            }
            syncedSeqID = latestCursor
            let previous = live
            reconcileLive(added: added, legacyDropCount: start)
            liveUnchanged = live == previous
            if serverVersion != .min { savedServerUpdatedAtMs = serverVersion }
        }
        loaded = true
        if !older, wasLoaded, added.isEmpty, liveUnchanged, hadLive, previousServerVersion == savedServerUpdatedAtMs {
            revision += 1
            return
        }
        if !older, wasLoaded, !hadLive {
            for row in added { append(row.event, id: "s\(row.seqID)", createdAtMs: row.createdAtMs) }
        } else {
            rebuild(with: history, includeLive: false)
        }
        saveSnapshot(complete: true)
        if older || !wasLoaded || hadLive || !added.isEmpty {
            appendLive()
            updateRows()
        }
        if !older { revision += 1 }
    }

    private func rebuild(with events: [ViewerAgentEvent], includeLive: Bool = true) {
        calls.removeAll()
        streamingIndices.removeAll()
        items.removeAll(keepingCapacity: true)
        var seen: Set<UInt64> = []
        let restoredIndex = events.firstIndex { $0.seqID > (restoredSeqID ?? 0) } ?? events.endIndex
        for row in events[..<restoredIndex] where seen.insert(row.seqID).inserted {
            append(row.event, id: "s\(row.seqID)", createdAtMs: row.createdAtMs)
        }
        let restoredStart = items.count
        items += restoredBase
        indexRestoredItems(from: restoredStart)
        for row in events[restoredIndex...] where seen.insert(row.seqID).inserted {
            append(row.event, id: "s\(row.seqID)", createdAtMs: row.createdAtMs)
        }
        if includeLive { appendLive() }
    }

    private func indexRestoredItems(from start: Int) {
        for index in start..<items.count {
            let item = items[index]
            if let call = item.tool?.callID { calls[CallKey(turn: item.turnID, call: call)] = index }
            if item.streaming { streamingIndices.append(index) }
        }
    }

    private func appendLive() {
        for (index, entry) in live.enumerated() where !coveredByStagedPage(entry.seqID) {
            append(entry.event, id: "l\(index)")
        }
    }

    private func coveredByStagedPage(_ seqID: UInt64?) -> Bool {
        guard let stagedSeqID, let seqID else { return false }
        return seqID <= stagedSeqID
    }

    private nonisolated static func restoreItem(_ cached: CachedTimelineItem) -> TimelineItem {
        let attachments = cached.attachments.map {
            TimelineAttachment(name: $0.name, path: $0.path, kind: $0.kind, byteLength: $0.byteLength, mimeType: $0.mimeType)
        }
        let tool = cached.callID.flatMap { id in
            cached.status.map { TimelineTool(callID: id, arguments: "", status: $0) }
        }
        return TimelineItem(id: cached.id, kind: cached.kind, turnID: cached.turnID, text: cached.text,
                            streaming: cached.streaming, attachments: attachments, tool: tool, createdAtMs: cached.createdAtMs)
    }

    private func saveSnapshot(complete: Bool) {
        guard !invalidated, let writeSnapshot else { return }
        let snapshot = items.map { item in
            let attachments = item.attachments.map {
                CachedTimelineAttachment(name: $0.name, path: $0.path, kind: $0.kind,
                                         byteLength: $0.byteLength, mimeType: $0.mimeType)
            }
            return CachedTimelineItem(id: item.id, kind: item.kind, turnID: item.turnID, text: item.text,
                                      streaming: item.streaming, createdAtMs: item.createdAtMs, attachments: attachments,
                                      callID: item.tool?.callID, status: item.tool?.status)
        }
        let after = syncedSeqID.flatMap { Int64(exactly: $0) }
        let before = before.flatMap { Int64(exactly: $0) }
        writeSnapshot(CachedTimelineSnapshot(items: snapshot, syncedAfterSeqID: after, beforeSeqID: before,
                                             hasMore: hasMore, isCompleteTail: complete && after != nil && (!hasMore || before != nil),
                                             serverUpdatedAtMs: savedServerUpdatedAtMs,
                                             cachedAtMs: Int64(Date().timeIntervalSince1970 * 1_000)))
    }

    private func reconcileLive(added: [ViewerAgentEvent], legacyDropCount: Int) {
        let watermark = syncedSeqID
        var keptSequenced: [LiveEvent] = []
        var legacyAfterFetch: [PeerJSON] = []
        for (index, entry) in live.enumerated() {
            if let seqID = entry.seqID {
                if let watermark, seqID <= watermark { continue }
                keptSequenced.append(entry)
            } else if index >= legacyDropCount {
                legacyAfterFetch.append(entry.event)
            }
        }
        if !legacyAfterFetch.isEmpty {
            reconcileLegacy(&legacyAfterFetch, added: added)
        }
        live = keptSequenced + legacyAfterFetch.map { LiveEvent(seqID: nil, event: $0) }
        lastLiveSeqID = live.compactMap(\.seqID).max()
    }

    /// 旧サーバ（`seq_id` 未付与）向けの最小限フォールバック重複排除。
    private func reconcileLegacy(_ pending: inout [PeerJSON], added: [ViewerAgentEvent]) {
        var count = pending.count
        while count > 0 {
            var index = count
            var end = added.endIndex
            while index > 0, end > 0 {
                let saved = added[end - 1].event
                if saved == pending[index - 1] {
                    index -= 1
                } else if case .object(let fields) = saved, var text = fields["delta"]?.string {
                    let initial = index
                    while index > 0, case .object(let event) = pending[index - 1],
                          event["kind"] == fields["kind"], event["turn_id"] == fields["turn_id"],
                          let delta = event["delta"]?.string, text.hasSuffix(delta) {
                        text.removeLast(delta.count)
                        index -= 1
                    }
                    if index == initial || (!text.isEmpty && index > 0) { break }
                } else {
                    break
                }
                end -= 1
            }
            if index == 0 {
                pending.removeFirst(count)
                return
            }
            count -= 1
        }
    }

    func receive(_ frame: PeerWireFrame) {
        guard !invalidated, frame.kind == "local_event", frame.fields["peer_id"]?.string == peerID,
              case .object(let payload) = frame.fields["event"],
              payload["event_kind"]?.string == "agent_event", payload["session_id"]?.string == sessionID,
              let event = payload["event"] else { return }
        let seqID = payload["seq_id"]?.uint64
        if let seqID {
            if let syncedSeqID, seqID <= syncedSeqID { return }
            if let lastLiveSeqID, seqID <= lastLiveSeqID { return }
            lastLiveSeqID = seqID
        }
        confirm(event, sequence: seqID)
        if (loaded || !restoredDisplay), !coveredByStagedPage(seqID) {
            append(event, id: "l\(live.count)")
            updateRows()
        }
        live.append(LiveEvent(seqID: seqID, event: event))
        if !items.isEmpty, loaded || !restoredDisplay, case .object(let fields) = event,
           let kind = fields["kind"]?.string, kind == "turn_finished" || kind == "session_error" {
            saveSnapshot(complete: false)
        }
        revision += 1
    }

    private func updateRows() {
        var result: [TimelineRow] = []
        var start = 0
        while start < items.count {
            var end = start + 1
            if items[start].isWork {
                while end < items.count && items[end].isWork && items[end].turnID == items[start].turnID {
                    end += 1
                }
            }
            result.append(TimelineRow(items: items[start..<end]))
            start = end
        }
        rows = result
    }

    private func confirm(_ event: PeerJSON, sequence: UInt64?) {
        guard let pendingPrompt, case .object(let fields) = event,
              fields["kind"]?.string == "user_message" else { return }
        if let pendingSequence {
            if pendingSequence == sequence { self.pendingPrompt = nil }
        } else if fields["content"]?.string == pendingPrompt {
            self.pendingPrompt = nil
        }
    }

    private func append(_ event: PeerJSON, id: String, createdAtMs: Int64? = nil) {
        guard case .object(let fields) = event, let kind = fields["kind"]?.string else { return }
        let turn = fields["turn_id"]?.string
        func add(_ type: TimelineItem.Kind, _ text: String, streaming: Bool = false) {
            if streaming { streamingIndices.append(items.count) }
            items.append(TimelineItem(id: id, kind: type, turnID: turn, text: text,
                                      streaming: streaming, createdAtMs: createdAtMs))
        }
        switch kind {
        case "user_message":
            guard let content = fields["content"]?.string else { return }
            add(.user, content)
            if case .array(let attachments) = fields["attachments"] {
                for case .object(let file) in attachments {
                    guard let name = file["display_name"]?.string else { continue }
                    let directory = file["kind"]?.string == "directory"
                    let attachment = TimelineAttachment(
                        name: name, path: file["staged_path"]?.string,
                        kind: file["kind"]?.string == "image" ? .image : FileKind(path: name, isDirectory: directory),
                        byteLength: file["byte_length"]?.uint64.flatMap { Int(exactly: $0) },
                        mimeType: file["mime_type"]?.string
                    )
                    items[items.count - 1].attachments.append(attachment)
                }
            }
        case "text_delta", "thought_delta":
            guard let delta = fields["delta"]?.string else { return }
            let type: TimelineItem.Kind = kind == "text_delta" ? .assistant : .thought
            if let last = items.indices.last, items[last].kind == type, items[last].turnID == turn, items[last].streaming {
                items[last].text += delta
            } else {
                add(type, delta, streaming: true)
            }
        case "tool_call_requested", "tool_call_output_delta", "tool_call_completed":
            guard let call = fields["call_id"]?.string else { return }
            let key = CallKey(turn: turn, call: call)
            let failed = fields["is_error"] == .bool(true)
            if calls[key] == nil {
                calls[key] = items.count
                let fallback = kind == "tool_call_completed" ? (failed ? "ツール失敗" : "ツール完了") : "ツール"
                add(.tool, fields["tool_name"]?.string ?? fallback, streaming: kind != "tool_call_completed")
                items[items.count - 1].tool = TimelineTool(callID: call, arguments: fields["arguments_json"]?.string ?? "")
            }
            guard let index = calls[key] else { return }
            if kind == "tool_call_output_delta" {
                items[index].tool?.output += fields["delta"]?.string ?? ""
            } else if kind == "tool_call_completed" {
                items[index].tool?.status = failed ? .error : .completed
                items[index].streaming = false
            }
        case "turn_finished", "session_error":
            for i in streamingIndices where turn == nil || items[i].turnID == turn {
                if items[i].tool?.status == .running { items[i].tool?.status = .error }
                items[i].streaming = false
            }
            streamingIndices = streamingIndices.filter { items[$0].streaming }
            if kind == "session_error" {
                add(.error, "セッションエラー " + (fields["code"]?.string ?? ""))
            }
        case "context_compacted":
            add(.notice, "コンテキスト圧縮 " + (fields["summary"]?.string ?? ""))
        case "subagent_linked":
            add(.notice, "サブエージェント " + (fields["role"]?.string ?? ""))
        default: break
        }
    }
}

public enum MarkdownBlock: Equatable, Sendable {
    case prose(String), code(String, language: String), media([String]), table(Table)

    public enum ColumnAlignment: Equatable, Sendable {
        case leading, center, trailing
    }

    public struct Table: Equatable, Sendable {
        public let headers: [String]
        public let alignments: [ColumnAlignment]
        public let rows: [[String]]
    }

    public enum Line: Equatable, Sendable {
        case heading(Int, String), quote(String), rule, list(String, String), text(String)

        public init(_ line: String) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if ["---", "***", "___"].contains(trimmed) {
                self = .rule
            } else if let match = line.prefixMatch(of: /^(#{1,6}) (.*)/) {
                self = .heading(match.1.count, String(match.2))
            } else if line.hasPrefix(">") {
                self = .quote(String(line.dropFirst()))
            } else if let match = trimmed.prefixMatch(of: /^([-*+]|[0-9]+\.) (.*)/) {
                self = .list(match.1.count == 1 ? "•" : String(match.1), String(match.2))
            } else {
                self = .text(line)
            }
        }
    }

    /// 未閉じフェンスもコードとして扱う。groupMedia はローカル参照を表示できる会話でのみ指定する。
    /// streaming 中は区切り行の改行を受け取ってから表を確定する。
    public static func split(_ text: String, groupMedia: Bool = false, streaming: Bool = false) -> [Self] {
        var result: [Self] = []
        var lines: [Substring] = []
        var paths: [String] = []
        var language: String?
        func flush() {
            if !paths.isEmpty {
                result.append(.media(paths))
                paths = []
            }
            guard !lines.isEmpty else { return }
            let content = lines.joined(separator: "\n")
            result.append(language.map { .code(content, language: $0) } ?? .prose(content))
            lines.removeAll()
        }
        let input = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
        var index = 0
        while index < input.count {
            let line = input[index]
            index += 1
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if groupMedia, language == nil, !paths.isEmpty, trimmed.isEmpty { continue }
            if trimmed.hasPrefix("```") {
                flush()
                let info = trimmed.dropFirst(3)
                language = language == nil ? String(info.split(whereSeparator: \.isWhitespace).first ?? "") : nil
            } else if language == nil, index < input.count - (streaming ? 1 : 0),
                      let headers = tableCells(line), let delimiters = tableCells(input[index]),
                      headers.count == delimiters.count, !headers.isEmpty,
                      delimiters.allSatisfy({ $0.wholeMatch(of: /:?-+:?/) != nil }) {
                flush()
                index += 1
                let alignments: [ColumnAlignment] = delimiters.map { cell in
                    guard cell.hasSuffix(":") else { return .leading }
                    return cell.hasPrefix(":") ? .center : .trailing
                }
                var rows: [[String]] = []
                while index < input.count {
                    let row = input[index]
                    guard !row.trimmingCharacters(in: .whitespaces).hasPrefix("```"),
                          case .text = Line(String(row)), let cells = tableCells(row) else { break }
                    rows.append(Array(cells.prefix(headers.count)) +
                                Array(repeating: "", count: max(0, headers.count - cells.count)))
                    index += 1
                }
                result.append(.table(Table(headers: headers, alignments: alignments, rows: rows)))
                if index == input.count - 1, input[index].isEmpty { index += 1 }
            } else if groupMedia, language == nil, let media = FilePreview.mediaLine(String(line)) {
                if !lines.isEmpty { flush() }
                paths += media
            } else {
                if !paths.isEmpty { flush() }
                lines.append(line)
                if groupMedia, language == nil, !FilePreview.mediaPaths(in: String(line)).isEmpty { flush() }
            }
        }
        flush()
        return result
    }

    private static func tableCells(_ line: Substring) -> [String]? {
        guard line.contains("|") else { return nil }
        let indent = line.prefix { $0 == " " || $0 == "\t" }
        guard indent.count < 4, !indent.contains("\t") else { return nil }
        let characters = Array(line.trimmingCharacters(in: .whitespaces))

        // 同じ長さの次の列を先に求め、未閉鎖の列がパイプを隠さないようにする。
        var lastRun: [Int: Int] = [:]
        var runs: [Int: (end: Int, next: Int?)] = [:]
        var index = characters.count
        while index > 0 {
            let end = index
            index -= 1
            guard characters[index] == "`" else { continue }
            while index > 0, characters[index - 1] == "`" { index -= 1 }
            runs[index] = (end, lastRun.updateValue(index, forKey: end - index))
        }

        var cells: [String] = []
        var cell = ""
        var backslashes = 0
        var closingRun: Int?
        var hasPipe = false
        index = 0
        while index < characters.count {
            let character = characters[index]
            if let run = runs[index] {
                if closingRun == index {
                    closingRun = nil
                } else if closingRun == nil {
                    closingRun = run.next
                }
                cell.append(contentsOf: characters[index..<run.end])
                backslashes = 0
                index = run.end
                continue
            }
            if character == "|", !backslashes.isMultiple(of: 2) {
                cell.removeLast()
                cell.append(character)
            } else if character == "|", closingRun == nil {
                hasPipe = true
                if index > 0 { cells.append(cell.trimmingCharacters(in: .whitespaces)) }
                cell = ""
            } else {
                cell.append(character)
            }
            backslashes = character == "\\" ? backslashes + 1 : 0
            index += 1
        }
        guard hasPipe else { return nil }
        if characters.last != "|" || !cell.isEmpty {
            cells.append(cell.trimmingCharacters(in: .whitespaces))
        }
        return cells
    }
}

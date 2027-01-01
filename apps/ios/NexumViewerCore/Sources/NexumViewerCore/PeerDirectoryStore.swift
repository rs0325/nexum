import Foundation
import Observation

public struct PeerSessionID: Hashable, Codable, Sendable {
    public let peerID: String
    public let sessionID: String

    public init(peerID: String, sessionID: String) {
        self.peerID = peerID
        self.sessionID = sessionID
    }
}

public struct PeerWorkspaceID: Hashable, Sendable {
    public let peerID: String
    public let workspaceID: String
}

public struct PendingAttention: Identifiable {
    public struct ID: Hashable, Codable, Sendable {
        let peerID: String
        let attentionID: String
    }
    public let session: PeerSessionID
    public let item: AttentionItem
    public var id: ID { ID(peerID: session.peerID, attentionID: item.attentionID) }
}

public struct PeerSearchHit: Identifiable, Sendable {
    public struct ID: Hashable {
        let session: PeerSessionID
        let seqID: UInt64
    }
    public let session: PeerSessionID
    public let hit: SessionSearchResult.Hit
    public var id: ID { ID(session: session, seqID: hit.seqID) }
}

@MainActor @Observable
public final class PeerDirectoryStore {
    public enum Status: Equatable {
        case unjoined, connecting, connected(https: Bool), reconnecting(Int), revoked, error
    }

    public private(set) var status = Status.unjoined
    public private(set) var message: String?
    public private(set) var groupName = ""
    public private(set) var ownerName = ""
    public private(set) var role: PeerGroupRole?
    public private(set) var members: [PeerMemberSummary] = []
    public private(set) var workspaces: [String: [ViewerWorkspaceSummary]] = [:]
    public private(set) var sessions: [String: [ViewerSessionSummary]] = [:]
    public private(set) var drivers: [String: [PeerJSON]] = [:]
    public private(set) var providerConnections: [String: [PeerJSON]] = [:]
    public private(set) var attentions: [String: [PeerJSON]] = [:]
    private var decodedAttentions: [String: [AttentionItem]] = [:]
    public private(set) var busy = false
    public var joined: Bool { group != nil }
    public private(set) var isBackgroundSuspended = false
    public private(set) var connectionEpoch: UInt64 = 0
    public private(set) var activeSessionKey: PeerSessionID?
    public private(set) var confirmedSessionDirectories: Set<String> = []

    public var connected: Bool {
        if case .connected = status { return !isBackgroundSuspended }
        return false
    }

    public func handleNetworkChange() async {
        guard !Task.isCancelled, !isBackgroundSuspended, joined, !busy, status != .connecting else { return }
        switch status {
        case .connected: await client.verifyActiveConnection()
        case .reconnecting, .error: await reconnect()
        default: break
        }
    }

    public func handleBackgroundEnter() {
        guard !isBackgroundSuspended else { return }
        isBackgroundSuspended = true
        drafts.flushNow()
        stopSync()
        for timeline in cachedTimelines.values { timeline.saveForBackground() }
        trimTimelineCache(inactiveLimit: 4)
        if joined, status != .revoked { status = .reconnecting(0) }

        let pendingConnection = connectionTask
        pendingConnection?.cancel()
        let previousSuspension = suspensionTask
        suspensionTask = Task { [client] in
            await previousSuspension?.value
            _ = await pendingConnection?.result
            await client.disconnect()
        }
    }

    public func handleForegroundReturn() async {
        let wasSuspended = isBackgroundSuspended
        isBackgroundSuspended = false
        if wasSuspended {
            guard status != .connecting, status != .revoked, let group else { return }
            await connect(group, reconnecting: true)
        } else {
            await handleNetworkChange()
        }
    }

    /// 表示中の会話を切り替え、接続済みなら同期を開始する。
    public func setActiveSession(_ key: PeerSessionID?) {
        if activeSessionKey != key {
            cancelPrefetch()
            if let activeSessionKey { cachedTimelines[activeSessionKey]?.cancelSync() }
            activeSessionKey = key
            activeSyncEpoch = nil
        }
        syncActiveSession()
    }

    private func syncActiveSession() {
        guard let key = activeSessionKey, let epoch = timelineEpoch(peerID: key.peerID),
              activeSyncEpoch != epoch else { return }
        activeSyncEpoch = epoch
        openTimeline(peerID: key.peerID, sessionID: key.sessionID).startRefresh()
    }

    private func timelineEpoch(peerID: String) -> UInt64? {
        guard connected, role != nil,
              !members.contains(where: { $0.peerID == peerID && $0.status != "online" }) else { return nil }
        return connectionEpoch
    }

    public let drafts: ViewerDraftStore
    let timelineCache: ViewerTimelineCacheStore
    private let client: PeerClient
    @ObservationIgnored private var cachedTimelines: [PeerSessionID: SessionTimelineStore] = [:]
    @ObservationIgnored private var timelineOrder: [PeerSessionID] = []
    @ObservationIgnored private var prefetchTask: Task<Void, Never>?
    @ObservationIgnored private var prefetchKey: PeerSessionID?
    private var prefetchPending = false
    private var timelineScopeGeneration: UInt64 = 0

    public func handleMemoryWarning() {
        cancelPrefetch()
        trimTimelineCache(inactiveLimit: 4)
    }

    private func cancelPrefetch() {
        prefetchPending = false
        prefetchTask?.cancel()
        if let prefetchKey { cachedTimelines[prefetchKey]?.cancelSync() }
        prefetchKey = nil
        prefetchTask = nil
    }

    private func activeTimelineSynced(_ key: PeerSessionID) {
        guard activeSessionKey == key, cachedTimelines[key]?.sending == false else { return }
        prefetchPending = true
        startPrefetchIfReady()
    }

    private func startPrefetchIfReady() {
        guard prefetchPending, prefetchTask == nil, connected, let activeSessionKey else { return }
        var candidates: [(key: PeerSessionID, rank: (Int, Int64, String, String))] = []
        for pc in onlinePCs {
            for session in sessions[pc.peerID] ?? [] {
                let key = PeerSessionID(peerID: pc.peerID, sessionID: session.sessionID)
                guard key != activeSessionKey else { continue }
                let priority = session.status == "running" ? 1 : 0
                let rank = (priority, session.updatedAtMs, key.peerID, key.sessionID)
                candidates.append((key, rank))
            }
        }
        guard !candidates.isEmpty else { return }
        candidates.sort { $0.rank > $1.rank }
        prefetchPending = false
        let keys: [PeerSessionID] = candidates.prefix(3).map { $0.key }
        prefetchTask = Task(priority: .utility) { [weak self] in
            guard let self else { return }
            for key in keys {
                guard !Task.isCancelled else { return }
                guard self.isPeerOnline(key.peerID),
                      let session = self.sessions[key.peerID]?.first(where: { $0.sessionID == key.sessionID }) else { continue }
                if let cached = self.timelineCache.load(peerID: key.peerID, sessionID: key.sessionID),
                   cached.serverUpdatedAtMs >= session.updatedAtMs { continue }
                self.prefetchKey = key
                let timeline = self.openTimeline(peerID: key.peerID, sessionID: key.sessionID)
                if let task = timeline.startRefresh(priority: .utility) { await task.value }
            }
            guard !Task.isCancelled else { return }
            self.prefetchKey = nil
            self.prefetchTask = nil
        }
    }

    public var canEdit: Bool { role == .member }

    public var onlinePCs: [PeerMemberSummary] {
        connected ? members.filter { $0.status == "online" } : []
    }

    public func isPeerOnline(_ peerID: String) -> Bool {
        connected && members.contains { $0.peerID == peerID && $0.status == "online" }
    }

    public var pendingAttentions: [PendingAttention] { inboxItems() }

    /// 同名のワークスペースや同じ ID の項目を PC ごとに区別する。
    public func inboxItems(includeHistory: Bool = false, workspace: PeerWorkspaceID? = nil) -> [PendingAttention] {
        guard canEdit else { return [] }
        return members.filter { workspace == nil || workspace?.peerID == $0.peerID }.flatMap { pc in
            (decodedAttentions[pc.peerID] ?? []).compactMap { item -> PendingAttention? in
                guard includeHistory || item.status == .pending,
                      workspace == nil || item.workspaceID == workspace?.workspaceID else { return nil }
                return PendingAttention(session: PeerSessionID(peerID: pc.peerID, sessionID: item.sessionID), item: item)
            }
        }.sorted { $0.item.createdAtMs > $1.item.createdAtMs }
    }

    private func decodeAttention(_ value: PeerJSON) -> AttentionItem? {
        try? JSONDecoder().decode(AttentionItem.self, from: JSONEncoder().encode(value))
    }

    /// 編集対象が現在も通常回答を受け付け、質問の並びが一致している場合だけ更新する。
    public func editAttentionDraft(_ pending: PendingAttention, edit: (inout AttentionDraft) -> Void) {
        guard canEdit, isPeerOnline(pending.session.peerID),
              let current = decodedAttentions[pending.session.peerID]?.first(where: {
                  $0.attentionID == pending.item.attentionID
              }),
              let choices = AttentionPayloadFormatter(current).draftChoices(current),
              choices == AttentionPayloadFormatter(pending.item).draftChoices(pending.item) else { return }
        drafts.editAttentionDraft(id: pending.id, optionIDs: choices.optionIDs, questions: choices.questions, edit: edit)
    }

    private func reconcileAttentionDraft(_ item: AttentionItem, peerID: String) {
        let id = PendingAttention.ID(peerID: peerID, attentionID: item.attentionID)
        guard drafts.attentionDraft(id: id) != nil else { return }
        if let choices = AttentionPayloadFormatter(item).draftChoices(item) {
            drafts.reconcileStoredAttentionDraft(id: id, optionIDs: choices.optionIDs, questions: choices.questions)
        } else {
            drafts.removeAttentionDraft(id: id)
        }
    }

    public func allowsSecret(_ peerID: String) -> Bool {
        canEdit && status == .connected(https: true) && peerID == group?.ownerPeerID
    }

    public func searchWorkspaces(peerID: String?) -> [PeerWorkspaceID: String] {
        var labels: [PeerWorkspaceID: String] = [:]
        for pc in onlinePCs where peerID == nil || peerID == pc.peerID {
            for workspace in workspaces[pc.peerID] ?? [] {
                let key = PeerWorkspaceID(peerID: pc.peerID, workspaceID: workspace.workspaceID)
                labels[key] = peerID == nil ? pc.displayName + " ・ " + workspace.name : workspace.name
            }
        }
        return labels
    }

    /// ワークスペース指定時は所属 PC だけを検索する。複数 PC のうち一部が応答しなくても他の結果を返す。
    public func search(query: String, peerID: String?, workspaceID: PeerWorkspaceID?) async throws
        -> (hits: [PeerSearchHit], failures: [String]) {
        let client = try memberClient()
        let target = workspaceID?.peerID ?? peerID
        return await withTaskGroup(of: (String, [PeerSearchHit]?).self) { group in
            for pc in onlinePCs where target == nil || target == pc.peerID {
                let id = pc.peerID
                group.addTask {
                    let result = try? await client.searchSessions(workspaceID: workspaceID?.workspaceID, query: query, peerID: id)
                    return (pc.displayName, result?.hits.map {
                        PeerSearchHit(session: PeerSessionID(peerID: id, sessionID: $0.sessionID), hit: $0)
                    })
                }
            }
            var hits: [PeerSearchHit] = []
            var failures: [String] = []
            for await (name, results) in group {
                if let results { hits += results } else { failures.append(name) }
            }
            return (hits.sorted { $0.hit.createdAtMs > $1.hit.createdAtMs }, failures)
        }
    }

    /// Inbox の「すべて」が表示されている間だけ Snapshot 後に履歴を補う。
    public var inboxHistoryVisible = false

    public func refreshAttentions(includeHistory: Bool = false, peerID: String? = nil) async {
        guard canEdit, connected, !Task.isCancelled else { return }
        message = nil
        for pc in onlinePCs where peerID == nil || pc.peerID == peerID {
            let id = pc.peerID
            let request = UUID()
            inboxRequests[id] = (request, [:])
            defer { if inboxRequests[id]?.id == request { inboxRequests[id] = nil } }
            do {
                let result = try await memberClient().listAttentions(status: .pending, limit: 1000, peerID: id)
                guard inboxRequests[id]?.id == request, !Task.isCancelled else { continue }
                var items = result.items
                if includeHistory {
                    let history = try await memberClient().listAttentions(limit: 1000, peerID: id)
                    let pending = Set(items.map(\.attentionID))
                    items += history.items.filter { $0.status != .pending && !pending.contains($0.attentionID) }
                }
                guard let current = inboxRequests[id], current.id == request, !Task.isCancelled,
                      canEdit, onlinePCs.contains(where: { $0.peerID == id }) else { continue }
                // 取得中に更新された項目だけを差し替え、新規イベントも残す。
                items.removeAll { current.updates[$0.attentionID] != nil }
                let fetched = try JSONDecoder().decode([PeerJSON].self, from: JSONEncoder().encode(items))
                attentions[id] = fetched + current.updates.values
                let updated = items + current.updates.values.compactMap { decodeAttention($0) }
                for item in updated { reconcileAttentionDraft(item, peerID: id) }
                decodedAttentions[id] = updated
            } catch {
                if connected, inboxRequests[id]?.id == request, !Task.isCancelled {
                    message = "Inbox を更新できませんでした。再度引き下げてください。"
                }
            }
        }
    }

    /// decision が nil の場合は回答せずに閉じる。
    public func respond(_ pending: PendingAttention, decision: AttentionDecision?) async throws {
        let id = pending.session.peerID
        let key = pending.item.attentionID
        let scope = drafts.scopeID
        let client = try memberClient()
        guard isPeerOnline(id) else { throw PeerClientError.disconnected }
        let result: AttentionResult
        if let decision {
            result = try await client.resolveAttention(attentionID: key, decision: decision, peerID: id)
        } else {
            result = try await client.dismissAttention(attentionID: key, peerID: id)
        }
        guard drafts.scopeID == scope else { return }
        drafts.removeAttentionDraft(id: pending.id)
        if let index = attentions[id]?.firstIndex(where: {
            guard case .object(let fields) = $0 else { return false }
            return fields["attention_id"]?.string == key && fields["status"]?.string == "pending"
        }) {
            let item = try JSONDecoder().decode(PeerJSON.self, from: JSONEncoder().encode(result.item))
            attentions[id]?[index] = item
            decodedAttentions[id]?.removeAll { $0.attentionID == key }
            decodedAttentions[id, default: []].append(result.item)
            inboxRequests[id]?.updates[key] = item
        }
    }

    /// 操作の直前に参加権限と接続状態を確認する。
    public func memberClient() throws -> PeerClient {
        guard canEdit else { throw PeerClientError.wrongRole }
        guard connected else { throw PeerClientError.disconnected }
        return client
    }

    public func catalog(_ peerID: String) -> SessionCatalog {
        SessionCatalog(drivers: drivers[peerID] ?? [], connections: providerConnections[peerID] ?? [])
    }

    /// 作成イベントが遅れても応答直後に詳細画面を開けるようにする。
    public func create(_ params: SessionCreateParams, peerID: String) async throws -> ViewerSessionSummary {
        let item = try await memberClient().createSession(params, peerID: peerID)
        if canEdit, sessions[peerID]?.contains(where: { $0.sessionID == item.sessionID }) != true {
            sessions[peerID, default: []].append(item)
            sessionChanges[peerID, default: 0] += 1
        }
        return item
    }

    public func toggleCompleted(_ item: ViewerSessionSummary, peerID: String) async throws {
        _ = try await memberClient().setSessionCompleted(sessionID: item.sessionID,
                                                        completed: item.completedAtMs == nil, peerID: peerID)
        await refresh(peerID: peerID)
    }

    public func delete(_ item: ViewerSessionSummary, peerID: String) async throws {
        let scope = drafts.scopeID
        let result = try await memberClient().deleteSession(sessionID: item.sessionID, peerID: peerID)
        guard drafts.scopeID == scope else { return }
        if result.deleted {
            removeSession(PeerSessionID(peerID: peerID, sessionID: item.sessionID))
            sessionChanges[peerID, default: 0] += 1
        }
        await refresh(peerID: peerID)
    }

    private func removeSession(_ key: PeerSessionID) {
        if prefetchKey == key { cancelPrefetch() }
        if activeSessionKey == key { setActiveSession(nil) }
        sessions[key.peerID]?.removeAll { $0.sessionID == key.sessionID }
        drafts.removeSessionDraft(key: key)
        timelineCache.remove(peerID: key.peerID, sessionID: key.sessionID)
        cachedTimelines.removeValue(forKey: key)?.invalidate()
        timelineOrder.removeAll { $0 == key }
    }

    /// 直近20件の会話を保持し、非表示の間もイベントを反映する。
    public func openTimeline(peerID: String, sessionID: String) -> SessionTimelineStore {
        let key = PeerSessionID(peerID: peerID, sessionID: sessionID)
        if timelineOrder.last != key {
            timelineOrder.removeAll { $0 == key }
            timelineOrder.append(key)
        }
        if let cached = cachedTimelines[key] { return cached }
        let generation = timelineScopeGeneration
        let store = SessionTimelineStore(peerID: peerID, sessionID: sessionID, currentEpoch: { [weak self] in
            guard let self, self.timelineScopeGeneration == generation else { return nil }
            if self.prefetchKey == key, !self.isPeerOnline(peerID) { return nil }
            return self.timelineEpoch(peerID: peerID)
        }, retryNanoseconds: timelineRetryNanoseconds, serverUpdatedAtMs: { [weak self] in
            self?.sessions[peerID]?.first { $0.sessionID == sessionID }?.updatedAtMs ?? .min
        }, onSubmit: { [weak self] in
            self?.cancelPrefetch()
        }, onSynced: { [weak self] in
            self?.activeTimelineSynced(key)
        }) { [weak self, client] before, after in
            try await client.sessionEvents(targetPeerId: peerID, sessionId: sessionID,
                                           tailItems: self?.prefetchKey == key ? 2 : 8,
                                           beforeSeqId: before, afterSeqId: after)
        }
        if group != nil { attachTimelineCache(store, key: key) }
        cachedTimelines[key] = store
        trimTimelineCache(inactiveLimit: isBackgroundSuspended ? 4 : (activeSessionKey == nil ? 20 : 19))
        return store
    }

    private func trimTimelineCache(inactiveLimit: Int) {
        let inactive = timelineOrder.filter { $0 != activeSessionKey }
        for key in inactive.dropLast(inactiveLimit) {
            cachedTimelines.removeValue(forKey: key)?.cancelSync()
            timelineCache.stopWriting(peerID: key.peerID, sessionID: key.sessionID)
            timelineOrder.removeAll { $0 == key }
        }
    }

    private var group: PeerConnection?
    @ObservationIgnored private var connectionTask: Task<Void, any Error>?
    @ObservationIgnored private var suspensionTask: Task<Void, Never>?
    @ObservationIgnored private var requests: [String: (id: UUID, task: Task<Void, Never>)] = [:]
    private var inboxRequests: [String: (id: UUID, updates: [String: PeerJSON])] = [:]
    private var sessionChanges: [String: Int] = [:]
    private var snapshotChanges: [String: Int] = [:]
    private var validSnapshots: Set<String> = []
    private var attemptedFallbacks: Set<String> = []
    @ObservationIgnored private var snapshotWatches: [String: Task<Void, Never>] = [:]
    private var activeSyncEpoch: UInt64?
    private(set) var pendingManualRefresh = false
    private let snapshotFallbackNanoseconds: UInt64
    private let timelineRetryNanoseconds: [UInt64]

    public init(client: PeerClient, drafts: ViewerDraftStore = ViewerDraftStore(),
                cacheDirectory: URL? = nil,
                snapshotFallbackNanoseconds: UInt64 = 400_000_000,
                timelineRetryNanoseconds: [UInt64] = [600_000_000, 1_500_000_000]) {
        self.client = client
        self.drafts = drafts
        timelineCache = ViewerTimelineCacheStore(cacheDirectory: cacheDirectory)
        self.snapshotFallbackNanoseconds = snapshotFallbackNanoseconds
        self.timelineRetryNanoseconds = timelineRetryNanoseconds
    }

    /// 保存済みの接続先とトークンが揃っている場合に自動接続する。
    public func restore() async {
        guard !joined, !busy, status == .unjoined else { return }
        busy = true
        defer { busy = false }
        do {
            if let saved = try await client.restoreCurrent() {
                await observe()
                await start(saved)
            }
        } catch { fail(error) }
    }

    /// Viewer 招待を検証して接続を開始する。失敗理由は message に表示する。
    public func join(inviteURI: String, displayName: String) async {
        guard !joined, !busy else { return }
        busy = true
        defer { busy = false }
        message = nil
        status = .connecting
        do {
            let invite = try PeerInvite(uri: inviteURI)
            await observe()
            let saved = try await client.join(invite: invite, peerID: UUID().uuidString.lowercased(),
                                              displayName: displayName.trimmingCharacters(in: .whitespacesAndNewlines))
            await start(saved)
        } catch { fail(error) }
    }

    private func observe() async {
        await client.observe { [weak self] update in
            self?.receive(update)
        }
    }

    private func start(_ saved: PeerConnection) async {
        drafts.configure(groupID: saved.groupID, selfPeerID: saved.peerID)
        group = saved
        role = saved.role
        configureTimelineCache(saved, role: saved.role)
        for (key, timeline) in cachedTimelines { attachTimelineCache(timeline, key: key) }
        setMembers(members)
        groupName = saved.groupName ?? ""
        ownerName = saved.ownerDisplayName ?? ""
        if isBackgroundSuspended {
            status = .reconnecting(0)
        } else {
            await connect(saved, reconnecting: false)
        }
    }

    public func reconnect() async {
        guard let group, !busy, !isBackgroundSuspended, status != .connecting, status != .revoked else { return }
        await connect(group, reconnecting: true)
    }

    private func connect(_ saved: PeerConnection, reconnecting: Bool) async {
        guard !isBackgroundSuspended, status != .revoked, group?.groupID == saved.groupID,
              !reconnecting || status != .connecting else { return }
        message = nil
        status = .connecting
        stopSync()
        let priorSuspension = suspensionTask
        let task = Task { [client] in
            await priorSuspension?.value
            try Task.checkCancellation()
            if reconnecting, await client.connection != nil {
                try await client.reconnect()
            } else {
                try await client.connect(saved)
            }
        }
        connectionTask = task
        do { try await task.value }
        catch {
            if !task.isCancelled { fail(error) }
        }
    }

    private func stopSync() {
        cancelPrefetch()
        for request in requests.values { request.task.cancel() }
        requests.removeAll()
        for watch in snapshotWatches.values { watch.cancel() }
        snapshotWatches.removeAll()
        inboxRequests.removeAll()
        for timeline in cachedTimelines.values { timeline.cancelSync() }
        activeSyncEpoch = nil
    }

    /// この端末の接続情報と資格情報を削除する。Hub 側のメンバーは変更しない。
    public func leave() async {
        guard let group, !busy else { return }
        busy = true
        defer { busy = false }
        do {
            connectionTask?.cancel()
            _ = await connectionTask?.result
            await suspensionTask?.value
            try await client.leave(group.groupID)
            drafts.clearAllAndDeleteStorage()
            reset()
        } catch { fail(error) }
    }

    private func reset() {
        stopSync()
        clearTimelineCache()
        activeSessionKey = nil
        confirmedSessionDirectories.removeAll()
        snapshotChanges.removeAll()
        validSnapshots.removeAll()
        attemptedFallbacks.removeAll()
        pendingManualRefresh = false
        group = nil
        role = nil
        message = nil
        status = .unjoined
        groupName = ""
        ownerName = ""
        members = []
        sessions = [:]
        workspaces = [:]
        drivers = [:]
        providerConnections = [:]
        attentions = [:]
        decodedAttentions = [:]
        inboxRequests = [:]
        inboxHistoryVisible = false
        requests = [:]
        sessionChanges = [:]
    }

    private func clearTimelineCache() {
        cancelPrefetch()
        timelineScopeGeneration &+= 1
        timelineCache.clearAll()
        for timeline in cachedTimelines.values { timeline.invalidate() }
        cachedTimelines.removeAll()
        timelineOrder.removeAll()
        activeSyncEpoch = nil
    }

    private func configureTimelineCache(_ connection: PeerConnection, role: PeerGroupRole) {
        if case .unknown = role { return }
        timelineCache.configure(groupID: connection.groupID, selfPeerID: connection.peerID, role: role)
    }

    private func attachTimelineCache(_ timeline: SessionTimelineStore, key: PeerSessionID) {
        timeline.attachCache(snapshot: timelineCache.load(peerID: key.peerID, sessionID: key.sessionID),
                             write: timelineCache.writer(peerID: key.peerID, sessionID: key.sessionID))
    }

    private func fail(_ error: any Error) {
        status = .error
        message = Self.explanation(error)
    }

    static func explanation(_ error: any Error) -> String {
        switch error {
        case is PeerInvite.ParseError: "招待 URI が正しくありません。QR コードか入力内容を確認してください。"
        case PeerClientError.unsupportedHub: "この Hub は Viewer に対応していません。PC 側を更新してください。"
        case PeerClientError.memberRequiresUpdatedHub: "この Hub ではメンバー接続を利用できません。PC 側を更新してください。"
        case PeerClientError.frameTooLarge: "送信データが 4 MiB の上限を超えています。"
        case PeerClientError.wrongRole: "招待の権限が利用できません。この Hub ではメンバー招待を利用できないため、PC 側を更新するか Viewer 招待を使ってください。"
        case PeerClientError.httpsRequired: "HTTPS から LAN 接続には切り替えられません。HTTPS の招待を使ってください。"
        case PeerClientError.expiredInvite: "招待が期限切れか使用済みです。新しい招待を取得してください。"
        case PeerClientError.revoked: "閲覧権限が失効しました。新しい招待で再参加してください。"
        case is KeychainPeerTokenStore.KeychainError: "Keychain にアクセスできません。端末のロックを解除して再試行してください。"
        default: "Hub に接続できません。PC の起動状態とネットワーク、招待の有効期限を確認してください。"
        }
    }

    private func receive(_ update: PeerClient.Update) {
        if isBackgroundSuspended {
            switch update {
            case .members, .ended(.revoked), .ended(.revocationFailed): break
            case .frame(let frame) where frame.kind == "members_sync": break
            default: return
            }
        }
        switch update {
        case .unsupportedMemberHub:
            message = Self.explanation(PeerClientError.memberRequiresUpdatedHub)
        case .members(let list): setMembers(list)
        case .connected(let https):
            stopSync()
            connectionEpoch &+= 1
            validSnapshots.removeAll()
            attemptedFallbacks.removeAll()
            message = nil
            status = .connected(https: https)
            updateDirectorySync()
            syncActiveSession()
        case .retry(let count):
            stopSync()
            status = .reconnecting(count)
        case .ended(let state):
            switch state {
            case .revocationFailed:
                status = .error
                clearTimelineCache()
                role = nil
                setMembers([])
                message = "失効した資格情報を削除できませんでした。離脱を再試行してください。"
            case .revoked:
                drafts.clearAllAndDeleteStorage()
                reset()
                status = .revoked
                message = Self.explanation(PeerClientError.revoked)
            case .disconnected:
                // 通信断は retry で通知される。ended の disconnected はトークン消失時だけ。
                drafts.clearAllAndDeleteStorage()
                reset()
            case .reconnecting, .connecting, .connected:
                break
            }
        case .frame(let frame):
            do { try apply(frame) }
            catch { message = "一覧の更新を読み取れませんでした。再接続してください。" }
        }
    }

    private func setMembers(_ list: [PeerMemberSummary]) {
        if let group, let own = list.first(where: { $0.peerID == group.peerID }) {
            if own.status == "revoked" {
                clearTimelineCache()
                role = nil
                status = .revoked
                message = Self.explanation(PeerClientError.revoked)
            } else if own.role != role {
                clearTimelineCache()
                role = own.role
                configureTimelineCache(group, role: own.role)
            }
        }
        members = list.filter { ($0.role == .owner || $0.role == .member) && $0.status != "revoked" && $0.clientOnly != true && $0.peerID != group?.peerID }
        if let owner = members.first(where: { $0.role == .owner }) { ownerName = owner.displayName }
        let ids = Set(members.map(\.peerID))
        workspaces = workspaces.filter { ids.contains($0.key) }
        sessions = sessions.filter { ids.contains($0.key) }
        drivers = drivers.filter { ids.contains($0.key) }
        providerConnections = providerConnections.filter { ids.contains($0.key) }
        attentions = attentions.filter { ids.contains($0.key) }
        decodedAttentions = decodedAttentions.filter { ids.contains($0.key) }
        inboxRequests = inboxRequests.filter { ids.contains($0.key) }
        sessionChanges = sessionChanges.filter { ids.contains($0.key) }
        confirmedSessionDirectories.formIntersection(ids)
        validSnapshots.formIntersection(ids)
        updateDirectorySync()
        if let key = activeSessionKey, connected, timelineEpoch(peerID: key.peerID) == nil {
            cachedTimelines[key]?.cancelSync()
            activeSyncEpoch = nil
        } else {
            syncActiveSession()
        }
    }

    func apply(_ frame: PeerWireFrame) throws {
        let fields = frame.fields
        let decoder = JSONDecoder()
        let encoder = JSONEncoder()
        if frame.kind == "members_sync" {
            guard case .object(let info) = fields["group"], let name = info["name"]?.string,
                  let list = fields["members"] else { return }
            let decoded = try decoder.decode([PeerMemberSummary].self, from: encoder.encode(list))
            groupName = name
            setMembers(decoded)
            return
        }
        guard let id = fields["peer_id"]?.string,
              let member = members.first(where: { $0.peerID == id }) else { return }
        switch frame.kind {
        case "snapshot":
            let snapshot: PeerSnapshot
            do {
                snapshot = try decoder.decode(PeerSnapshot.self, from: encoder.encode(frame))
            } catch {
                startSnapshotFallback(for: id)
                return
            }
            let hasWorkspaces = fields["workspaces"] != nil && fields["workspaces"] != .null
                && snapshot.workspaces.count >= member.workspaceCount
            let hasSessions = fields["sessions"] != nil && fields["sessions"] != .null
                && snapshot.sessions.count >= member.sessionCount
                && Set(snapshot.sessions.map(\.workspaceID)).isSubset(of: Set(snapshot.workspaces.map(\.workspaceID)))
            let valid = hasWorkspaces && hasSessions && (!snapshot.workspaces.isEmpty || !snapshot.sessions.isEmpty)
            if hasWorkspaces && !snapshot.workspaces.isEmpty { workspaces[id] = snapshot.workspaces }
            if hasSessions && (!snapshot.sessions.isEmpty || (hasWorkspaces && !snapshot.workspaces.isEmpty)) {
                sessions[id] = snapshot.sessions
                confirmedSessionDirectories.insert(id)
            }
            if valid {
                snapshotChanges[id, default: 0] += 1
                validSnapshots.insert(id)
                snapshotWatches.removeValue(forKey: id)?.cancel()
            } else {
                startSnapshotFallback(for: id)
            }
            if valid || fields["drivers"] != nil { drivers[id] = snapshot.drivers }
            if valid || fields["provider_connections"] != nil { providerConnections[id] = snapshot.providerConnections }
            if valid || fields["attentions"] != nil {
                attentions[id] = snapshot.attentions
                let updated = snapshot.attentions.compactMap { decodeAttention($0) }
                for item in updated { reconcileAttentionDraft(item, peerID: id) }
                decodedAttentions[id] = updated
                inboxRequests[id] = nil
                if canEdit, inboxHistoryVisible, valid {
                    Task { [weak self] in
                        guard let self, self.inboxHistoryVisible else { return }
                        await self.refreshAttentions(includeHistory: true, peerID: id)
                    }
                }
            }
            if activeSessionKey?.peerID == id { syncActiveSession() }
            startPrefetchIfReady()
        case "local_event":
            guard case .object(let event) = fields["event"] else { return }
            switch event["event_kind"]?.string {
            case "agent_event":
                guard let sid = event["session_id"]?.string else { return }
                cachedTimelines[PeerSessionID(peerID: id, sessionID: sid)]?.receive(frame)
                return
            case "session_updated":
                guard let value = event["session"] else { return }
                let item = try decoder.decode(ViewerSessionSummary.self, from: encoder.encode(value))
                if let index = sessions[id]?.firstIndex(where: { $0.sessionID == item.sessionID }) {
                    sessions[id]?[index] = item
                } else {
                    sessions[id, default: []].append(item)
                }
            case "session_deleted":
                guard let key = event["session_id"]?.string else { return }
                removeSession(PeerSessionID(peerID: id, sessionID: key))
            case "workspaces_changed":
                Task { [weak self] in await self?.refresh(peerID: id) }
                return
            case "attention_updated":
                guard let item = event["item"], case .object(let fields) = item,
                      let key = fields["attention_id"]?.string else { return }
                inboxRequests[id]?.updates[key] = item
                if let index = attentions[id]?.firstIndex(where: {
                    if case .object(let fields) = $0 { return fields["attention_id"]?.string == key }
                    return false
                }) {
                    attentions[id]?[index] = item
                } else {
                    attentions[id, default: []].append(item)
                }
                decodedAttentions[id]?.removeAll { $0.attentionID == key }
                if let decoded = decodeAttention(item) {
                    reconcileAttentionDraft(decoded, peerID: id)
                    decodedAttentions[id, default: []].append(decoded)
                }
                return
            default: return
            }
            sessionChanges[id, default: 0] += 1
        default: break
        }
    }

    private func updateDirectorySync() {
        guard connected else { return }
        let online = Set(onlinePCs.map(\.peerID))
        for id in Array(snapshotWatches.keys) where !online.contains(id) {
            snapshotWatches.removeValue(forKey: id)?.cancel()
        }
        validSnapshots.formIntersection(online)
        for id in Array(requests.keys) where !online.contains(id) {
            requests.removeValue(forKey: id)?.task.cancel()
            inboxRequests[id] = nil
        }
        if pendingManualRefresh, !online.isEmpty {
            pendingManualRefresh = false
            for peer in onlinePCs {
                attemptedFallbacks.insert(peer.peerID)
                snapshotWatches.removeValue(forKey: peer.peerID)?.cancel()
                refreshPeerDirectory(peerID: peer.peerID)
            }
        }
        for id in online where !validSnapshots.contains(id) && !attemptedFallbacks.contains(id) && snapshotWatches[id] == nil {
            snapshotWatches[id] = Task { [weak self, snapshotFallbackNanoseconds] in
                do { try await Task.sleep(nanoseconds: snapshotFallbackNanoseconds) }
                catch { return }
                guard !Task.isCancelled else { return }
                self?.startSnapshotFallback(for: id)
            }
        }
    }

    private func startSnapshotFallback(for peerID: String) {
        guard isPeerOnline(peerID), attemptedFallbacks.insert(peerID).inserted else { return }
        snapshotWatches.removeValue(forKey: peerID)?.cancel()
        refreshPeerDirectory(peerID: peerID)
    }

    /// オンラインの各 PC に一覧を要求する。接続待ちの場合は接続確立時に実行する。
    public func refresh() async {
        guard connected, !onlinePCs.isEmpty else {
            pendingManualRefresh = true
            switch status {
            case .reconnecting, .error: await reconnect()
            default: break
            }
            return
        }
        pendingManualRefresh = false
        message = nil
        let tasks = onlinePCs.compactMap { refreshPeerDirectory(peerID: $0.peerID) }
        for task in tasks { await task.value }
    }

    public func refresh(peerID: String) async {
        await refreshPeerDirectory(peerID: peerID)?.value
    }

    @discardableResult
    private func refreshPeerDirectory(peerID: String) -> Task<Void, Never>? {
        guard isPeerOnline(peerID) else { return nil }
        if let request = requests[peerID] { return request.task }
        let request = UUID()
        let includeHistory = inboxHistoryVisible
        let task = Task {
            defer { if self.requests[peerID]?.id == request { self.requests[peerID] = nil } }
            async let workspaces: Void = self.refreshWorkspaces(peerID, request)
            async let sessions: Void = self.refreshSessions(peerID, request)
            async let attentions: Void = self.refreshAttentions(includeHistory: includeHistory, peerID: peerID)
            _ = await (workspaces, sessions, attentions)
        }
        requests[peerID] = (request, task)
        return task
    }

    private func refreshWorkspaces(_ peerID: String, _ request: UUID) async {
        let snapshotVersion = snapshotChanges[peerID]
        do {
            let list = try await client.workspaces(peerID: peerID)
            guard requests[peerID]?.id == request, snapshotChanges[peerID] == snapshotVersion,
                  !Task.isCancelled else { return }
            workspaces[peerID] = list
        } catch {
            directoryRefreshFailed(peerID, request)
        }
    }

    private func refreshSessions(_ peerID: String, _ request: UUID) async {
        let snapshotVersion = snapshotChanges[peerID]
        do {
            for _ in 0..<2 {
                guard requests[peerID]?.id == request, snapshotChanges[peerID] == snapshotVersion,
                      !Task.isCancelled else { return }
                let version = sessionChanges[peerID]
                let items = try await client.sessions(includeCompleted: true, peerID: peerID)
                guard requests[peerID]?.id == request, snapshotChanges[peerID] == snapshotVersion,
                      !Task.isCancelled else { return }
                // 取得中に差分が届いた場合は、その差分以降の一覧を一度だけ要求する。
                guard sessionChanges[peerID] == version else { continue }
                sessions[peerID] = items
                confirmedSessionDirectories.insert(peerID)
                startPrefetchIfReady()
                return
            }
        } catch {
            directoryRefreshFailed(peerID, request)
        }
    }

    private func directoryRefreshFailed(_ peerID: String, _ request: UUID) {
        if requests[peerID]?.id == request, !Task.isCancelled {
            message = "一覧を更新できませんでした。再度引き下げてください。"
        }
    }
}

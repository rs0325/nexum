import Foundation
import Observation

@MainActor @Observable
public final class PeerDirectoryStore {
    public enum Status: Equatable {
        case unjoined, connecting, connected(https: Bool), reconnecting(Int), revoked, error
    }

    public private(set) var status = Status.unjoined
    public private(set) var message: String?
    public private(set) var groupName = ""
    public private(set) var ownerName = ""
    public var role: PeerGroupRole? { group?.role }
    public private(set) var members: [PeerMemberSummary] = []
    public private(set) var workspaces: [String: [ViewerWorkspaceSummary]] = [:]
    public private(set) var sessions: [String: [ViewerSessionSummary]] = [:]
    public private(set) var drivers: [String: [PeerJSON]] = [:]
    public private(set) var providerConnections: [String: [PeerJSON]] = [:]
    public private(set) var attentions: [String: [PeerJSON]] = [:]
    public private(set) var busy = false
    public var joined: Bool { group != nil }
    public var connected: Bool {
        if case .connected = status { return true }
        return false
    }

    private let client: PeerClient
    private let timelines = NSHashTable<SessionTimelineStore>.weakObjects()

    public var canEdit: Bool { role == .member }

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
        _ = try await memberClient().deleteSession(sessionID: item.sessionID, peerID: peerID)
        await refresh(peerID: peerID)
    }

    /// 画面がストアを保持している間、その PC とセッションの配信を中継する。
    public func openTimeline(peerID: String, sessionID: String) -> SessionTimelineStore {
        let store = SessionTimelineStore(peerID: peerID, sessionID: sessionID) { [client] before, after in
            try await client.sessionEvents(targetPeerId: peerID, sessionId: sessionID,
                                           beforeSeqId: before, afterSeqId: after)
        }
        timelines.add(store)
        return store
    }
    private var group: PeerConnection?
    private var requests: [String: UUID] = [:]
    private var sessionChanges: [String: Int] = [:]

    public init(client: PeerClient) {
        self.client = client
    }

    /// 保存済みの接続先とトークンが揃っている場合に自動接続する。
    public func restore() async {
        guard !joined, !busy, status == .unjoined else { return }
        busy = true
        defer { busy = false }
        do {
            if let saved = try await client.restoreCurrent() {
                await observe()
                try await start(saved)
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
            try await start(saved)
        } catch { fail(error) }
    }

    private func observe() async {
        await client.observe { [weak self] update in
            self?.receive(update)
        }
    }

    private func start(_ saved: PeerConnection) async throws {
        group = saved
        setMembers(members)
        groupName = saved.groupName ?? ""
        ownerName = saved.ownerDisplayName ?? ""
        status = .connecting
        try await client.connect(saved)
    }

    public func reconnect() async {
        guard joined, !busy else { return }
        busy = true
        defer { busy = false }
        message = nil
        status = .connecting
        requests.removeAll()
        do {
            try await client.reconnect()
        } catch { fail(error) }
    }

    /// この端末の接続情報と資格情報を削除する。Hub 側のメンバーは変更しない。
    public func leave() async {
        guard let group, !busy else { return }
        busy = true
        defer { busy = false }
        do {
            try await client.leave(group.groupID)
            reset()
        } catch { fail(error) }
    }

    private func reset() {
        timelines.removeAllObjects()
        group = nil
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
        requests = [:]
        sessionChanges = [:]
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
        switch update {
        case .unsupportedMemberHub:
            message = Self.explanation(PeerClientError.memberRequiresUpdatedHub)
        case .members(let list): setMembers(list)
        case .connected(let https):
            message = nil
            status = .connected(https: https)
            if !sessions.isEmpty {
                Task { [weak self] in await self?.refresh() }
            }
            for timeline in timelines.allObjects {
                Task { [weak timeline] in await timeline?.refresh() }
            }
        case .retry(let count):
            requests.removeAll()
            status = .reconnecting(count)
        case .ended(let state):
            if state == .revocationFailed {
                setMembers([])
                status = .error
                message = "失効した資格情報を削除できませんでした。離脱を再試行してください。"
            } else {
                reset()
                if state == .revoked {
                    status = .revoked
                    message = Self.explanation(PeerClientError.revoked)
                }
            }
        case .frame(let frame):
            do { try apply(frame) }
            catch { message = "一覧の更新を読み取れませんでした。再接続してください。" }
        }
    }

    private func setMembers(_ list: [PeerMemberSummary]) {
        members = list.filter { ($0.role == .owner || $0.role == .member) && $0.status != "revoked" && $0.clientOnly != true && $0.peerID != group?.peerID }
        if let owner = members.first(where: { $0.role == .owner }) { ownerName = owner.displayName }
        let ids = Set(members.map(\.peerID))
        workspaces = workspaces.filter { ids.contains($0.key) }
        sessions = sessions.filter { ids.contains($0.key) }
        drivers = drivers.filter { ids.contains($0.key) }
        providerConnections = providerConnections.filter { ids.contains($0.key) }
        attentions = attentions.filter { ids.contains($0.key) }
        sessionChanges = sessionChanges.filter { ids.contains($0.key) }
        requests = requests.filter { ids.contains($0.key) }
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
        guard let id = fields["peer_id"]?.string, members.contains(where: { $0.peerID == id }) else { return }
        switch frame.kind {
        case "snapshot":
            let snapshot = try decoder.decode(PeerSnapshot.self, from: encoder.encode(frame))
            requests[id] = nil
            workspaces[id] = snapshot.workspaces
            sessions[id] = snapshot.sessions
            drivers[id] = snapshot.drivers
            providerConnections[id] = snapshot.providerConnections
            attentions[id] = snapshot.attentions
            for timeline in timelines.allObjects where timeline.peerID == id {
                Task { [weak timeline] in await timeline?.refresh() }
            }
        case "local_event":
            guard case .object(let event) = fields["event"] else { return }
            switch event["event_kind"]?.string {
            case "agent_event":
                for timeline in timelines.allObjects { timeline.receive(frame) }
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
                sessions[id]?.removeAll { $0.sessionID == key }
            case "workspaces_changed":
                Task { [weak self] in await self?.refresh(peerID: id) }
                return
            case "attention_updated":
                guard let item = event["item"], case .object(let fields) = item,
                      let key = fields["attention_id"]?.string else { return }
                if let index = attentions[id]?.firstIndex(where: {
                    if case .object(let fields) = $0 { return fields["attention_id"]?.string == key }
                    return false
                }) {
                    attentions[id]?[index] = item
                } else {
                    attentions[id, default: []].append(item)
                }
                return
            default: return
            }
            sessionChanges[id, default: 0] += 1
        default: break
        }
    }

    /// オンラインの各 PC に一覧を要求する。切断中は直近の表示を維持する。
    public func refresh() async {
        guard connected else { return }
        message = nil
        for member in members where member.status == "online" {
            await refresh(peerID: member.peerID)
        }
    }

    public func refresh(peerID: String) async {
        guard connected, members.contains(where: { $0.peerID == peerID && $0.status == "online" }) else { return }
        let request = UUID()
        requests[peerID] = request
        defer { if requests[peerID] == request { requests[peerID] = nil } }
        do {
            let list = try await client.workspaces(peerID: peerID)
            guard requests[peerID] == request else { return }
            workspaces[peerID] = list
            let version = sessionChanges[peerID]
            let items = try await client.sessions(includeCompleted: true, peerID: peerID)
            // 問い合わせ中に届いた Snapshot や差分を古い応答で上書きしない。
            if requests[peerID] == request && version == sessionChanges[peerID] {
                sessions[peerID] = items
            }
        } catch {
            if requests[peerID] == request { message = "一覧を更新できませんでした。再度引き下げてください。" }
        }
    }
}

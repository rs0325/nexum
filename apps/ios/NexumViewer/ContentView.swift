import SwiftUI
import NexumViewerCore
import Network

struct ContentView: View {
    let store: PeerDirectoryStore
    @Environment(\.scenePhase) private var phase
    @AppStorage("app.theme") private var theme = "dark"
    @AppStorage("app.session") private var saved: Data?

    var body: some View {
        VStack(spacing: 0) {
            if store.status == .revoked || (store.joined && (!store.connected || store.message != nil)) {
                ConnectionStatusBanner(store: store)
                Divider()
            }
            if let message = store.drafts.storageMessage {
                Text(message)
                    .font(.caption)
                    .foregroundStyle(AppTheme.error)
                    .padding(8)
            }
            if store.joined {
                Workbench(store: store, theme: $theme, saved: $saved)
            } else {
                JoinGroupView(store: store)
            }
        }
        .background(AppTheme.bg)
        .tint(AppTheme.accent)
        .preferredColorScheme(theme == "light" ? .light : .dark)
        .task(id: store.joined) {
            guard store.joined else { return }
            let monitor = NWPathMonitor()
            let paths = AsyncStream<(Bool, [String])> { continuation in
                monitor.pathUpdateHandler = { path in
                    continuation.yield((path.status == .satisfied, path.availableInterfaces.map(\.name).sorted()))
                }
                continuation.onTermination = { _ in monitor.cancel() }
                monitor.start(queue: DispatchQueue(label: "network-monitor"))
            }
            var previous: (Bool, [String])?
            var debounce: Task<Void, Never>?
            defer { debounce?.cancel(); monitor.cancel() }
            for await path in paths {
                if store.isBackgroundSuspended || store.status == .connecting {
                    debounce?.cancel()
                    previous = path
                    continue
                }
                if let previous, path.0 && (previous.0 != path.0 || previous.1 != path.1) {
                    debounce?.cancel()
                    debounce = Task {
                        do { try await Task.sleep(for: .milliseconds(300)) } catch { return }
                        guard !Task.isCancelled else { return }
                        debounce = nil
                        await store.handleNetworkChange()
                    }
                } else if !path.0 { debounce?.cancel() }
                previous = path
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.didReceiveMemoryWarningNotification)) { _ in
            store.handleMemoryWarning()
            clearMessageCaches()
        }
        .onChange(of: store.joined) {
            if !store.joined { saved = nil }
        }
        .onChange(of: phase, initial: true) { _, value in
            switch value {
            case .background:
                store.drafts.flushNow()
                store.handleBackgroundEnter()
            case .inactive:
                store.drafts.flushNow()
            case .active:
                if store.isBackgroundSuspended {
                    Task {
                        if phase == .active { await store.handleForegroundReturn() }
                    }
                }
            @unknown default:
                break
            }
        }
    }
}

@MainActor
final class HorizontalScrollRegions {
    private var regions: [UUID: (frame: CGRect, page: WorkbenchPage)] = [:]

    func update(_ id: UUID, frame: CGRect, page: WorkbenchPage) {
        regions[id] = (frame, page)
    }

    func remove(_ id: UUID) {
        regions.removeValue(forKey: id)
    }

    func contains(_ point: CGPoint, page: WorkbenchPage) -> Bool {
        regions.values.contains { $0.page == page && $0.frame.contains(point) }
    }
}

private struct HorizontalScrollRegionsKey: EnvironmentKey {
    static let defaultValue: HorizontalScrollRegions? = nil
}

private struct WorkbenchPageKey: EnvironmentKey {
    static let defaultValue: WorkbenchPage = .dock
}

extension EnvironmentValues {
    var horizontalScrollRegions: HorizontalScrollRegions? {
        get { self[HorizontalScrollRegionsKey.self] }
        set { self[HorizontalScrollRegionsKey.self] = newValue }
    }

    var workbenchPage: WorkbenchPage {
        get { self[WorkbenchPageKey.self] }
        set { self[WorkbenchPageKey.self] = newValue }
    }
}

private struct Workbench: View {
    @Environment(\.scenePhase) private var phase
    let store: PeerDirectoryStore
    @Binding var theme: String
    @Binding var saved: Data?
    @State private var resolver: ActiveSessionResolver
    @State private var active: PeerSessionID?
    @State private var page = WorkbenchPage.dock
    @State private var scrollRegions = HorizontalScrollRegions()
    @State private var drawer = false
    @State private var swipingDrawer = false
    @State private var swipingOpenDrawer = false
    @GestureState private var trackingDrawerDrag = false
    @State private var drawerSwipe = DrawerOpenSwipeTracker()
    @State private var drawerDragInvalidated = false
    @State private var opening: PendingAttention.ID?
    @State private var history = false
    @State private var inspector = false
    @State private var group = false
    @State private var keyboard = false
    @FocusState private var composing: Bool

    init(store: PeerDirectoryStore, theme: Binding<String>, saved: Binding<Data?>) {
        self.store = store
        _theme = theme
        _saved = saved
        let previous = saved.wrappedValue.flatMap { try? JSONDecoder().decode(PeerSessionID.self, from: $0) }
        _resolver = State(initialValue: ActiveSessionResolver(saved: previous))
    }

    private var visibleSession: PeerSessionID? {
        guard !(store.canEdit && page == .inbox), let active,
              store.sessions[active.peerID]?.contains(where: { $0.sessionID == active.sessionID }) == true else { return nil }
        return active
    }

    var body: some View {
        let inbox = store.canEdit && page == .inbox
        VStack(spacing: 0) {
            ZStack {
                dock
                    .environment(\.workbenchPage, .dock)
                    .opacity(inbox ? 0 : 1)
                    .allowsHitTesting(!inbox)
                    .accessibilityHidden(inbox)
                if inbox {
                    VStack(spacing: 0) {
                        TopBar(title: "Inbox", openDrawer: openDrawer) {
                            Button("更新", systemImage: "arrow.clockwise") { Task { await store.refreshAttentions(includeHistory: history) } }
                                .disabled(opening != nil)
                        }
                        AttentionInboxView(store: store, select: { id in
                            guard page == .inbox, !drawer, !group,
                                  store.sessions[id.peerID]?.contains(where: { $0.sessionID == id.sessionID }) == true else { return }
                            composing = false
                            select(id)
                        }, opening: $opening, history: $history)
                            .disabled(drawer || group)
                    }
                    .environment(\.workbenchPage, .inbox)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .scrollDisabled(swipingOpenDrawer)
            .allowsHitTesting(!swipingOpenDrawer)
            if !keyboard && !composing {
                MobileNavBar(canEdit: store.canEdit, count: store.pendingAttentions.count,
                             page: $page, openDrawer: openDrawer, openGroup: { group = true })
            }
        }
        .accessibilityHidden(drawer)
        .environment(\.horizontalScrollRegions, scrollRegions)
        .coordinateSpace(.named("workbench"))
        .simultaneousGesture(openDrawerGesture(inbox: inbox))
        .onChange(of: trackingDrawerDrag) {
            if !trackingDrawerDrag {
                drawerDragInvalidated = false
                resetDrawerSwipe()
            }
        }
        .onChange(of: phase) { interruptDrawerSwipe() }
        .overlay(alignment: .leading) {
            ZStack {
                if drawer {
                    Color.black.opacity(0.48).ignoresSafeArea().onTapGesture { drawer = false }
                        .transition(.opacity)
                    GeometryReader { proxy in
                        SidebarDrawerView(store: store, theme: $theme, active: active, select: { id in
                            guard !swipingDrawer else { return }
                            select(id)
                        }, showInbox: { page = .inbox; drawer = false }, close: { drawer = false })
                            .frame(width: min(380, proxy.size.width * 0.9))
                    }
                    .transition(.move(edge: .leading))
                }
            }
            .simultaneousGesture(DragGesture(minimumDistance: 16).onChanged { drag in
                if drag.translation.width < -16 && abs(drag.translation.width) > abs(drag.translation.height) * 1.2 {
                    swipingDrawer = true
                }
            }.onEnded { drag in
                if drag.translation.width < -56 && abs(drag.translation.width) > abs(drag.translation.height) * 1.5 {
                    drawer = false
                }
                Task { @MainActor in swipingDrawer = false }
            })
        }
        .onChange(of: drawer) {
            interruptDrawerSwipe()
            if !drawer { swipingDrawer = false }
        }
        .sheet(isPresented: $inspector) {
            if store.canEdit, let active,
               let session = store.sessions[active.peerID]?.first(where: { $0.sessionID == active.sessionID }) {
                RightInspectorDrawerView(store: store, peerID: active.peerID, session: session,
                                         title: session.title, close: { inspector = false })
                    .id(active)
                    .presentationDetents([.medium, .large])
                    .presentationDragIndicator(.visible)
            }
        }
        .onChange(of: inspector) {
            interruptDrawerSwipe()
            if inspector { dismissKeyboard() }
        }
        .onChange(of: active, initial: true) {
            store.drafts.activeSessionKey = active
            inspector = false
        }
        .onChange(of: visibleSession, initial: true) { _, key in
            store.setActiveSession(key)
        }
        .onChange(of: store.canEdit) { inspector = false; page = .dock }
        .animation(.easeOut(duration: 0.2), value: drawer)
        .onChange(of: group) { interruptDrawerSwipe() }
        .sheet(isPresented: $group) { GroupStatusSheet(store: store) }
        .onReceive(NotificationCenter.default.publisher(for: UIResponder.keyboardWillShowNotification)) { _ in
            if phase == .active { keyboard = true }
        }
        .onReceive(NotificationCenter.default.publisher(for: UIResponder.keyboardWillHideNotification)) { _ in
            if phase == .active { keyboard = false }
        }
        .onChange(of: store.sessions, initial: true) { resolveSelection() }
        .onChange(of: store.confirmedSessionDirectories) { resolveSelection() }
        .onChange(of: composing) {
            interruptDrawerSwipe()
            if composing, let active { resolver.select(active) }
        }
        .onChange(of: resolver.preferred ?? active) { _, id in
            if let id { saved = try? JSONEncoder().encode(id) }
        }
        .mediaLightboxHost(store: store)
    }

    private func openDrawerGesture(inbox: Bool) -> some Gesture {
        DragGesture(minimumDistance: 6, coordinateSpace: .named("workbench"))
            .updating($trackingDrawerDrag) { _, tracking, _ in tracking = true }
            .onChanged { drag in
                guard phase == .active, !drawerDragInvalidated else { return }
                drawerSwipe.update(startX: drag.startLocation.x, width: drag.translation.width,
                                   height: drag.translation.height, drawer: drawer, inspector: inspector,
                                   group: group, composing: composing,
                                   inHorizontalScrollRegion: scrollRegions.contains(drag.startLocation,
                                                                                     page: inbox ? .inbox : .dock))
                swipingOpenDrawer = drawerSwipe.active
            }
            .onEnded { drag in
                let shouldOpen = !drawerDragInvalidated && phase == .active && !drawer && !inspector &&
                    !group && !composing && drawerSwipe.finish(width: drag.translation.width,
                                                               height: drag.translation.height)
                resetDrawerSwipe()
                if shouldOpen { openDrawer() }
            }
    }

    private func resetDrawerSwipe() {
        drawerSwipe = .init()
        swipingOpenDrawer = false
    }

    private func interruptDrawerSwipe() {
        if trackingDrawerDrag { drawerDragInvalidated = true }
        resetDrawerSwipe()
    }

    private func resolveSelection() {
        var sessions = store.sessions
        if let preferred = resolver.preferred, let items = sessions[preferred.peerID],
           !items.contains(where: { $0.sessionID == preferred.sessionID }),
           items.isEmpty || !store.confirmedSessionDirectories.contains(preferred.peerID) {
            sessions.removeValue(forKey: preferred.peerID)
        }
        active = resolver.resolve(sessions)
    }

    @ViewBuilder private var dock: some View {
        if let active, let session = store.sessions[active.peerID]?.first(where: { $0.sessionID == active.sessionID }) {
            SessionTimelineView(directory: store, peerID: active.peerID, pcName: store.pcName(active.peerID),
                                session: session, visible: active == visibleSession, composing: $composing, openDrawer: openDrawer,
                                openInspector: { composing = false; inspector = true },
                                beginAttachment: { resolver.beginAttachment(for: active, active: self.active) })
                .id(PeerSessionID(peerID: active.peerID, sessionID: active.sessionID))
        } else {
            VStack(spacing: 0) {
                TopBar(title: "チャット", openDrawer: openDrawer) {
                    Button("一覧を更新", systemImage: "arrow.clockwise") { Task { await store.refresh() } }
                }
                ContentUnavailableView {
                    Label("会話がありません", systemImage: "bubble.left.and.bubble.right")
                } actions: {
                    Button("ワークスペースを開く", action: openDrawer)
                }
            }
        }
    }

    private func openDrawer() {
        composing = false
        dismissKeyboard()
        drawer = true
    }

    private func dismissKeyboard() {
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    }

    private func select(_ id: PeerSessionID) {
        resolver.select(id)
        active = id
        page = .dock
        drawer = false
        if store.sessions[id.peerID]?.contains(where: { $0.sessionID == id.sessionID }) != true {
            Task {
                await store.refresh(peerID: id.peerID)
                if active == id { resolveSelection() }
            }
        }
    }
}

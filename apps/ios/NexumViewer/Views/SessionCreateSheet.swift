import SwiftUI
import NexumViewerCore

struct SessionOptions {
    var title = ""
    var driver = ""
    var model: String?
    var effort: String?
    var permission: PermissionMode?

    init(_ session: ViewerSessionSummary? = nil) {
        guard let session else { return }
        title = session.title
        driver = session.driverID
        model = session.modelOverride
        effort = session.reasoningEffort
        permission = session.permissionMode.flatMap(PermissionMode.init(rawValue:))
    }
}

struct SessionOptionFields: View {
    @Binding var options: SessionOptions
    let catalog: SessionCatalog
    let canSwitch: Bool

    var body: some View {
        Section("セッション") {
            TextField("タイトル", text: $options.title)
            ModelFields(options: $options, catalog: catalog, canSwitch: canSwitch)
            Picker("権限", selection: $options.permission) {
                Text("既定").tag(PermissionMode?.none)
                ForEach(PermissionMode.choices, id: \.self) { mode in
                    Text(mode.label).tag(Optional(mode))
                }
            }
        }
    }
}

extension PermissionMode {
    static let choices: [Self] = [.approvalRequired, .autoEdit, .auto, .plan, .fullAccess]

    var label: String {
        switch self {
        case .approvalRequired: "承認を要求"
        case .autoEdit: "編集を自動承認"
        case .auto: "自動"
        case .plan: "計画のみ"
        case .fullAccess: "フルアクセス"
        }
    }
}

struct ModelFields: View {
    @Binding var options: SessionOptions
    let catalog: SessionCatalog
    let canSwitch: Bool

    var body: some View {
        Picker("ドライバー", selection: $options.driver) {
            if options.driver.isEmpty {
                Text("選択してください").tag("")
            } else if !catalog.drivers.contains(where: { $0.driverID == options.driver }) {
                Text(options.driver).tag(options.driver)
            }
            ForEach(catalog.drivers, id: \.driverID) { driver in
                Text(driver.displayName).tag(driver.driverID)
            }
        }
        .disabled(!canSwitch)
        .onChange(of: options.driver) {
            options.model = nil
            options.effort = nil
        }
        let models = catalog.models(for: options.driver)
        Picker("モデル", selection: $options.model) {
            Text("既定").tag(String?.none)
            if let model = options.model, !models.contains(where: { $0.id == model }) {
                Text(model).tag(Optional(model))
            }
            ForEach(models) { model in Text(model.label).tag(Optional(model.id)) }
        }
        let efforts = ["minimal", "low", "medium", "high", "xhigh", "max"]
        Picker("推論レベル", selection: $options.effort) {
            Text("既定").tag(String?.none)
            if let value = options.effort, !efforts.contains(value) {
                Text(value).tag(Optional(value))
            }
            ForEach(efforts, id: \.self) { Text($0).tag(Optional($0)) }
        }
    }
}

struct SessionCreateSheet: View {
    let store: PeerDirectoryStore
    @State var peerID: String
    let created: (PeerSessionID) -> Void
    @State var workspace: String
    @State private var options = SessionOptions()
    @State private var trees: [WorktreeInfo] = []
    @State private var path: String?
    @State private var busy = false
    @State private var failure: String?
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            if store.canEdit {
                let spaces = store.workspaces[peerID] ?? []
                let catalog = store.catalog(peerID)
                Form {
                    Section("作業場所") {
                        Picker("PC", selection: $peerID) {
                            ForEach(store.onlinePCs, id: \.peerID) { pc in
                                Text(pc.displayName).tag(pc.peerID)
                            }
                        }
                        .onChange(of: peerID) {
                            workspace = "__scratch__"
                            options = SessionOptions()
                        }
                        Picker("ワークスペース", selection: $workspace) {
                            Text("Scratch").tag("__scratch__")
                            ForEach(spaces.filter { $0.isScratch != true }, id: \.workspaceID) {
                                Text($0.name).tag($0.workspaceID)
                            }
                        }
                        if !trees.isEmpty {
                            Picker("Worktree", selection: $path) {
                                Text("既定").tag(String?.none)
                                ForEach(trees, id: \.path) {
                                    Text($0.branch ?? $0.path).tag(Optional($0.path))
                                }
                            }
                        }
                    }
                    if catalog.drivers.isEmpty {
                        Text("利用可能なドライバーがありません。PC の接続設定を確認してください。")
                            .foregroundStyle(AppTheme.textMuted)
                    }
                    SessionOptionFields(options: $options, catalog: catalog, canSwitch: true)
                    if let failure { Text(failure).foregroundStyle(AppTheme.error) }
                }
                .task(id: [peerID, workspace]) {
                    path = nil
                    trees = []
                    failure = nil
                    guard spaces.contains(where: { $0.workspaceID == workspace && $0.isGitRepo }) else { return }
                    do {
                        let result = try await store.memberClient().listWorktrees(workspaceID: workspace, peerID: peerID)
                        if !Task.isCancelled { trees = result.worktrees.filter { !$0.isBare } }
                    } catch {
                        if !Task.isCancelled { failure = sessionErrorMessage(error) }
                    }
                }
                .scrollContentBackground(.hidden)
                .background(AppTheme.bg)
                .tint(AppTheme.accent)
                .navigationTitle("新規セッション")
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("閉じる") { dismiss() } }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("作成") { Task { await create() } }
                            .disabled(!catalog.drivers.contains { $0.driverID == options.driver } ||
                                      !store.onlinePCs.contains { $0.peerID == peerID })
                    }
                }
                .disabled(busy)
                .interactiveDismissDisabled(busy)
            }
        }
    }

    private func create() async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        var params = SessionCreateParams(driverID: options.driver)
        params.title = options.title.isEmpty ? nil : options.title
        params.workspaceID = workspace
        params.worktreePath = path
        params.modelOverride = options.model
        params.reasoningEffort = options.effort
        params.permissionMode = options.permission
        do {
            let item = try await store.create(params, peerID: peerID)
            created(PeerSessionID(peerID: peerID, sessionID: item.sessionID))
            dismiss()
        } catch { failure = sessionErrorMessage(error) }
    }
}

extension ViewerSessionSummary {
    var canSwitchDriver: Bool {
        status == "idle" && driverID != "system" && !driverID.hasPrefix("import:")
    }
}

extension SessionOptions {
    func modelUpdate(for session: ViewerSessionSummary) -> SessionUpdateParams {
        var params = SessionUpdateParams(sessionID: session.sessionID)
        if driver != session.driverID { params.driverID = driver }
        params.updateModel = model != session.modelOverride
        params.modelOverride = model
        params.updateReasoningEffort = effort != session.reasoningEffort
        params.reasoningEffort = effort
        return params
    }
}

import SwiftUI
import NexumViewerCore

struct WorktreeDiffView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    @State private var trees: [WorktreeInfo] = []
    @State private var branch = ""
    @State private var createBranch = true
    @State private var base = ""
    @State private var deleting: WorktreeInfo?
    @State private var busy = false
    @State private var failure: String?

    var body: some View {
        if store.canEdit {
            List {
                if busy { ProgressView() }
                if let failure { Text(failure).foregroundStyle(.red) }
                Section("差分を開く") {
                    ForEach(trees, id: \.path) { tree in
                        NavigationLink {
                            DiffView(store: store, peerID: peerID, workspaceID: workspaceID, tree: tree)
                        } label: {
                            VStack(alignment: .leading) {
                                Text(tree.branch ?? "分離 HEAD")
                                Text(tree.path).font(.caption).foregroundStyle(.secondary)
                            }
                        }
                        .swipeActions(allowsFullSwipe: false) {
                            if !tree.isMain && !tree.isBare {
                                Button("削除", role: .destructive) { deleting = tree }
                            }
                        }
                    }
                }
                Section("Worktree を作成") {
                    TextField("ブランチ名", text: $branch)
                    Toggle("新しいブランチを作成", isOn: $createBranch)
                    if createBranch { TextField("起点（省略可）", text: $base) }
                    Button("作成") { Task { await update(create: true) } }
                        .disabled(branch.isEmpty || !store.connected)
                }
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
            }
            .disabled(busy)
            .navigationTitle("Worktree と差分")
            .confirmationDialog("Worktree「\(deleting?.path ?? "")」を削除しますか？",
                                isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
                                titleVisibility: .visible, presenting: deleting) { tree in
                Button("削除", role: .destructive) { Task { await update(remove: tree.path) } }
            }
            .task { await update() }
            .refreshable { await update() }
        }
    }

    private func update(create: Bool = false, remove: String? = nil) async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        failure = nil
        do {
            let client = try store.memberClient()
            if create {
                _ = try await client.createWorktree(workspaceID: workspaceID, branch: branch,
                                                    baseRef: createBranch && !base.isEmpty ? base : nil,
                                                    createBranch: createBranch, peerID: peerID)
                branch = ""
                base = ""
            } else if let remove {
                _ = try await client.removeWorktree(workspaceID: workspaceID, path: remove, peerID: peerID)
            }
            trees = try await store.memberClient().listWorktrees(workspaceID: workspaceID, peerID: peerID).worktrees
        } catch { failure = FilePreview.errorMessage(error) }
    }
}

private struct DiffView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let tree: WorktreeInfo
    @State private var staged = false
    @State private var result: WorktreeDiffResult?
    @State private var lines: [UnifiedDiffParser.Line] = []
    @State private var failure: String?

    var body: some View {
        if store.canEdit {
            List {
                Picker("対象", selection: $staged) {
                    Text("Unstaged").tag(false)
                    Text("Staged").tag(true)
                }
                .pickerStyle(.segmented)
                if let failure { Text(failure).foregroundStyle(.red) }
                else if let result {
                    if result.truncated { Text("差分の一部のみ表示しています。").foregroundStyle(.orange) }
                    Section("変更ファイル") {
                        if result.files.isEmpty { Text("変更はありません") }
                        ForEach(result.files, id: \.path) { file in
                            LabeledContent(file.path, value: file.isBinary ? "バイナリ" : "+\(file.additions) −\(file.deletions)")
                        }
                    }
                    Section("Unified Diff") {
                        ForEach(lines.indices, id: \.self) { index in
                            let line = lines[index]
                            let color = color(for: line.kind)
                            Text(verbatim: line.text)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(color)
                                .listRowBackground(line.kind == .addition ? AppTheme.diffAddBg :
                                    line.kind == .deletion ? AppTheme.diffDelBg : Color.clear)
                                .listRowSeparator(.hidden)
                                .listRowInsets(EdgeInsets(top: 1, leading: 8, bottom: 1, trailing: 8))
                        }
                    }
                    .environment(\.defaultMinListRowHeight, 0)
                } else { ProgressView() }
            }
            .navigationTitle(tree.branch ?? "差分")
            .task(id: staged) {
                failure = nil
                result = nil
                do {
                    let diff = try await store.memberClient().worktreeDiff(workspaceID: workspaceID, path: tree.path,
                                                                           staged: staged, peerID: peerID)
                    guard !Task.isCancelled else { return }
                    lines = UnifiedDiffParser.parse(diff.diffText)
                    result = diff
                } catch {
                    if !Task.isCancelled { failure = FilePreview.errorMessage(error) }
                }
            }
        }
    }

    private func color(for kind: UnifiedDiffParser.Line.Kind) -> Color {
        switch kind {
        case .addition: AppTheme.diffAddSign
        case .deletion: AppTheme.diffDelSign
        case .context: .primary
        case .header: .secondary
        case .hunk: .blue
        }
    }
}

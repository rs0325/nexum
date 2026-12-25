import SwiftUI
import NexumViewerCore

struct FileContentView: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let path: String
    var sessionID: String? = nil
    @State private var preview: FilePreview?
    @State private var failure: String?
    @State private var finding = false

    var body: some View {
        if store.canEdit {
            Group {
                if let failure {
                    ContentUnavailableView(failure, systemImage: "exclamationmark.triangle")
                } else if let preview {
                    switch preview {
                    case .text(let text, let truncated):
                        VStack {
                            if truncated {
                                Label("2 MiB を超えたため、検索・コピーは表示部分のみです。", systemImage: "exclamationmark.triangle")
                                    .foregroundStyle(.orange)
                            }
                            CodeText(text: text, finding: $finding)
                        }
                        .toolbar {
                            Button("本文を検索", systemImage: "magnifyingglass") { finding = true }
                            Button("本文をコピー", systemImage: "doc.on.doc") { UIPasteboard.general.string = text }
                        }
                    case .metadata(let bytes, let mime, let truncated):
                        ContentUnavailableView(truncated ? "上限を超えたため情報のみ表示します" : "この形式は iOS でプレビューできません",
                                               systemImage: "doc", description: Text("\(mime ?? "バイナリ") · \(bytes) バイト"))
                    case .image, .video:
                        MediaPreviewView(preview: preview)
                    }
                } else { ProgressView() }
            }
            .navigationTitle((path.replacingOccurrences(of: "\\", with: "/") as NSString).lastPathComponent)
            .navigationBarTitleDisplayMode(.inline)
            .task {
                guard preview == nil else { return }
                failure = nil
                do {
                    preview = try await store.memberClient().filePreview(workspaceID: workspaceID, sessionID: sessionID,
                                                                         path: path, peerID: peerID)
                } catch { failure = FilePreview.errorMessage(error) }
            }
        }
    }

}

private struct CodeText: UIViewRepresentable {
    let text: String
    @Binding var finding: Bool

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView()
        view.isEditable = false
        view.isFindInteractionEnabled = true
        view.font = .monospacedSystemFont(ofSize: 14, weight: .regular)
        view.text = text
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
        if finding {
            view.findInteraction?.presentFindNavigator(showingReplace: false)
            Task { @MainActor in finding = false }
        }
    }
}

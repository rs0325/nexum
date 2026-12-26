import SwiftUI
import AVKit
import NexumViewerCore

struct MediaPreviewView: View {
    let preview: FilePreview
    var thumbnail = false
    @State private var enlarged = false
    @State private var zoom: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1
    @State private var video: TemporaryVideo?
    @State private var player: AVPlayer?
    @State private var failed = false

    var body: some View {
        switch preview {
        case .image(let data):
            if let image = UIImage(data: data) {
                Button { enlarged = true } label: {
                    Image(uiImage: image).resizable().scaledToFit()
                        .frame(maxWidth: thumbnail ? 220 : 320, maxHeight: thumbnail ? 160 : 240)
                        .clipShape(RoundedRectangle(cornerRadius: thumbnail ? 8 : 0))
                }
                .accessibilityLabel("画像を拡大")
                .fullScreenCover(isPresented: $enlarged, onDismiss: { zoom = 1 }) {
                    ZStack(alignment: .topTrailing) {
                        Color.black.ignoresSafeArea()
                        GeometryReader { proxy in
                            let scale = min(8, max(1, zoom * pinch))
                            ScrollView([.horizontal, .vertical]) {
                                Image(uiImage: image).resizable().scaledToFit()
                                    .frame(width: proxy.size.width * scale, height: proxy.size.height * scale)
                            }
                            .defaultScrollAnchor(.center)
                            .simultaneousGesture(MagnifyGesture()
                                .updating($pinch) { value, state, _ in state = value.magnification }
                                .onEnded { zoom = min(8, max(1, zoom * $0.magnification)) })
                        }
                        Button("閉じる", systemImage: "xmark.circle.fill") { enlarged = false }
                            .buttonStyle(.borderedProminent).padding()
                    }
                }
            } else {
                ContentUnavailableView("画像を読み込めません", systemImage: "photo")
            }
        case .video(let data, let ext):
            Group {
                if failed {
                    ContentUnavailableView("動画を再生できません。PC で形式を確認してください。", systemImage: "video.slash")
                } else if let player, let item = player.currentItem {
                    VideoPlayer(player: player)
                        .onReceive(item.publisher(for: \.status).receive(on: RunLoop.main)) { status in
                            if status == .failed { stop(failure: true) }
                        }
                        .onReceive(NotificationCenter.default.publisher(for: AVPlayerItem.failedToPlayToEndTimeNotification,
                                                                         object: item)) { _ in stop(failure: true) }
                } else { ProgressView() }
            }
            .onAppear {
                guard video == nil else { return }
                do {
                    failed = false
                    let file = try TemporaryVideo(data: data, extensionName: ext)
                    video = file
                    player = AVPlayer(url: file.url)
                } catch { stop(failure: true) }
            }
            .onDisappear { stop(failure: false) }
        default: EmptyView()
        }
    }

    private func stop(failure: Bool) {
        player?.pause()
        player?.replaceCurrentItem(with: nil)
        player = nil
        video?.remove()
        video = nil
        failed = failure
    }
}

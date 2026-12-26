import SwiftUI
import AVKit
import NexumViewerCore

struct MediaPreviewView: View {
    let preview: FilePreview
    var thumbnail = false
    @State private var enlarged = false
    @State private var isZoomed = false
    @State private var dismissOffset: CGFloat = 0
    @State private var video: TemporaryVideo?
    @State private var player: AVPlayer?
    @State private var failed = false

    var body: some View {
        switch preview {
        case .image(let data):
            if let image = UIImage(data: data) {
                Image(uiImage: image).resizable().scaledToFit()
                    .frame(maxWidth: thumbnail ? 220 : 320, maxHeight: thumbnail ? 160 : 240)
                    .clipShape(RoundedRectangle(cornerRadius: thumbnail ? 8 : 0))
                    .contentShape(Rectangle())
                    .onTapGesture {
                        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder),
                                                        to: nil, from: nil, for: nil)
                        enlarged = true
                    }
                    .accessibilityAddTraits(.isButton)
                    .accessibilityLabel("画像を拡大")
                    .fullScreenCover(isPresented: $enlarged, onDismiss: {
                        isZoomed = false
                        dismissOffset = 0
                    }) {
                        ZStack(alignment: .topTrailing) {
                            Color.black.opacity(max(0.2, 1 - Double(dismissOffset) / 300)).ignoresSafeArea()
                            ZoomableImageView(image: image) { isZoomed = $0 }
                                .ignoresSafeArea()
                                .offset(y: dismissOffset)
                            Button("閉じる", systemImage: "xmark") { enlarged = false }
                                .labelStyle(.iconOnly)
                                .font(.system(size: 16, weight: .semibold))
                                .foregroundStyle(.white)
                                .frame(width: 36, height: 36)
                                .background(Color.white.opacity(0.2), in: Circle())
                                .background(Color.black.opacity(0.65), in: Circle())
                                .overlay { Circle().stroke(Color.white.opacity(0.28), lineWidth: 1) }
                                .padding()
                        }
                        .presentationBackground(.clear)
                        .simultaneousGesture(dismissGesture)
                        .onChange(of: isZoomed) {
                            if isZoomed { dismissOffset = 0 }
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

    private var dismissGesture: some Gesture {
        DragGesture(minimumDistance: 12, coordinateSpace: .local)
            .onChanged { value in
                let height = value.translation.height
                if (!isZoomed || value.startLocation.y < 120),
                   height > 12, height > abs(value.translation.width) * 1.2 {
                    dismissOffset = height
                } else {
                    dismissOffset = 0
                }
            }
            .onEnded { value in
                guard dismissOffset > 0 else { return }
                if value.translation.height > 90 || value.predictedEndTranslation.height > 180 {
                    enlarged = false
                } else {
                    withAnimation(.spring(duration: 0.25)) { dismissOffset = 0 }
                }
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

private struct ZoomableImageView: UIViewRepresentable {
    let image: UIImage
    let onZoomChanged: @MainActor (Bool) -> Void

    func makeUIView(context: Context) -> ImageScrollView {
        let scrollView = ImageScrollView()
        scrollView.minimumZoomScale = 1
        scrollView.maximumZoomScale = 4
        scrollView.bouncesZoom = true
        scrollView.alwaysBounceHorizontal = false
        scrollView.alwaysBounceVertical = false
        scrollView.showsHorizontalScrollIndicator = false
        scrollView.showsVerticalScrollIndicator = false
        scrollView.backgroundColor = .clear
        scrollView.contentInsetAdjustmentBehavior = .never
        scrollView.delegate = scrollView
        scrollView.imageView.image = image
        scrollView.addSubview(scrollView.imageView)
        scrollView.isScrollEnabled = true
        scrollView.panGestureRecognizer.isEnabled = false
        let tap = UITapGestureRecognizer(target: scrollView, action: #selector(ImageScrollView.toggleZoom(_:)))
        tap.numberOfTapsRequired = 2
        scrollView.addGestureRecognizer(tap)
        return scrollView
    }

    func updateUIView(_ scrollView: ImageScrollView, context: Context) {
        scrollView.onZoomChanged = onZoomChanged
    }

    final class ImageScrollView: UIScrollView, UIScrollViewDelegate {
        let imageView = UIImageView()
        var onZoomChanged: (@MainActor (Bool) -> Void)?
        private var viewportSize: CGSize = .zero
        private var wasZoomed = false

        override func layoutSubviews() {
            super.layoutSubviews()
            guard bounds.size != viewportSize, !bounds.isEmpty, let image = imageView.image,
                  image.size.width > 0, image.size.height > 0 else { return }
            viewportSize = bounds.size
            zoomScale = minimumZoomScale
            updateZoomState(false)
            let fittedSize = AVMakeRect(aspectRatio: image.size, insideRect: bounds).size
            imageView.frame = CGRect(origin: .zero, size: fittedSize)
            contentSize = fittedSize
            centerImage()
            contentOffset = CGPoint(x: -contentInset.left, y: -contentInset.top)
        }

        func viewForZooming(in scrollView: UIScrollView) -> UIView? { imageView }

        func scrollViewDidZoom(_ scrollView: UIScrollView) {
            centerImage()
            updateZoomState(zoomScale > 1.01)
        }

        private func updateZoomState(_ zoomed: Bool) {
            panGestureRecognizer.isEnabled = zoomed
            guard wasZoomed != zoomed else { return }
            wasZoomed = zoomed
            onZoomChanged?(zoomed)
        }

        private func centerImage() {
            let x = max(0, (bounds.width - contentSize.width) / 2)
            let y = max(0, (bounds.height - contentSize.height) / 2)
            contentInset = UIEdgeInsets(top: y, left: x, bottom: y, right: x)
        }

        @objc func toggleZoom(_ tap: UITapGestureRecognizer) {
            if zoomScale > 1.01 {
                setZoomScale(minimumZoomScale, animated: true)
            } else {
                let point = tap.location(in: imageView)
                let width = bounds.width / 2.5
                let height = bounds.height / 2.5
                zoom(to: CGRect(x: point.x - width / 2, y: point.y - height / 2,
                                width: width, height: height), animated: true)
            }
        }
    }
}

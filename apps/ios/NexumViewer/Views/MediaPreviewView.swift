import SwiftUI
import AVKit
import NexumViewerCore

struct FlowLayout: Layout {
    let spacing: CGFloat

    private func columns(_ width: CGFloat?, count: Int) -> Int {
        guard let width, width.isFinite else { return max(1, count) }
        return max(1, min(count, Int((width + spacing) / (AttachmentTile.side + spacing))))
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard !subviews.isEmpty else { return .zero }
        let count = columns(proposal.width, count: subviews.count)
        let rows = (subviews.count + count - 1) / count
        let step = AttachmentTile.side + spacing
        return CGSize(width: CGFloat(count) * step - spacing, height: CGFloat(rows) * step - spacing)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let count = columns(bounds.width, count: subviews.count)
        let step = AttachmentTile.side + spacing
        for (index, view) in subviews.enumerated() {
            view.place(at: CGPoint(x: bounds.minX + CGFloat(index % count) * step,
                                   y: bounds.minY + CGFloat(index / count) * step),
                       anchor: .topLeading, proposal: .unspecified)
        }
    }
}

struct AttachmentTile: View {
    nonisolated static let side: CGFloat = 96
    let name: String
    let kind: FileKind?
    let bytes: Int?
    let media: FilePreview.Media?
    let image: UIImage?

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 12, style: .continuous)
        ZStack {
            if let image {
                Image(uiImage: image).resizable().scaledToFill()
                    .frame(width: Self.side, height: Self.side).clipped()
                if media == .video {
                    Image(systemName: "play.fill").foregroundStyle(.white)
                        .frame(width: 36, height: 36).background(.black.opacity(0.6), in: Circle())
                }
            } else {
                VStack(spacing: 3) {
                    let icon = switch media {
                    case .video: "play.circle.fill"
                    case .image: "photo"
                    case nil: kind == .directory ? "folder" : "doc"
                    }
                    Image(systemName: icon)
                        .font(.system(size: 28)).foregroundStyle(AppTheme.file(kind))
                    Text(verbatim: name).font(.caption).lineLimit(2).multilineTextAlignment(.center)
                    if let bytes {
                        Text(ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file))
                            .font(.caption2).foregroundStyle(AppTheme.textMuted).lineLimit(1)
                    }
                }
                .padding(6)
            }
        }
        .frame(width: Self.side, height: Self.side)
        .background(AppTheme.surfaceElevated)
        .clipShape(shape)
        .overlay { shape.strokeBorder(AppTheme.border, lineWidth: 1) }
        .contentShape(shape)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(name)
    }
}

enum MediaLightboxSource {
    case loaded(FilePreview)
    case remote(peerID: String, workspaceID: String, sessionID: String?, path: String,
                displayPath: String?, media: FilePreview.Media)
}

struct MediaLightboxRequest: Identifiable {
    let id = UUID()
    let source: MediaLightboxSource
}

private struct OpenMediaLightboxKey: EnvironmentKey {
    static let defaultValue: (@MainActor (MediaLightboxRequest) -> Void)? = nil
}

extension EnvironmentValues {
    var openMediaLightbox: (@MainActor (MediaLightboxRequest) -> Void)? {
        get { self[OpenMediaLightboxKey.self] }
        set { self[OpenMediaLightboxKey.self] = newValue }
    }
}

extension View {
    func mediaLightboxHost(store: PeerDirectoryStore) -> some View {
        modifier(MediaLightboxHost(store: store))
    }
}

private struct MediaLightboxHost: ViewModifier {
    let store: PeerDirectoryStore
    @State private var request: MediaLightboxRequest?

    func body(content: Content) -> some View {
        content
            .environment(\.openMediaLightbox, { newRequest in
                guard store.canEdit, request == nil else { return }
                request = newRequest
            })
            .fullScreenCover(item: $request) { request in
                switch request.source {
                case .loaded(let preview):
                    MediaLightbox(preview: preview)
                case let .remote(peerID, workspaceID, sessionID, path, displayPath, media):
                    RemoteMediaLightbox(store: store, peerID: peerID, workspaceID: workspaceID,
                                        sessionID: sessionID, path: path, displayPath: displayPath, media: media)
                }
            }
            .onChange(of: store.canEdit) {
                if !store.canEdit { request = nil }
            }
    }
}

private struct RemoteMediaLightbox: View {
    let store: PeerDirectoryStore
    let peerID: String
    let workspaceID: String
    let sessionID: String?
    let path: String
    let displayPath: String?
    let media: FilePreview.Media
    @Environment(\.dismiss) private var dismiss
    @State private var preview: FilePreview?
    @State private var failure: String?

    var body: some View {
        Group {
            if let preview {
                MediaLightbox(preview: preview)
            } else {
                VStack {
                    if let failure {
                        ContentUnavailableView(failure, systemImage: media == .image ? "photo" : "video.slash")
                    } else {
                        ProgressView()
                    }
                    Button("閉じる") { dismiss() }
                }
                .padding()
            }
        }
        .task { await load() }
    }

    private func load() async {
        guard preview == nil, failure == nil else { return }
        do {
            let result = try await store.memberClient().filePreview(workspaceID: workspaceID, sessionID: sessionID,
                                                                     path: path, peerID: peerID,
                                                                     displayPath: displayPath)
            guard !Task.isCancelled, store.canEdit else { return }
            preview = result
        } catch {
            if !Task.isCancelled { failure = FilePreview.errorMessage(error) }
        }
    }
}

struct MediaLightbox: View {
    let preview: FilePreview
    @Environment(\.dismiss) private var dismiss
    @State private var fadingOut = false
    @State private var isZoomed = false
    @State private var dismissOffset: CGFloat = 0
    @GestureState private var trackingDismissDrag = false
    @State private var dismissDragInvalidated = false
    private let image: UIImage?

    init(preview: FilePreview) {
        self.preview = preview
        if case .image(let data) = preview {
            image = UIImage(data: data)
        } else {
            image = nil
        }
    }

    var body: some View {
        let mediaOpacity = max(0.4, 1 - Double(dismissOffset) / 500)
        ZStack(alignment: .topTrailing) {
            Color.black.opacity(max(0.2, 1 - Double(dismissOffset) / 300)).ignoresSafeArea()
            if let image {
                ZoomableImageView(image: image) { isZoomed = $0 }
                    .ignoresSafeArea()
                    .opacity(mediaOpacity)
                    .offset(y: dismissOffset)
                    .simultaneousGesture(dismissGesture(topOnly: isZoomed))
                    .onChange(of: isZoomed) { if isZoomed { dismissOffset = 0 } }
            } else if case .video = preview {
                MediaPreviewView(preview: preview, autoplay: true)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .opacity(mediaOpacity)
                    .offset(y: dismissOffset)
                    .simultaneousGesture(dismissGesture(topOnly: true))
            } else {
                ContentUnavailableView("表示できません。形式やサイズを PC で確認してください。", systemImage: "photo")
                    .preferredColorScheme(.dark)
            }
            Button("閉じる", systemImage: "xmark") { close() }
                .labelStyle(.iconOnly)
                .font(.system(size: 16, weight: .semibold))
                .foregroundStyle(.white)
                .frame(width: 36, height: 36)
                .background(Color.white.opacity(0.2), in: Circle())
                .background(Color.black.opacity(0.65), in: Circle())
                .overlay { Circle().stroke(Color.white.opacity(0.28), lineWidth: 1) }
                .padding()
        }
        .onGeometryChange(for: CGSize.self) { $0.size } action: { _ in
            if trackingDismissDrag { dismissDragInvalidated = true }
            dismissOffset = 0
        }
        .onChange(of: trackingDismissDrag) {
            if !trackingDismissDrag {
                dismissDragInvalidated = false
                if dismissOffset > 0, !fadingOut {
                    withAnimation(.spring(duration: 0.25)) { dismissOffset = 0 }
                }
            }
        }
        .opacity(fadingOut ? 0 : 1)
        .allowsHitTesting(!fadingOut)
        .presentationBackground(.clear)
    }

    private func close() {
        guard !fadingOut else { return }
        withAnimation(.easeOut(duration: 0.2)) {
            fadingOut = true
        } completion: {
            var transaction = Transaction()
            transaction.disablesAnimations = true
            withTransaction(transaction) { dismiss() }
        }
    }

    private func dismissGesture(topOnly: Bool) -> some Gesture {
        DragGesture(minimumDistance: 12, coordinateSpace: .local)
            .updating($trackingDismissDrag) { _, tracking, _ in tracking = true }
            .onChanged { value in
                guard !dismissDragInvalidated else { return }
                let height = value.translation.height
                if (!topOnly || value.startLocation.y < 140),
                   height > 12, height > abs(value.translation.width) * 1.2 {
                    dismissOffset = height
                } else {
                    dismissOffset = 0
                }
            }
            .onEnded { value in
                guard !dismissDragInvalidated, dismissOffset > 0 else { return }
                if value.translation.height > 90 || value.predictedEndTranslation.height > 180 {
                    close()
                } else {
                    withAnimation(.spring(duration: 0.25)) { dismissOffset = 0 }
                }
            }
    }
}

struct MediaPreviewView: View {
    let preview: FilePreview
    var autoplay = false
    @Environment(\.openMediaLightbox) private var openMediaLightbox
    @State private var video: TemporaryVideo?
    @State private var player: AVPlayer?
    @State private var failed = false

    var body: some View {
        switch preview {
        case .image(let data):
            if let image = UIImage(data: data) {
                Button {
                    KeyboardDismiss.close()
                    openMediaLightbox?(.init(source: .loaded(preview)))
                } label: {
                    Image(uiImage: image).resizable().scaledToFit()
                        .frame(maxWidth: 320, maxHeight: 240)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("画像を拡大")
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
                    if autoplay { player?.play() }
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
        private var normalizedCenter = CGPoint(x: 0.5, y: 0.5)
        private var fittingImage = false
        private var wasZoomed = false

        override func layoutSubviews() {
            let relativeZoom = zoomScale / minimumZoomScale
            super.layoutSubviews()
            guard bounds.size != viewportSize, !bounds.isEmpty, let image = imageView.image,
                  image.size.width > 0, image.size.height > 0 else { return }

            fittingImage = true
            viewportSize = bounds.size
            zoomScale = minimumZoomScale
            let fittedSize = AVMakeRect(aspectRatio: image.size, insideRect: bounds).size
            imageView.frame = CGRect(origin: .zero, size: fittedSize)
            contentSize = fittedSize
            zoomScale = min(maximumZoomScale, max(minimumZoomScale, minimumZoomScale * relativeZoom))
            centerImage()

            let x = normalizedCenter.x * contentSize.width - bounds.width / 2
            let y = normalizedCenter.y * contentSize.height - bounds.height / 2
            contentOffset = CGPoint(x: min(max(x, -contentInset.left), contentSize.width - bounds.width + contentInset.right),
                                    y: min(max(y, -contentInset.top), contentSize.height - bounds.height + contentInset.bottom))
            fittingImage = false
            rememberCenter()
            updateZoomState()
        }

        func viewForZooming(in scrollView: UIScrollView) -> UIView? { imageView }

        func scrollViewDidZoom(_ scrollView: UIScrollView) {
            guard !fittingImage, bounds.size == viewportSize else { return }
            centerImage()
            rememberCenter()
            updateZoomState()
        }

        func scrollViewDidScroll(_ scrollView: UIScrollView) {
            guard !fittingImage, bounds.size == viewportSize else { return }
            rememberCenter()
        }

        private func rememberCenter() {
            guard contentSize.width > 0, contentSize.height > 0 else { return }
            let x = (contentOffset.x + viewportSize.width / 2) / contentSize.width
            let y = (contentOffset.y + viewportSize.height / 2) / contentSize.height
            normalizedCenter = CGPoint(x: min(1, max(0, x)), y: min(1, max(0, y)))
        }

        private func updateZoomState() {
            let zoomed = zoomScale / minimumZoomScale > 1.01
            guard wasZoomed != zoomed else { return }
            wasZoomed = zoomed
            panGestureRecognizer.isEnabled = zoomed
            DispatchQueue.main.async { [weak self] in
                guard let self, wasZoomed == zoomed else { return }
                onZoomChanged?(zoomed)
            }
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

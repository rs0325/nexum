import SwiftUI
import AVFoundation

struct QRScannerSheet: View {
    let scanned: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var ready = false
    @State private var unavailable = false

    var body: some View {
        NavigationStack {
            Group {
                if unavailable {
                    ContentUnavailableView {
                        Label("カメラを利用できません", systemImage: "camera.fill")
                    } description: {
                        Text("設定でカメラへのアクセスを許可するか、招待 URI を入力してください。")
                    } actions: {
                        Button("手入力に戻る") { dismiss() }
                    }
                } else if ready {
                    CameraPreview(scanned: scanned) { unavailable = true }
                } else {
                    ProgressView("カメラを準備中…")
                }
            }
            .navigationTitle("招待 QR コードを読み取る")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("閉じる") { dismiss() }
                }
            }
            .task {
                #if targetEnvironment(simulator)
                unavailable = true
                #else
                if await AVCaptureDevice.requestAccess(for: .video) {
                    ready = true
                } else {
                    unavailable = true
                }
                #endif
            }
        }
    }
}

private struct CameraPreview: UIViewControllerRepresentable {
    let scanned: (String) -> Void
    let failed: () -> Void

    func makeUIViewController(context: Context) -> ScannerController {
        let controller = ScannerController()
        controller.scanned = scanned
        controller.failed = failed
        return controller
    }

    func updateUIViewController(_ controller: ScannerController, context: Context) {}
}

// 構成完了後の開始・停止は同一の直列キューで実行する。
private final class Capture: @unchecked Sendable {
    let session = AVCaptureSession()
    private let queue = DispatchQueue(label: "viewer.camera")

    func start() { queue.async { self.session.startRunning() } }
    func stop() { queue.async { self.session.stopRunning() } }
}

private final class ScannerController: UIViewController, @preconcurrency AVCaptureMetadataOutputObjectsDelegate {
    var scanned: ((String) -> Void)?
    var failed: (() -> Void)?
    private let capture = Capture()
    private var preview: AVCaptureVideoPreviewLayer?

    override func viewDidLoad() {
        super.viewDidLoad()
        let session = capture.session
        let output = AVCaptureMetadataOutput()
        guard let device = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: device), session.canAddInput(input)
        else { unavailable(); return }
        session.addInput(input)
        guard session.canAddOutput(output) else { unavailable(); return }
        session.addOutput(output)
        guard output.availableMetadataObjectTypes.contains(.qr) else { unavailable(); return }
        output.setMetadataObjectsDelegate(self, queue: .main)
        output.metadataObjectTypes = [.qr]
        let layer = AVCaptureVideoPreviewLayer(session: session)
        layer.videoGravity = .resizeAspectFill
        view.layer.addSublayer(layer)
        preview = layer
    }

    private func unavailable() {
        Task { @MainActor in failed?() }
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        preview?.frame = view.bounds
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        if preview != nil { capture.start() }
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        capture.stop()
    }

    func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput metadataObjects: [AVMetadataObject],
                        from connection: AVCaptureConnection) {
        guard let code = metadataObjects.first as? AVMetadataMachineReadableCodeObject,
              let value = code.stringValue, let scanned else { return }
        self.scanned = nil
        scanned(value)
    }
}

// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "NexumViewerCore",
    platforms: [.iOS(.v17), .macOS(.v14)],
    products: [.library(name: "NexumViewerCore", targets: ["NexumViewerCore"])],
    targets: [
        .target(name: "NexumViewerCore"),
        .testTarget(name: "NexumViewerCoreTests", dependencies: ["NexumViewerCore"]),
    ]
)

// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "SwarmHubCore",
    platforms: [
        .iOS(.v18),
        .macOS(.v14),
    ],
    products: [
        .library(
            name: "SwarmHubCore",
            targets: ["SwarmHubCore"]
        ),
    ],
    targets: [
        .target(
            name: "SwarmHubCore"
        ),
        .testTarget(
            name: "SwarmHubCoreTests",
            dependencies: ["SwarmHubCore"]
        ),
    ]
)

// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "SwarmHubCore",
    defaultLocalization: "en",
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
            name: "SwarmHubCore",
            resources: [
                .process("Resources"),
            ]
        ),
        .testTarget(
            name: "SwarmHubCoreTests",
            dependencies: ["SwarmHubCore"]
        ),
    ]
)

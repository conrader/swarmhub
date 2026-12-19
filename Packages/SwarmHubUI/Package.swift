// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "SwarmHubUI",
    platforms: [
        .iOS(.v18),
        .macOS(.v14),
    ],
    products: [
        .library(
            name: "SwarmHubUI",
            targets: ["SwarmHubUI"]
        ),
    ],
    dependencies: [
        .package(path: "../SwarmHubCore"),
    ],
    targets: [
        .target(
            name: "SwarmHubUI",
            dependencies: [
                .product(name: "SwarmHubCore", package: "SwarmHubCore"),
            ]
        ),
        .testTarget(
            name: "SwarmHubUITests",
            dependencies: [
                "SwarmHubUI",
                .product(name: "SwarmHubCore", package: "SwarmHubCore"),
            ]
        ),
    ]
)

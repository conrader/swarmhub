// swift-tools-version: 6.0
import Foundation
import PackageDescription

let docs = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("docs")
let otherDocs = (try? FileManager.default.contentsOfDirectory(atPath: docs.path))?.filter { $0 != "releases" }.map { "docs/" + $0 } ?? []

let package = Package(
    name: "AgentApp",
    defaultLocalization: "en",
    platforms: [.macOS(.v14)],
    products: [.executable(name: "AgentApp", targets: ["AgentApp"])],
    dependencies: [
        .package(url: "https://github.com/sparkle-project/Sparkle", exact: "2.10.0"),
        .package(path: "Packages/SwarmHubCore"),
        .package(path: "Packages/SwarmHubUI")
    ],
    targets: [
        // Vendored, pinned BotAvatarsKit (MIT, see Vendor/BotAvatarsKit/VENDORED.md); Swift 5 mode, the app stays Swift 6.
        .target(
            name: "BotAvatarsKit",
            path: "Vendor/BotAvatarsKit/Sources/BotAvatarsKit",
            swiftSettings: [.unsafeFlags(["-swift-version", "5"])]
        ),
        .executableTarget(
            name: "AgentApp",
            dependencies: [
                "BotAvatarsKit",
                .product(name: "SwarmHubCore", package: "SwarmHubCore"),
                .product(name: "SwarmHubUI", package: "SwarmHubUI"),
                .product(name: "Sparkle", package: "Sparkle")
            ],
            path: ".",
            // Output folders too: dist/ holds packaged .app bundles whose Sparkle nibs/lproj SwiftPM would treat as resources
            // (hidden .build* folders, incl. .build-release, are skipped by SwiftPM anyway). Guarded by PackageManifestTests.
            exclude: ["Tests", "scripts", "Vendor", "Packages", "dist", "Apps", "HerdrWorkspace", "README.md"] + otherDocs,
            sources: ["Sources/AgentApp"],
            resources: [.process("Resources/Localization"), .copy("Resources/Avatars"), .copy("Resources/Samples"), .copy("Resources/BrowserBox"), .copy("Resources/ChromeExtension"), .copy("Resources/OperationalApprovals.txt"), .copy("Resources/AppIcon/ThemeIcons"), .copy("docs/releases")],
            linkerSettings: [.unsafeFlags(["-Xlinker", "-rpath", "-Xlinker", "@executable_path/../Frameworks",
                                          "-Xlinker", "-rpath", "-Xlinker", "@executable_path"])]
        ),
        .testTarget(
            name: "AgentAppTests",
            dependencies: [
                "AgentApp",
                "BotAvatarsKit",
                .product(name: "SwarmHubCore", package: "SwarmHubCore"),
                .product(name: "SwarmHubUI", package: "SwarmHubUI")
            ],
            path: "Tests/AgentAppTests"
        )
    ]
)

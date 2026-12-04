// swift-tools-version: 6.0
// The vendored kit as a package of its own, for SwarmHub for iPhone (Apps/iOS/SwarmHub.xcodeproj refers to it).
// The Mac app builds the same sources as a target of the root Package.swift. Swift 5 language mode, like there.
import PackageDescription

let package = Package(
    name: "BotAvatarsKit",
    platforms: [.iOS(.v18), .macOS(.v14)],
    products: [.library(name: "BotAvatarsKit", targets: ["BotAvatarsKit"])],
    targets: [
        .target(name: "BotAvatarsKit", path: "Sources/BotAvatarsKit", swiftSettings: [.swiftLanguageMode(.v5)])
    ]
)

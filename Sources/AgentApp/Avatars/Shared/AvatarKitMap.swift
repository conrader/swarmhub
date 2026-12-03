import Foundation
#if canImport(BotAvatarsKit)
// SwarmHub for iPhone compiles the kit into the app itself (Apps/iOS), so there is no module to import there.
@preconcurrency import BotAvatarsKit
#endif

/// Grok shape word → the BotAvatarsKit body drawn for it. The word stays the stored truth; the body is resolved at
/// render. Where the kit has no matching body the nearest one is used and flagged `approximate`:
/// gem → hexagon (as hex), leaf → drop (as teardrop), shield → alien (a head with a chin), cylinder → pill (flat).
enum AvatarKitMap {
    struct Body: Equatable, Sendable {
        let type: BotAvatarType
        let approximate: Bool
    }

    private static let close: [String: BotAvatarType] = [
        "blob": .blob, "cloud": .cloud, "hex": .hexagon, "teardrop": .drop, "wedge": .triangle, "clover": .clover, "flower": .flower,
        "star": .star, "pebble": .pebble, "tablet": .square, "square": .square, "squircle": .square
    ]
    private static let approximations: [String: BotAvatarType] = [
        "gem": .hexagon, "leaf": .drop, "shield": .alien, "cylinder": .pill,
        "bean": .pebble, "egg": .pebble, "capsule": .pill, "crystal": .hexagon, "dome": .ghost, "arch": .ghost,
        "sparkle": .star, "heart": .circle, "house": .square
    ]

    static func body(for shape: String) -> Body {
        if let type = BotAvatarType(rawValue: shape) { return Body(type: type, approximate: false) }
        if let type = close[shape] { return Body(type: type, approximate: false) }
        return Body(type: approximations[shape] ?? .blob, approximate: true)
    }

    /// One choice per native body. Imported Grok aliases still resolve, but are never repeated in the picker.
    static let pickerShapes = BotAvatarType.allCases.map(\.rawValue)

    /// The kit's 0–1 animation seed from the bot's look seed, so marks of different bots do not blink in lockstep.
    static func kitSeed(_ seed: String) -> Double { Double(GrokDefaultLook.fnv1a(seed)) / 4_294_967_296 }
}

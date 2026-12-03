import Foundation

/// A Grok-style bot mark as Grok stores it: a shape word and a colour word, kept verbatim (open sets, never kit enums).
/// The body the kit draws is resolved at render time (`AvatarKitMap`); these words stay the stored truth.
struct AvatarMark: Codable, Equatable, Hashable, Sendable {
    var shape: String
    var colour: String
}

/// Imported Grok shape words plus the native bodies offered by the app's picker, all case-sensitive.
enum AvatarShape {
    static let grok: [String] = [
        "blob", "pebble", "bean", "egg", "squircle", "tablet", "capsule", "cylinder", "hex", "gem", "crystal", "wedge", "shield",
        "dome", "arch", "cloud", "teardrop", "leaf", "square", "sparkle", "clover", "flower", "heart", "house", "star"
    ]
    static let valid = grok + AvatarKitMap.pickerShapes.filter { !grok.contains($0) }
    static func isValid(_ word: String) -> Bool { valid.contains(word) }
}

/// Grok's 11 picker colours (Konrad's swatches); black shows white in dark mode.
enum AvatarColour: String, CaseIterable, Sendable {
    case black, brown, red, orange, yellow, green, cyan, blue, violet, magenta, gray

    var hex: String {
        switch self {
        case .black: "#000000"; case .brown: "#936439"; case .red: "#FF263C"; case .orange: "#FF6700"
        case .yellow: "#FF9800"; case .green: "#00C972"; case .cyan: "#00BCA6"; case .blue: "#1084FE"
        case .violet: "#9159FE"; case .magenta: "#FF309B"; case .gray: "#777777"
        }
    }

    /// The fill on screen: black flips to white in dark mode, every other colour is its swatch.
    func hex(dark: Bool) -> String { self == .black && dark ? "#FFFFFF" : hex }
}

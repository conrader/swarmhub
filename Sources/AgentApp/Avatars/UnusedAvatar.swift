import Foundation
@preconcurrency import BotAvatarsKit

/// The avatar a new bot starts with when nobody chose one: one that no other bot has, as long as there is one. Two
/// marks are the same avatar when they draw the same body in the same colour, whatever their words ("hex" and
/// "hexagon", "tablet" and "square").
enum UnusedAvatar {
    struct Drawn: Hashable, Sendable {
        let body: BotAvatarType
        let colour: AvatarColour
        init(shape: String, colour: AvatarColour) { body = AvatarKitMap.body(for: shape).type; self.colour = colour }
    }

    /// Every body the picker offers, in every colour but black (as Grok's own default look).
    static let shapes = AvatarKitMap.pickerShapes
    static let colours = GrokDefaultLook.colours
    static var paletteSize: Int { shapes.count * colours.count }

    /// The least used mark beside `looks`, so an unused one until all are taken, then each again in turn. Among
    /// equals the body and colour seen least win, and `seed` (the new bot's id) decides the rest, so two Macs with
    /// the same bots choose the same one. A valid `shape` or `colour` word is kept and only the other is chosen;
    /// `preferred` is taken as it is while no bot has it. Classic avatars are not marks and take none.
    static func mark(besides looks: [AvatarLook], seed: String, shape: String? = nil, colour: String? = nil,
                     preferred: AvatarMark? = nil) -> AvatarMark {
        var uses: [Drawn: Int] = [:], bodies: [BotAvatarType: Int] = [:], tints: [AvatarColour: Int] = [:]
        for case .mark(let shape, let colour) in looks {
            let drawn = Drawn(shape: shape, colour: colour)
            uses[drawn, default: 0] += 1; bodies[drawn.body, default: 0] += 1; tints[colour, default: 0] += 1
        }
        if let preferred, AvatarShape.isValid(preferred.shape), let colour = AvatarColour(rawValue: preferred.colour),
           uses[Drawn(shape: preferred.shape, colour: colour)] == nil { return preferred }
        let shapes = shape.flatMap { AvatarShape.isValid($0) ? [$0] : nil } ?? Self.shapes
        let colours = colour.flatMap(AvatarColour.init(rawValue:)).map { [$0] } ?? Self.colours
        var best: (mark: AvatarMark, rank: (Int, Int, UInt32))?
        for shape in shapes {
            for colour in colours {
                let drawn = Drawn(shape: shape, colour: colour)
                let rank = (uses[drawn, default: 0], bodies[drawn.body, default: 0] + tints[colour, default: 0],
                            GrokDefaultLook.fnv1a("\(shape)/\(colour.rawValue)/\(seed)"))
                if let best, best.rank <= rank { continue }
                best = (AvatarMark(shape: shape, colour: colour.rawValue), rank)
            }
        }
        return best?.mark ?? GrokDefaultLook.mark(for: seed)
    }
}

extension AppStore {
    /// The avatar for a new bot that is not among `bots` yet; the ones the person removed are free again.
    func unusedAvatar(seed: String, shape: String? = nil, colour: String? = nil, preferred: AvatarMark? = nil) -> AvatarMark {
        UnusedAvatar.mark(besides: bots.map(\.avatarLook), seed: seed, shape: shape, colour: colour, preferred: preferred)
    }
}

import Foundation

/// What a bot shows: a mark (a valid shape word and one of the 11 colours) or a classic app avatar.
enum AvatarLook: Equatable, Sendable {
    case mark(shape: String, colour: AvatarColour)
    case classic(BotAvatarName)

    /// No mark → the classic avatar; else each field is the stored word if exactly valid, otherwise derived from `seed`.
    static func resolve(mark: AvatarMark?, classic: BotAvatarName, seed: String) -> AvatarLook {
        guard let mark else { return .classic(classic) }
        let effective = effectiveMark(shape: mark.shape, colour: mark.colour, seed: seed)
        return .mark(shape: effective.shape, colour: AvatarColour(rawValue: effective.colour) ?? .gray)
    }

    /// The words Grok would draw: each stored word when valid (case-sensitive), else the id-derived default for that field.
    static func effectiveMark(shape: String?, colour: String?, seed: String) -> AvatarMark {
        let derived = GrokDefaultLook.mark(for: seed)
        let shape = shape.flatMap { AvatarShape.isValid($0) ? $0 : nil } ?? derived.shape
        let colour = colour.flatMap { AvatarColour(rawValue: $0) != nil ? $0 : nil } ?? derived.colour
        return AvatarMark(shape: shape, colour: colour)
    }
}

extension Bot {
    /// The id Grok derives a default look from: the Grok source id verbatim, else this bot's id in lower case.
    var avatarSeed: String { grokSourceID ?? id.uuidString.lowercased() }
    var avatarLook: AvatarLook { AvatarLook.resolve(mark: avatarMark, classic: avatarName, seed: avatarSeed) }
}

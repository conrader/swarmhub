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

extension AvatarLook {
    /// The id a workspace bot's look derives from: the seed the Mac stored with its look (a Grok import's source id),
    /// else the bot's id in lower case, which is what the Mac's `Bot.avatarSeed` is for a bot it created.
    static func seed(stored: String?, botID: String) -> String { stored ?? botID.lowercased() }

    /// What a workspace bot shows, from the look the Mac stored there (`/api/app/layout`): its mark, else its classic
    /// avatar (an unknown name is the Mac's default face). With no look at all, the mark the Mac gives a new bot.
    static func stored(avatarName: String?, mark: AvatarMark?, seed: String) -> AvatarLook {
        let classic = avatarName.flatMap(BotAvatarName.init(rawValue:)) ?? .faceCoral
        if mark == nil && avatarName == nil { return resolve(mark: GrokDefaultLook.mark(for: seed), classic: classic, seed: seed) }
        return resolve(mark: mark, classic: classic, seed: seed)
    }
}

/// A classic app avatar: a flat face drawn in code, or one of the bundled pictures (`Resources/Avatars`).
enum BotAvatarName: String, Codable, CaseIterable, Identifiable {
    case faceCoral, faceSky, faceMint, faceSun, faceLilac, faceRose
    case faceOcean, faceLime, facePeach, faceBlue, facePlum, faceSand
    case robot, blob, bubble, headphones, fox, planet, coffee, octopus, pebble
    var id: String { rawValue }
    var isFlatFace: Bool { rawValue.hasPrefix("face") }
    var displayName: String {
        switch self {
        case .faceCoral: "Coral"; case .faceSky: "Sky"; case .faceMint: "Mint"; case .faceSun: "Sun"
        case .faceLilac: "Lilac"; case .faceRose: "Rose"; case .faceOcean: "Ocean"; case .faceLime: "Lime"
        case .facePeach: "Peach"; case .faceBlue: "Blue"; case .facePlum: "Plum"; case .faceSand: "Sand"
        default: rawValue.capitalized
        }
    }
}

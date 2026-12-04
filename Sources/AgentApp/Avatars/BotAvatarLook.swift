import Foundation

extension Bot {
    /// The id Grok derives a default look from: the Grok source id verbatim, else this bot's id in lower case.
    var avatarSeed: String { grokSourceID ?? id.uuidString.lowercased() }
    var avatarLook: AvatarLook { AvatarLook.resolve(mark: avatarMark, classic: avatarName, seed: avatarSeed) }
}

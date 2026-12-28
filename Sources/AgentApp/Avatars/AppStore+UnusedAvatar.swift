import Foundation

extension AppStore {
    /// The avatar for a new bot that is not among `bots` yet; the ones the person removed are free again.
    func unusedAvatar(seed: String, shape: String? = nil, colour: String? = nil, preferred: AvatarMark? = nil) -> AvatarMark {
        UnusedAvatar.mark(besides: bots.map(\.avatarLook), seed: seed, shape: shape, colour: colour, preferred: preferred)
    }
}

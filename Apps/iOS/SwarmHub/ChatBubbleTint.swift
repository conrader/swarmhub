import SwiftUI

/// The colour behind the person's own words in a bot's chat: a wash of the bot's avatar, the very one the Mac draws
/// (`BotTint.words`). It is pale on light and deep on dark, so the words on it are the ordinary text colour.
struct ChatBubbleTint: Equatable, Sendable {
    let light: RGB, dark: RGB

    /// Where no bot is known: the Mac's neutral bubble.
    static let neutral = ChatBubbleTint(light: Palette.rgb(Palette.userBubble, dark: false), dark: Palette.rgb(Palette.userBubble, dark: true))

    init(light: RGB, dark: RGB) { self.light = light; self.dark = dark }

    init(avatar: BotListModel.Avatar) {
        let colour = Self.colour(of: avatar)
        self.init(light: BotTintPair.inChat(colour.light, dark: false).wordsSurface(dark: false),
                  dark: BotTintPair.inChat(colour.dark, dark: true).wordsSurface(dark: true))
    }

    /// The avatar's colour in each scheme, as the Mac's `Bot.avatarRGB`: its mark's, or a classic avatar's own accent. With
    /// none, the Mac takes its app accent, which the phone does not know; it takes the blue its exchange cards use.
    static func colour(of avatar: BotListModel.Avatar) -> (light: RGB, dark: RGB) {
        switch avatar.look {
        case .mark(_, let colour): return (colour.swatch(dark: false), colour.swatch(dark: true))
        case .classic:
            if let own = avatar.accent.flatMap(RGB.init(hex:)) { return (own, own) }
            return (Palette.rgb(Palette.blue, dark: false), Palette.rgb(Palette.blue, dark: true))
        }
    }

    var fill: Color { BotExchangePalette.adaptive(light: light.hex, dark: dark.hex) }
}

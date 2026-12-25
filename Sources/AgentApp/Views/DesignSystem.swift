import AppKit
import SwiftUI

enum AppTheme {
    static let defaultPreference = "Dark"
    static let defaultAccent = "Blue"
    static let accentNames = ["Clay", "Sage", "Blue", "Purple", "Pink", "Orange", "Teal", "Graphite"]

    static func accentColor(for name: String) -> Color {
        name == "Graphite" ? .primary : AppColor.adaptive(Palette.accents[name] ?? Palette.clay)
    }

    static func colorScheme(for preference: String) -> ColorScheme? {
        switch preference {
        case "Light": .light
        case "System": nil
        default: .dark
        }
    }
}

/// The native workspace uses the light and dark surfaces from the interactive preview.
enum AppColor {
    static let sidebar = adaptive(Palette.sidebar)
    static let chat = adaptive(Palette.chat)
    static let panel = adaptive(Palette.panel)
    static let card = adaptive(Palette.card)
    static let raised = adaptive(Palette.raised)
    static let separator = adaptive(Palette.separator)
    static let selection = adaptive(Palette.selection)
    static let inlineCodeFill = NSColor(name: nil) { appearance in
        if appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua {
            return .white.withAlphaComponent(0.05)
        }
        return NSColor(srgbRed: 15/255, green: 23/255, blue: 42/255, alpha: 0.045)
    }
    /// The line around a control that is not chosen: 3:1 on every surface above, so the control's edge can be seen.
    static let outline = adaptive(Palette.outline)
    /// What is written or drawn on a fill of the accent (the name on a chosen tile, the tick, a default button's label).
    static let onAccent = adaptive(Palette.onAccent)
    /// Small marks drawn straight on a surface: 4.5:1 on every one of them.
    static let mark = adaptive(Palette.mark)

    /// The near-black button: the one thing on a surface that asks the person to act.
    static let main = adaptive(Palette.main), onMain = adaptive(Palette.onMain)
    /// The half-point line and the soft shadow of everything that is raised.
    static let hairline = Color.primary.opacity(0.12), shadow = Color.black.opacity(0.10), hover = Color.primary.opacity(0.045)

    // The icon's faces, for tiles and marks.
    static let clay = adaptive(light: 0xD98F58, dark: 0xE0A070)
    static let sage = adaptive(light: 0x7FA079, dark: 0x8FAE8A)
    static let olive = adaptive(FactChipTone.olive.tint)
    // Three quiet companions, so a screen with several tiles is not all one colour.
    static let sky = adaptive(FactChipTone.update.tint)
    static let plum = adaptive(light: 0xA283B4, dark: 0xB79AC6)
    static let sand = adaptive(light: 0xC2A45A, dark: 0xD3B872)

    // States, as text and symbols on any surface above (4.5:1 or more): something is fine, or needs a look.
    static let text = adaptive(Palette.text), secondaryText = adaptive(Palette.secondaryText), quietText = adaptive(Palette.quietText)
    static let failure = adaptive(FactChipTone.failure.tint)
    static let good = adaptive(FactChipTone.good.tint)
    static let caution = adaptive(FactChipTone.caution.tint)

    static func adaptive(_ pair: Palette.Pair) -> Color { adaptive(light: pair.light, dark: pair.dark) }

    static func adaptive(light: UInt32, dark: UInt32) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            let value = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua ? dark : light
            return NSColor(
                srgbRed: CGFloat((value >> 16) & 0xff) / 255,
                green: CGFloat((value >> 8) & 0xff) / 255,
                blue: CGFloat(value & 0xff) / 255,
                alpha: 1
            )
        })
    }
}

/// Composite the chip over its own opaque card surface so the same caption works on every host.
enum FactChipTone: CaseIterable {
    case neutral, update, good, caution, olive, failure

    var tint: Palette.Pair {
        switch self {
        case .neutral: Palette.graphite
        case .update: (0x6F9BC0, 0x86AED0)
        case .good: (0x1B7044, 0x7FCF9F)
        case .caution: (0x9A5B0A, 0xE8B25C)
        case .olive: (0x5C5F4C, 0x8C8F78)
        case .failure: (0xB3261E, 0xFF9A92)
        }
    }

    func colors(dark: Bool) -> (background: RGB, ink: RGB) {
        let color = Palette.rgb(tint, dark: dark)
        let background = RGB(color.over(Palette.rgb(Palette.card, dark: dark), opacity: self == .neutral ? 0.07 : 0.14).hex)
        // Allow for rounding the resolved ink to an eight-bit sRGB token.
        return (background, RGB(color.readable(on: background, ratio: 4.55).hex))
    }
}

/// The four movements of the app. Motion says what arrived, what goes on, who needs the person, what is finished and
/// where something went; anything else does not move.
enum Motion: CaseIterable {
    /// Presses, menus, switches.
    case snap
    /// Changing place: selection, a message into the chat, a panel.
    case move
    /// Arrival: a row in a new place, a decision into its line.
    case settle
    /// Text changes and first appearance.
    case fade

    var animation: Animation {
        switch self {
        case .snap: .spring(response: 0.24, dampingFraction: 0.86)
        case .move: .spring(response: 0.38, dampingFraction: 0.86)
        case .settle: .spring(response: 0.5, dampingFraction: 0.78)
        case .fade: .easeOut(duration: 0.14)
        }
    }

    /// With Reduce Motion places change with a fade.
    func reduced(_ reduceMotion: Bool) -> Animation { reduceMotion ? Motion.fade.animation : animation }
}

/// `withAnimation(.settle)` for one of the four movements.
@MainActor func withMotion(_ motion: Motion, _ change: () -> Void) {
    withAnimation(motion.reduced(NSWorkspace.shared.accessibilityDisplayShouldReduceMotion), change)
}

extension AvatarColour {
    /// The avatar's colour softened where the swatch is loud, as numbers, in one scheme. Black is drawn white on
    /// dark, and grey is grey: `BotTintPair` gives those a warm neutral.
    func swatch(dark: Bool) -> RGB {
        let pair: Palette.Pair = switch self {
        case .black: (0x000000, 0xFFFFFF)
        case .gray: (0x777777, 0x777777)
        case .brown: (0x936439, 0xB98A60)
        case .red: (0xD8344A, 0xF0707F)
        case .orange: (0xD9641A, 0xF08A45)
        case .yellow: (0xC47F00, 0xF0AE3C)
        case .green: (0x16935C, 0x4CC58F)
        case .cyan: (0x0F9080, 0x45C4B4)
        case .blue: (0x2A78D6, 0x5EA2F2)
        case .violet: (0x7E55D8, 0xA689F5)
        case .magenta: (0xD63A8A, 0xF272B0)
        }
        return Palette.rgb(pair, dark: dark)
    }
}

/// A bot's own colour, for everything it says: the wash and outline of its cards and its header (`fill`), and its
/// name and marks on them (`ink`, which reads at 4.5:1 on a card washed with `fill`). The rule is the same wherever
/// a bot speaks: in its own chat, and in a card that carries its words into another bot's chat.
struct BotTint: Equatable {
    let fill: Color, ink: Color
    /// The person's own words, the chosen row, the chosen card and the Send button in this bot's chat.
    let words: Color, selectedRow: Color, selectedCard: Color, send: Color

    init(light: BotTintPair, dark: BotTintPair) {
        func wash(_ surface: Palette.Pair, _ share: (Bool) -> Double) -> Color {
            AppColor.adaptive(light: light.wash(share(false), on: Palette.rgb(surface, dark: false), dark: false).hex,
                              dark: dark.wash(share(true), on: Palette.rgb(surface, dark: true), dark: true).hex)
        }
        words = wash(Palette.chat, BotTintPair.words); selectedRow = wash(Palette.sidebar, BotTintPair.row)
        selectedCard = wash(Palette.raised) { _ in 0.10 }
        send = AppColor.adaptive(light: light.send(dark: false).hex, dark: dark.send(dark: true).hex)
        fill = AppColor.adaptive(light: light.fill.hex, dark: dark.fill.hex); ink = AppColor.adaptive(light: light.ink.hex, dark: dark.ink.hex)
    }

    /// From the avatar's colour as drawn in each scheme.
    init(avatar: (light: RGB, dark: RGB)) {
        self.init(light: Self.pair(avatar.light, dark: false), dark: Self.pair(avatar.dark, dark: true))
    }

    /// Made once for each colour, so that a chat drawn again with the same bot does not look changed.
    @MainActor static func of(_ avatar: (light: RGB, dark: RGB)) -> BotTint {
        let key = [avatar.light, avatar.dark]
        if let known = made[key] { return known }
        let tint = BotTint(avatar: avatar)
        made[key] = tint
        return tint
    }
    @MainActor private static var made: [[RGB]: BotTint] = [:]

    /// One scheme's pair: the colour is chosen against the chat, and its ink also reads on the card surface.
    static func pair(_ avatar: RGB, dark: Bool) -> BotTintPair {
        BotTintPair(avatar: avatar, dark: dark, surface: Palette.rgb(Palette.chat, dark: dark), also: [Palette.rgb(Palette.card, dark: dark)])
    }

    /// What the app itself says in a card (a note that is no bot's words): the icon's olive.
    static let app = BotTint(avatar: (RGB(0x5C5F4C), RGB(0x8C8F78)))

    /// A card's surface and outline in this colour, over the chat.
    var wash: Color { fill.opacity(BotTintPair.wash) }
    var border: Color { fill.opacity(BotTintPair.border) }
}

extension Bot {
    /// The avatar's colour in each scheme: its mark's; a classic avatar's own accent, else the app's.
    func avatarRGB(accent: String) -> (light: RGB, dark: RGB) {
        switch avatarLook {
        case .mark(_, let colour):
            if let hex = sampleAvatarHex(for: colour), let sample = RGB(hex: hex) { (sample, sample) }
            else { (colour.swatch(dark: false), colour.swatch(dark: true)) }
        case .classic:
            if let own = accentColor.flatMap(RGB.init(hex:)) { (own, own) } else { (Palette.accent(accent, dark: false), Palette.accent(accent, dark: true)) }
        }
    }

    @MainActor var colours: BotTint { BotTint.of(avatarRGB(accent: UserDefaults.standard.string(forKey: "accent") ?? AppTheme.defaultAccent)) }
    /// The colour this bot carries through its chat, as a wash or an outline.
    @MainActor var tint: Color { colours.fill }
    /// The same colour as text.
    @MainActor var tintInk: Color { colours.ink }
}

struct AvatarImage: View {
    let name: BotAvatarName
    var body: some View {
        if name.isFlatFace {
            FlatBotFace(name: name)
        } else {
            Image(nsImage: AvatarAssets.image(named: name.rawValue)).resizable()
        }
    }
}

/// Avatar PNGs: the installed app's Resources/Avatars, the SwiftPM resource bundle next to the binary,
/// or the checkout when run from the package root (tests). `Image(_:bundle: .module)` cannot see them because
/// they are copied as a folder, and `Bundle.module` traps when the bundle is absent.
@MainActor private enum AvatarAssets {
    private static var cache: [String: NSImage] = [:]
    static func image(named name: String) -> NSImage {
        if let cached = cache[name] { return cached }
        let executable = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
        let candidates = [
            Bundle.main.resourceURL?.appending(path: "Avatars/\(name).png"),
            executable.appending(path: "AgentApp_AgentApp.bundle/Avatars/\(name).png"),
            executable.appending(path: "AgentApp.resources/Avatars/\(name).png"),
            URL(fileURLWithPath: FileManager.default.currentDirectoryPath).appending(path: "Resources/Avatars/\(name).png")
        ].compactMap { $0 }
        guard let image = candidates.lazy.compactMap(NSImage.init(contentsOf:)).first else { return NSImage(size: NSSize(width: 28, height: 28)) }
        cache[name] = image
        return image
    }
}

struct NeutralPrimaryButtonStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    static func backgroundOpacity(isEnabled: Bool, isPressed: Bool) -> Double {
        guard isEnabled else { return 0.12 }
        return isPressed ? 0.72 : 1
    }

    func makeBody(configuration: Configuration) -> some View {
        configuration.label.font(.system(size: 13, weight: .medium))
            .foregroundStyle(isEnabled ? AppColor.onMain : AppColor.secondaryText)
            .padding(.horizontal, 12).padding(.vertical, 6)
            .background(
                AppColor.main.opacity(Self.backgroundOpacity(isEnabled: isEnabled, isPressed: configuration.isPressed)),
                in: RoundedRectangle(cornerRadius: 7)
            )
    }
}

extension Color {
    /// `#RRGGBB` → Color; nil for anything else.
    init?(hex: String) {
        let digits = hex.hasPrefix("#") ? String(hex.dropFirst()) : hex
        guard digits.count == 6, let value = UInt32(digits, radix: 16) else { return nil }
        self.init(red: Double((value >> 16) & 0xFF) / 255, green: Double((value >> 8) & 0xFF) / 255, blue: Double(value & 0xFF) / 255)
    }
}

extension Notification.Name {
    static let toggleInfo = Notification.Name("AgentApp.toggleInfo")
    static let toggleSidebar = Notification.Name("AgentApp.toggleSidebar")
    static let newBot = Notification.Name("AgentApp.newBot")
    static let commandPalette = Notification.Name("AgentApp.commandPalette")
}

enum ReadingMetrics {
    static let width: CGFloat = 720
    static let typeSize: CGFloat = 15
    static let codeSize: CGFloat = 13
    static let editorRadius: CGFloat = 16

    static func gutter(for width: CGFloat) -> CGFloat {
        width <= 350 ? 12 : width < 520 ? 16 : 24
    }
}

/// Apply the same inset to the stream and dock without a geometry state update.
struct ReadingColumn: Layout {
    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let content = subviews.first else { return .zero }
        let width = min(proposal.width ?? ReadingMetrics.width, ReadingMetrics.width)
        let inner = max(0, width - 2 * ReadingMetrics.gutter(for: width))
        let child = content.sizeThatFits(.init(width: inner, height: proposal.height))
        return CGSize(width: width, height: child.height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard let content = subviews.first else { return }
        let inset = ReadingMetrics.gutter(for: bounds.width)
        content.place(at: CGPoint(x: bounds.minX + inset, y: bounds.minY),
                          proposal: .init(width: max(0, bounds.width - 2 * inset), height: bounds.height))
    }
}

struct ReadingInset: ViewModifier {
    func body(content: Content) -> some View {
        ReadingColumn { content.frame(maxWidth: .infinity) }
    }
}

extension EnvironmentValues {
    /// Keep transcript controls visible for assistive navigation and deterministic renders.
    @Entry var showTranscriptActions = false
    /// The colour of the bot whose chat this is: the person's own words and Send take it. nil in a group.
    @Entry var chatBotTint: BotTint? = nil
}

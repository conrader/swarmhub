import AppKit
@preconcurrency import BotAvatarsKit
import CryptoKit
import Foundation
import Intents
import SwiftUI
import UserNotifications

/// Renders a bot's exact avatar (`.mark` or `.classic`) inside a crisp color-tinted circular badge,
/// caches the rendered @2x PNG on disk, and attaches it to macOS notifications via `INSendMessageIntent`
/// (Communication Notification) with a safe `UNNotificationAttachment` fallback.
@MainActor
enum BotNotificationAvatar {
    /// Logical badge size in points; rendered at `2x` (`128×128` px) for sharp Retina notification banners.
    static let defaultSize: CGFloat = 64
    static let defaultScale: CGFloat = 2

    /// Whether the app currently uses a dark appearance.
    static var isCurrentAppearanceDark: Bool {
        NSApp?.effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
    }

    /// Primary color hex for the bot's circular badge ring and tint.
    static func badgeColorHex(for bot: Bot, isDark: Bool) -> String {
        switch bot.avatarLook {
        case .mark(_, let colour):
            return bot.sampleAvatarHex(for: colour) ?? colour.hex(dark: isDark)
        case .classic(let name):
            if let accent = bot.accentColor, AvatarLook.accent(accent) != nil {
                return accent
            }
            return classicColorHex(for: name)
        }
    }

    /// Deterministic signature for cache invalidation whenever a bot's avatar, color, or appearance changes.
    static func avatarSignature(for bot: Bot, isDark: Bool) -> String {
        switch bot.avatarLook {
        case .mark(let shape, let colour):
            let fillHex = bot.sampleAvatarHex(for: colour) ?? colour.hex(dark: isDark)
            return "mark:\(shape):\(colour.rawValue):\(fillHex):\(isDark ? "dark" : "light")"
        case .classic(let name):
            let ringHex = badgeColorHex(for: bot, isDark: isDark)
            return "classic:\(name.rawValue):\(ringHex):\(isDark ? "dark" : "light")"
        }
    }

    /// Default on-disk cache directory for rendered notification avatar PNGs.
    static var defaultCacheDirectory: URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return base.appending(path: "SwarmHub/NotificationAvatars", directoryHint: .isDirectory)
    }

    /// Renders the bot's branded notification badge directly to PNG bytes.
    static func renderPNGData(
        for bot: Bot,
        isDark: Bool = isCurrentAppearanceDark,
        size: CGFloat = defaultSize,
        scale: CGFloat = defaultScale
    ) -> Data? {
        let badge = BotNotificationBadgeView(
            look: bot.avatarLook,
            badgeHex: badgeColorHex(for: bot, isDark: isDark),
            isDark: isDark,
            size: size
        )
        let renderer = ImageRenderer(content: badge.environment(\.colorScheme, isDark ? .dark : .light))
        renderer.scale = scale
        renderer.proposedSize = ProposedViewSize(width: size, height: size)
        guard let cgImage = renderer.cgImage else { return nil }
        let rep = NSBitmapImageRep(cgImage: cgImage)
        return rep.representation(using: .png, properties: [:])
    }

    /// Returns the cached PNG URL for `(bot.id, avatarSignature, isDark)`, rendering and writing it once on cache miss.
    static func cachedImageURL(
        for bot: Bot,
        isDark: Bool = isCurrentAppearanceDark,
        cacheDirectory: URL? = nil
    ) -> URL? {
        let directory = cacheDirectory ?? defaultCacheDirectory
        let key = "\(bot.id.uuidString.lowercased())|\(avatarSignature(for: bot, isDark: isDark))"
        let digest = SHA256.hash(data: Data(key.utf8)).map { String(format: "%02x", $0) }.joined()
        let fileURL = directory.appending(path: "\(digest).png", directoryHint: .notDirectory)

        if let attrs = try? FileManager.default.attributesOfItem(atPath: fileURL.path),
           let fileSize = attrs[.size] as? NSNumber, fileSize.intValue > 0 {
            return fileURL
        }

        guard let pngData = renderPNGData(for: bot, isDark: isDark) else { return nil }
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try pngData.write(to: fileURL, options: .atomic)
            return fileURL
        } catch {
            return nil
        }
    }

    /// Copies a cached avatar PNG to a unique temporary file because `UNNotificationAttachment`
    /// moves the source file into the system notification container.
    static func stagedAttachmentURL(for cachedURL: URL, stagingDirectory: URL? = nil) -> URL? {
        let dir = stagingDirectory
            ?? FileManager.default.temporaryDirectory.appending(path: "SwarmHubNotificationAttachments", directoryHint: .isDirectory)
        let destination = dir.appending(path: "\(UUID().uuidString).png", directoryHint: .notDirectory)
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try FileManager.default.copyItem(at: cachedURL, to: destination)
            return destination
        } catch {
            return nil
        }
    }

    /// Builds and delivers a macOS notification branded with the bot's avatar and color.
    /// Uses `INSendMessageIntent` (Communication Notification) for the native left-side avatar,
    /// falling back cleanly to `UNNotificationAttachment` if `updating(from:)` fails.
    static func deliver(
        _ payload: BotNotificationPayload,
        bot: Bot,
        group: GroupChat?,
        isDark: Bool = isCurrentAppearanceDark,
        cacheDirectory: URL? = nil
    ) {
        guard Bundle.main.bundleIdentifier != nil else { return }
        let content = UNMutableNotificationContent()
        content.title = payload.title
        if !payload.subtitle.isEmpty { content.subtitle = payload.subtitle }
        content.body = payload.body
        content.sound = .default
        content.threadIdentifier = payload.threadIdentifier

        let cachedURL = cachedImageURL(for: bot, isDark: isDark, cacheDirectory: cacheDirectory)
        let finalContent = attachBotAvatar(
            to: content,
            payload: payload,
            bot: bot,
            group: group,
            cachedURL: cachedURL
        )

        let request = UNNotificationRequest(identifier: UUID().uuidString, content: finalContent, trigger: nil)
        UNUserNotificationCenter.current().add(request)
    }

    /// Attaches the bot's rendered avatar via `INSendMessageIntent`, falling back to `UNNotificationAttachment`.
    private static func attachBotAvatar(
        to content: UNMutableNotificationContent,
        payload: BotNotificationPayload,
        bot: Bot,
        group: GroupChat?,
        cachedURL: URL?
    ) -> UNNotificationContent {
        guard let cachedURL, let pngData = try? Data(contentsOf: cachedURL), !pngData.isEmpty else {
            return content
        }

        let handle = INPersonHandle(value: bot.id.uuidString.lowercased(), type: .unknown)
        let avatarImage = INImage(imageData: pngData)
        let sender = INPerson(
            personHandle: handle,
            nameComponents: nil,
            displayName: payload.title,
            image: avatarImage,
            contactIdentifier: nil,
            customIdentifier: bot.id.uuidString.lowercased(),
            isMe: false,
            suggestionType: .none
        )
        let intent = INSendMessageIntent(
            recipients: nil,
            outgoingMessageType: .outgoingMessageText,
            content: payload.body,
            speakableGroupName: group.map { INSpeakableString(spokenPhrase: $0.name) },
            conversationIdentifier: payload.threadIdentifier,
            serviceName: AppConstants.name,
            sender: sender,
            attachments: nil
        )
        let interaction = INInteraction(intent: intent, response: nil)
        interaction.direction = .incoming
        interaction.donate(completion: nil)

        if let updated = try? content.updating(from: intent) {
            return updated
        }

        // Fallback: attach a unique staged copy of the rendered avatar PNG.
        if let stagedURL = stagedAttachmentURL(for: cachedURL),
           let attachment = try? UNNotificationAttachment(identifier: "bot-avatar", url: stagedURL, options: nil) {
            content.attachments = [attachment]
        }
        return content
    }

    private static func classicColorHex(for name: BotAvatarName) -> String {
        switch name {
        case .faceCoral: "#F27A6B"
        case .faceSky: "#7ABFF0"
        case .faceMint: "#7AD1AB"
        case .faceSun: "#F5C259"
        case .faceLilac: "#B399E8"
        case .faceRose: "#F09EB8"
        case .faceOcean: "#54B3B8"
        case .faceLime: "#B3D16E"
        case .facePeach: "#F5AB7A"
        case .faceBlue: "#6394E3"
        case .facePlum: "#B073B0"
        case .faceSand: "#CCB58F"
        default: "#1084FE"
        }
    }
}

/// Crisp circular notification badge displaying the bot's actual avatar tinted and ringed in the bot's color.
private struct BotNotificationBadgeView: View {
    let look: AvatarLook
    let badgeHex: String
    let isDark: Bool
    let size: CGFloat

    private var badgeColor: Color {
        AvatarLook.accent(badgeHex) ?? Color(red: 0.06, green: 0.52, blue: 1.0)
    }

    private var baseFill: Color {
        isDark ? Color(red: 0.13, green: 0.14, blue: 0.17) : Color.white
    }

    var body: some View {
        let ringWidth = max(2.5, size * 0.055)
        ZStack {
            Circle()
                .fill(baseFill)
            Circle()
                .fill(
                    RadialGradient(
                        colors: [badgeColor.opacity(isDark ? 0.34 : 0.22), badgeColor.opacity(isDark ? 0.14 : 0.08)],
                        center: .center,
                        startRadius: size * 0.08,
                        endRadius: size * 0.5
                    )
                )
            switch look {
            case .mark(let shape, _):
                AvatarStillMark(
                    type: AvatarKitMap.body(for: shape).type,
                    colourHex: badgeHex,
                    size: size * 0.64,
                    facing: .forward
                )
                .offset(y: size * 0.03)
            case .classic(let name):
                AvatarImage(name: name)
                    .scaledToFill()
                    .frame(width: size - ringWidth * 2.2, height: size - ringWidth * 2.2)
                    .clipShape(Circle())
            }
            Circle()
                .strokeBorder(badgeColor, lineWidth: ringWidth)
        }
        .frame(width: size, height: size)
        .clipShape(Circle())
    }
}

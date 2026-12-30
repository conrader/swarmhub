import SwiftUI
import UIKit

/// Recognizable brand identity (display name, adaptive accent color, and vector mark) for integration channels on iOS.
enum ChannelBrand: String, CaseIterable, Equatable, Sendable {
    case whatsapp
    case gmail
    case email
    case telegram
    case line
    case messenger
    case wechat
    case slack
    case discord
    case linkedin
    case sms
    case twitter
    case github
    case other

    var displayName: String {
        switch self {
        case .whatsapp: "WhatsApp"
        case .gmail: "Gmail"
        case .email: "Email"
        case .telegram: "Telegram"
        case .line: "LINE"
        case .messenger: "Messenger"
        case .wechat: "WeChat"
        case .slack: "Slack"
        case .discord: "Discord"
        case .linkedin: "LinkedIn"
        case .sms: "Messages"
        case .twitter: "X"
        case .github: "GitHub"
        case .other: "Message"
        }
    }

    var isKnownIntegration: Bool { self != .other }

    var isEmailChannel: Bool { self == .email || self == .gmail }

    private static func adaptive(light: UInt32, dark: UInt32) -> Color {
        Color(uiColor: UIColor { traits in
            let hex = traits.userInterfaceStyle == .dark ? dark : light
            return UIColor(
                red: CGFloat((hex >> 16) & 0xFF) / 255,
                green: CGFloat((hex >> 8) & 0xFF) / 255,
                blue: CGFloat(hex & 0xFF) / 255,
                alpha: 1
            )
        })
    }

    var accentColor: Color {
        switch self {
        case .whatsapp: Self.adaptive(light: 0x159947, dark: 0x25D366)
        case .gmail: Self.adaptive(light: 0xD93025, dark: 0xEA4335)
        case .email: Self.adaptive(light: 0x007AFF, dark: 0x0A84FF)
        case .telegram: Self.adaptive(light: 0x1682B8, dark: 0x29A9EB)
        case .line: Self.adaptive(light: 0x00A63F, dark: 0x06C755)
        case .messenger: Self.adaptive(light: 0x006AFF, dark: 0x338BFF)
        case .wechat: Self.adaptive(light: 0x07A652, dark: 0x07C160)
        case .slack: Self.adaptive(light: 0x611F69, dark: 0xC47AC8)
        case .discord: Self.adaptive(light: 0x4E5AE0, dark: 0x7289DA)
        case .linkedin: Self.adaptive(light: 0x0A66C2, dark: 0x378FE9)
        case .sms: Self.adaptive(light: 0x1F9E43, dark: 0x34C759)
        case .twitter: Self.adaptive(light: 0x3F4652, dark: 0x9BA3B4)
        case .github: Self.adaptive(light: 0x24292F, dark: 0xD0D7DE)
        case .other: .secondary
        }
    }

    var badgeFill: Color {
        switch self {
        case .whatsapp: Color(red: 0x25 / 255, green: 0xD3 / 255, blue: 0x66 / 255)
        case .gmail: .white
        case .email: Color(red: 0x0A / 255, green: 0x84 / 255, blue: 0xFF / 255)
        case .telegram: Color(red: 0x22 / 255, green: 0x9E / 255, blue: 0xD9 / 255)
        case .line: Color(red: 0x06 / 255, green: 0xC7 / 255, blue: 0x55 / 255)
        case .messenger: Color(red: 0x00 / 255, green: 0x84 / 255, blue: 0xFF / 255)
        case .wechat: Color(red: 0x07 / 255, green: 0xC1 / 255, blue: 0x60 / 255)
        case .slack: Color(red: 0x4A / 255, green: 0x15 / 255, blue: 0x4B / 255)
        case .discord: Color(red: 0x58 / 255, green: 0x65 / 255, blue: 0xF2 / 255)
        case .linkedin: Color(red: 0x0A / 255, green: 0x66 / 255, blue: 0xC2 / 255)
        case .sms: Color(red: 0x34 / 255, green: 0xC7 / 255, blue: 0x59 / 255)
        case .twitter: Color(red: 0x14 / 255, green: 0x17 / 255, blue: 0x1A / 255)
        case .github: Color(red: 0x24 / 255, green: 0x29 / 255, blue: 0x2F / 255)
        case .other: Color(.tertiarySystemFill)
        }
    }

    func headerTint(for scheme: ColorScheme) -> Color {
        guard self != .other else { return Color(.secondarySystemFill).opacity(0.5) }
        return accentColor.opacity(scheme == .dark ? 0.14 : 0.09)
    }

    func borderColor(for scheme: ColorScheme) -> Color {
        guard self != .other else { return Color(.separator) }
        return accentColor.opacity(scheme == .dark ? 0.44 : 0.36)
    }

    static func detect(channel: String?, from: String? = nil, isEmail: Bool = false, hintText: String? = nil) -> ChannelBrand {
        let normalizedChannel = channel?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
        let normalizedFrom = from?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""

        if !normalizedChannel.isEmpty, let direct = matchChannelToken(normalizedChannel) {
            if direct == .email && isGmailAddress(normalizedFrom) {
                return .gmail
            }
            return direct
        }

        if isGmailAddress(normalizedFrom) { return .gmail }
        if isEmail { return .email }
        if looksLikeEmailAddress(normalizedFrom) { return .email }

        if let hint = hintText?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(), !hint.isEmpty,
           let matched = matchHintText(hint) {
            return matched
        }

        return .other
    }

    private static func matchChannelToken(_ value: String) -> ChannelBrand? {
        if value == "whatsapp" || value == "wa" || value.contains("whatsapp") { return .whatsapp }
        if value == "gmail" || value == "googlemail" || value == "google mail" || value.contains("gmail") { return .gmail }
        if value == "telegram" || value == "tg" || value.contains("telegram") { return .telegram }
        if value == "wechat" || value == "wecom" || value == "weixin" || value.contains("wechat") || value.contains("wecom") { return .wechat }
        if value == "messenger" || value == "fb" || value == "facebook" || value.contains("messenger") { return .messenger }
        if value == "linkedin" || value.contains("linkedin") { return .linkedin }
        if value == "line" || value == "line official" || value == "line personal"
            || value.hasPrefix("line_") || value.hasPrefix("line-") || value.hasPrefix("line ") { return .line }
        if value.contains("github") { return .github }
        if value == "slack" || value.contains("slack") { return .slack }
        if value == "discord" || value.contains("discord") { return .discord }
        if value == "sms" || value == "imessage" || value == "text" || value == "messages"
            || value == "apple messages" || value.contains("imessage") { return .sms }
        if value == "x" || value == "twitter" || value == "x.com" || value.contains("twitter") { return .twitter }
        if value == "email" || value == "mail" || value == "smtp" || value == "imap"
            || value == "outlook" || value.contains("email") || value.contains("mail") { return .email }
        return nil
    }

    private static func matchHintText(_ hint: String) -> ChannelBrand? {
        if hint.contains("whatsapp") { return .whatsapp }
        if hint.contains("gmail") || hint.contains("googlemail") { return .gmail }
        if hint.contains("telegram") { return .telegram }
        if hint.contains("wechat") || hint.contains("wecom") { return .wechat }
        if hint.contains("messenger") { return .messenger }
        if hint.contains("linkedin") { return .linkedin }
        if hint.contains("line_draft") || hint.contains("line_send") || hint.contains("line_chats") { return .line }
        if hint.contains("github") { return .github }
        if hint.contains("slack") { return .slack }
        if hint.contains("discord") { return .discord }
        if hint.contains("imessage") { return .sms }
        if hint.contains("propose-email") || hint.contains("send_email") || hint.contains("email") { return .email }
        return nil
    }

    private static func isGmailAddress(_ value: String) -> Bool {
        value.contains("@gmail.com") || value.contains("@googlemail.com")
    }

    private static func looksLikeEmailAddress(_ value: String) -> Bool {
        guard let at = value.firstIndex(of: "@") else { return false }
        let domain = value[value.index(after: at)...]
        return domain.contains(".") && !value.contains(" ")
    }
}

/// Parsed `draft`, `email`, or `message` fenced card for iOS transcript rendering.
struct ChannelDraftCard: Equatable, Sendable {
    var to: String? = nil
    var from: String? = nil
    var subject: String? = nil
    var channel: String? = nil
    var body: String
    var emailFence: Bool = false
    var direction: String? = nil

    var isEmail: Bool {
        if emailFence || subject != nil { return true }
        let brand = ChannelBrand.detect(channel: channel, from: from, isEmail: false)
        if brand.isEmailChannel { return true }
        let hasChannel = channel?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false
        return !hasChannel && from != nil
    }

    var isInbound: Bool {
        guard let direction = direction?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else { return false }
        return direction == "inbound" || direction == "incoming" || direction == "received"
    }

    var copyText: String {
        ([channel.map { "Channel: \($0)" }, from.map { "From: \($0)" }, to.map { "To: \($0)" }, subject.map { "Subject: \($0)" }]
            .compactMap { $0 } + [body]).joined(separator: "\n")
    }

    static func parse(language: String, lines: [String]) -> ChannelDraftCard {
        let emailFence = language.lowercased() == "email"
        var card = ChannelDraftCard(body: "", emailFence: emailFence)
        var headerLines: [(key: String, value: String)] = []
        var rest = lines[...]
        headers: while let line = rest.first, let colon = line.firstIndex(of: ":") {
            let key = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
            let value = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
            switch key {
            case "to", "from", "account", "subject", "channel", "via", "direction":
                headerLines.append((key, value))
            default: break headers
            }
            rest = rest.dropFirst()
        }
        let hasBlankLineAfter = rest.first?.trimmingCharacters(in: .whitespaces).isEmpty == true
        let hasCoreHeader = headerLines.contains { $0.key == "to" || $0.key == "subject" || $0.key == "channel" || $0.key == "via" }
        if emailFence || hasBlankLineAfter || hasCoreHeader {
            for (key, value) in headerLines {
                switch key {
                case "to": card.to = value
                case "from", "account":
                    if key == "from" || card.from == nil {
                        card.from = value.isEmpty ? nil : value
                    }
                case "subject": card.subject = value
                case "channel", "via": card.channel = value.isEmpty ? nil : value
                case "direction": card.direction = value.isEmpty ? nil : value.lowercased()
                default: break
                }
            }
            if hasBlankLineAfter { rest = rest.dropFirst() }
        } else {
            rest = lines[...]
        }
        if card.emailFence && card.channel == nil {
            card.channel = "Email"
        }
        card.body = rest.joined(separator: "\n")
        return card
    }
}

struct ChannelBadge: View {
    let brand: ChannelBrand
    var size: CGFloat = 22

    var body: some View {
        let corner = size * 0.28
        RoundedRectangle(cornerRadius: corner, style: .continuous)
            .fill(brand.badgeFill)
            .overlay { glyph }
            .overlay {
                if brand == .gmail || brand == .other {
                    RoundedRectangle(cornerRadius: corner, style: .continuous)
                        .stroke(brand == .gmail ? Color.black.opacity(0.12) : Color(.separator), lineWidth: 0.75)
                }
            }
            .frame(width: size, height: size)
            .accessibilityHidden(true)
    }

    @ViewBuilder
    private var glyph: some View {
        switch brand {
        case .whatsapp:
            ZStack {
                WhatsAppBubbleShape()
                    .stroke(.white, style: StrokeStyle(lineWidth: max(1.4, size * 0.085), lineCap: .round, lineJoin: .round))
                    .padding(size * 0.17)
                WhatsAppHandsetShape()
                    .fill(.white)
                    .padding(size * 0.28)
            }
        case .gmail:
            GmailMView().padding(size * 0.18)
        case .email:
            Image(systemName: "envelope.fill")
                .font(.system(size: size * 0.48, weight: .semibold))
                .foregroundStyle(.white)
        case .telegram:
            TelegramPlaneShape()
                .fill(.white)
                .padding(size * 0.20)
                .offset(x: -size * 0.02, y: size * 0.01)
        case .line:
            Image(systemName: "ellipsis.bubble.fill")
                .font(.system(size: size * 0.48, weight: .semibold))
                .foregroundStyle(.white)
        case .messenger:
            Image(systemName: "bolt.horizontal.fill")
                .font(.system(size: size * 0.46, weight: .bold))
                .foregroundStyle(.white)
        case .wechat:
            Image(systemName: "bubble.left.and.bubble.right.fill")
                .font(.system(size: size * 0.44, weight: .semibold))
                .foregroundStyle(.white)
        case .slack:
            SlackPinwheelView().padding(size * 0.19)
        case .discord:
            DiscordVisorShape()
                .fill(.white, style: FillStyle(eoFill: true))
                .padding(size * 0.19)
        case .linkedin:
            Text("in")
                .font(.system(size: size * 0.56, weight: .heavy, design: .rounded))
                .foregroundStyle(.white)
                .offset(y: -size * 0.02)
        case .sms:
            Image(systemName: "message.fill")
                .font(.system(size: size * 0.48, weight: .semibold))
                .foregroundStyle(.white)
        case .twitter:
            XLogoShape()
                .fill(.white, style: FillStyle(eoFill: true))
                .padding(size * 0.23)
        case .github:
            Image(systemName: "chevron.left.forwardslash.chevron.right")
                .font(.system(size: size * 0.40, weight: .bold))
                .foregroundStyle(.white)
        case .other:
            Image(systemName: "bubble.left.and.text.bubble.right.fill")
                .font(.system(size: size * 0.46, weight: .medium))
                .foregroundStyle(.secondary)
        }
    }
}

struct ChannelBrandPill: View {
    let brand: ChannelBrand
    var label: String? = nil
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        HStack(spacing: 5) {
            ChannelBadge(brand: brand, size: 16)
            Text(label ?? brand.displayName)
                .font(.caption.weight(.semibold))
                .foregroundStyle(brand == .other ? .secondary : brand.accentColor)
        }
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(brand.headerTint(for: colorScheme), in: Capsule())
        .overlay(Capsule().stroke(brand.borderColor(for: colorScheme), lineWidth: 0.75))
    }
}

struct ChannelDraftCardView: View {
    let draft: ChannelDraftCard
    var connection: UUID? = nil
    @Environment(MobileStore.self) private var store: MobileStore?
    @Environment(\.colorScheme) private var colorScheme
    @State private var copied = false

    private var matchedPendingDraft: PendingChannelDraft? {
        guard connection != nil else { return nil }
        return store?.matchingPendingChannelDraft(for: draft)
    }

    private var brand: ChannelBrand {
        ChannelBrand.detect(channel: draft.channel, from: draft.from, isEmail: draft.isEmail)
    }

    private var channelTitle: String {
        if let channel = draft.channel?.trimmingCharacters(in: .whitespacesAndNewlines), !channel.isEmpty {
            if brand == .gmail && channel.caseInsensitiveCompare("Email") == .orderedSame {
                return "Gmail"
            }
            return channel
        }
        return brand.displayName
    }

    private var directionSubtitle: String {
        if draft.isInbound { return "Inbound message" }
        if draft.isEmail { return "Email preview" }
        return brand.isKnownIntegration ? "Outbound \(brand.displayName) draft" : "Outbound draft"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) {
                ChannelBadge(brand: brand, size: 24)
                VStack(alignment: .leading, spacing: 1) {
                    Text(channelTitle)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(brand.isKnownIntegration ? brand.accentColor : .primary)
                    Text(directionSubtitle)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button {
                    UIPasteboard.general.string = draft.copyText
                    copied = true
                    Task {
                        try? await Task.sleep(for: .seconds(1.5))
                        copied = false
                    }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                        .font(.caption)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                .accessibilityLabel("Copy draft")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .background(brand.headerTint(for: colorScheme))

            if draft.isEmail || draft.from != nil || draft.to != nil || draft.subject != nil || brand.isKnownIntegration {
                Divider()
                VStack(alignment: .leading, spacing: 4) {
                    if draft.isEmail {
                        metadataRow("From", value: draft.from.map { "Requested: \($0)" } ?? "Awaiting verification", muted: draft.from == nil)
                    } else if let from = draft.from {
                        metadataRow("From", value: from, muted: false)
                    } else if brand.isKnownIntegration {
                        metadataRow("From", value: "\(channelTitle) (default account)", muted: true)
                    }
                    if let to = draft.to {
                        metadataRow("To", value: to, muted: false)
                    }
                    if let subject = draft.subject {
                        metadataRow("Subject", value: subject, muted: false)
                    }
                }
                .font(.caption)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
            }

            Divider()
            Text(draft.body)
                .font(.subheadline)
                .textSelection(.enabled)
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)

            if let pending = matchedPendingDraft, let connection {
                Divider()
                ChannelDraftInlineActionsView(draft: pending, connection: connection)
            }
        }
        .background(Color(.secondarySystemGroupedBackground))
        .overlay(alignment: .leading) {
            if brand.isKnownIntegration {
                Rectangle()
                    .fill(brand.accentColor)
                    .frame(width: 3.5)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(brand.borderColor(for: colorScheme), lineWidth: brand.isKnownIntegration ? 1 : 0.75)
        )
    }

    private func metadataRow(_ label: String, value: String, muted: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(label)
                .foregroundStyle(.secondary)
                .frame(width: 52, alignment: .leading)
            Text(value)
                .fontWeight(muted ? .regular : .medium)
                .foregroundStyle(muted ? .secondary : .primary)
        }
    }
}

// MARK: - Custom Vector Shapes

private struct WhatsAppBubbleShape: Shape {
    func path(in rect: CGRect) -> Path {
        let cx = rect.midX
        let cy = rect.midY
        let r = min(rect.width, rect.height) * 0.46
        var p = Path()
        p.addArc(center: CGPoint(x: cx, y: cy), radius: r, startAngle: .degrees(142), endAngle: .degrees(110), clockwise: false)
        p.addLine(to: CGPoint(x: cx - r * 0.96, y: cy + r * 0.96))
        p.closeSubpath()
        return p
    }
}

private struct WhatsAppHandsetShape: Shape {
    func path(in rect: CGRect) -> Path {
        let w = rect.width
        let h = rect.height
        var p = Path()
        p.move(to: CGPoint(x: rect.minX + w * 0.24, y: rect.minY + h * 0.14))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.42, y: rect.minY + h * 0.28),
                       control: CGPoint(x: rect.minX + w * 0.38, y: rect.minY + h * 0.12))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.36, y: rect.minY + h * 0.44),
                       control: CGPoint(x: rect.minX + w * 0.44, y: rect.minY + h * 0.36))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.58, y: rect.minY + h * 0.65),
                       control: CGPoint(x: rect.minX + w * 0.44, y: rect.minY + h * 0.56))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.74, y: rect.minY + h * 0.58),
                       control: CGPoint(x: rect.minX + w * 0.66, y: rect.minY + h * 0.56))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.88, y: rect.minY + h * 0.77),
                       control: CGPoint(x: rect.minX + w * 0.90, y: rect.minY + h * 0.65))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.68, y: rect.minY + h * 0.89),
                       control: CGPoint(x: rect.minX + w * 0.82, y: rect.minY + h * 0.90))
        p.addCurve(to: CGPoint(x: rect.minX + w * 0.12, y: rect.minY + h * 0.32),
                   control1: CGPoint(x: rect.minX + w * 0.40, y: rect.minY + h * 0.86),
                   control2: CGPoint(x: rect.minX + w * 0.14, y: rect.minY + h * 0.60))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.24, y: rect.minY + h * 0.14),
                       control: CGPoint(x: rect.minX + w * 0.12, y: rect.minY + h * 0.18))
        p.closeSubpath()
        return p
    }
}

private struct GmailMView: View {
    private static let blue = Color(red: 0x42 / 255, green: 0x85 / 255, blue: 0xF4 / 255)
    private static let red = Color(red: 0xEA / 255, green: 0x43 / 255, blue: 0x35 / 255)
    private static let yellow = Color(red: 0xFB / 255, green: 0xBC / 255, blue: 0x04 / 255)
    private static let green = Color(red: 0x34 / 255, green: 0xA8 / 255, blue: 0x53 / 255)

    var body: some View {
        GeometryReader { geo in
            let w = geo.size.width
            let h = geo.size.height
            let stroke = max(2.0, min(w, h) * 0.22)
            let leftX = w * 0.14
            let rightX = w * 0.86
            let topY = h * 0.22
            let bottomY = h * 0.82
            let midX = w * 0.50
            let midY = h * 0.56

            ZStack {
                Path { p in
                    p.move(to: CGPoint(x: leftX, y: bottomY))
                    p.addLine(to: CGPoint(x: leftX, y: topY))
                }
                .stroke(Self.blue, style: StrokeStyle(lineWidth: stroke, lineCap: .round, lineJoin: .round))

                Path { p in
                    p.move(to: CGPoint(x: rightX, y: bottomY))
                    p.addLine(to: CGPoint(x: rightX, y: topY))
                }
                .stroke(Self.green, style: StrokeStyle(lineWidth: stroke, lineCap: .round, lineJoin: .round))

                Path { p in
                    p.move(to: CGPoint(x: midX, y: midY))
                    p.addLine(to: CGPoint(x: rightX, y: topY))
                }
                .stroke(Self.yellow, style: StrokeStyle(lineWidth: stroke, lineCap: .round, lineJoin: .round))

                Path { p in
                    p.move(to: CGPoint(x: leftX, y: topY))
                    p.addLine(to: CGPoint(x: midX, y: midY))
                }
                .stroke(Self.red, style: StrokeStyle(lineWidth: stroke, lineCap: .round, lineJoin: .round))
            }
        }
    }
}

private struct TelegramPlaneShape: Shape {
    func path(in rect: CGRect) -> Path {
        let w = rect.width
        let h = rect.height
        var p = Path()
        p.move(to: CGPoint(x: rect.minX + w * 0.96, y: rect.minY + h * 0.10))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.04, y: rect.minY + h * 0.46))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.34, y: rect.minY + h * 0.58))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.82, y: rect.minY + h * 0.24))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.44, y: rect.minY + h * 0.64))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.42, y: rect.minY + h * 0.86))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.58, y: rect.minY + h * 0.72))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.78, y: rect.minY + h * 0.88))
        p.closeSubpath()
        return p
    }
}

private struct SlackPinwheelView: View {
    private static let blue = Color(red: 0x36 / 255, green: 0xC5 / 255, blue: 0xF0 / 255)
    private static let green = Color(red: 0x2E / 255, green: 0xB6 / 255, blue: 0x7D / 255)
    private static let pink = Color(red: 0xE0 / 255, green: 0x1E / 255, blue: 0x5A / 255)
    private static let yellow = Color(red: 0xEC / 255, green: 0xB2 / 255, blue: 0x2E / 255)

    var body: some View {
        GeometryReader { geo in
            let s = min(geo.size.width, geo.size.height)
            let barW = s * 0.22
            let barL = s * 0.46
            let gap = s * 0.08
            ZStack {
                Capsule().fill(Self.blue)
                    .frame(width: barL, height: barW)
                    .offset(x: -(barL / 2 + gap / 2), y: -(barW / 2 + gap / 2))
                Capsule().fill(Self.green)
                    .frame(width: barW, height: barL)
                    .offset(x: barW / 2 + gap / 2, y: -(barL / 2 + gap / 2))
                Capsule().fill(Self.yellow)
                    .frame(width: barL, height: barW)
                    .offset(x: barL / 2 + gap / 2, y: barW / 2 + gap / 2)
                Capsule().fill(Self.pink)
                    .frame(width: barW, height: barL)
                    .offset(x: -(barW / 2 + gap / 2), y: barL / 2 + gap / 2)
            }
            .frame(width: geo.size.width, height: geo.size.height)
        }
    }
}

private struct DiscordVisorShape: Shape {
    func path(in rect: CGRect) -> Path {
        let w = rect.width
        let h = rect.height
        var p = Path()
        p.move(to: CGPoint(x: rect.minX + w * 0.20, y: rect.minY + h * 0.20))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.80, y: rect.minY + h * 0.20),
                       control: CGPoint(x: rect.minX + w * 0.50, y: rect.minY + h * 0.12))
        p.addCurve(to: CGPoint(x: rect.minX + w * 0.94, y: rect.minY + h * 0.72),
                   control1: CGPoint(x: rect.minX + w * 0.92, y: rect.minY + h * 0.34),
                   control2: CGPoint(x: rect.minX + w * 0.96, y: rect.minY + h * 0.56))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.70, y: rect.minY + h * 0.84),
                       control: CGPoint(x: rect.minX + w * 0.84, y: rect.minY + h * 0.84))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.64, y: rect.minY + h * 0.74))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.36, y: rect.minY + h * 0.74),
                       control: CGPoint(x: rect.minX + w * 0.50, y: rect.minY + h * 0.78))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.30, y: rect.minY + h * 0.84))
        p.addQuadCurve(to: CGPoint(x: rect.minX + w * 0.06, y: rect.minY + h * 0.72),
                       control: CGPoint(x: rect.minX + w * 0.16, y: rect.minY + h * 0.84))
        p.addCurve(to: CGPoint(x: rect.minX + w * 0.20, y: rect.minY + h * 0.20),
                   control1: CGPoint(x: rect.minX + w * 0.04, y: rect.minY + h * 0.56),
                   control2: CGPoint(x: rect.minX + w * 0.08, y: rect.minY + h * 0.34))
        p.closeSubpath()

        let eyeR = min(w, h) * 0.105
        p.addEllipse(in: CGRect(x: rect.minX + w * 0.34 - eyeR, y: rect.minY + h * 0.50 - eyeR, width: eyeR * 2, height: eyeR * 2))
        p.addEllipse(in: CGRect(x: rect.minX + w * 0.66 - eyeR, y: rect.minY + h * 0.50 - eyeR, width: eyeR * 2, height: eyeR * 2))
        return p
    }
}

private struct XLogoShape: Shape {
    func path(in rect: CGRect) -> Path {
        let w = rect.width
        let h = rect.height
        var p = Path()
        p.move(to: CGPoint(x: rect.minX + w * 0.08, y: rect.minY + h * 0.08))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.32, y: rect.minY + h * 0.08))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.92, y: rect.minY + h * 0.92))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.68, y: rect.minY + h * 0.92))
        p.closeSubpath()

        p.move(to: CGPoint(x: rect.minX + w * 0.78, y: rect.minY + h * 0.08))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.90, y: rect.minY + h * 0.08))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.22, y: rect.minY + h * 0.92))
        p.addLine(to: CGPoint(x: rect.minX + w * 0.10, y: rect.minY + h * 0.92))
        p.closeSubpath()
        return p
    }
}

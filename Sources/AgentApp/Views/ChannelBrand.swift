import SwiftUI

/// Recognizable brand identity (display name, adaptive accent color, and vector mark) for integration channels.
enum ChannelBrand: String, CaseIterable, Equatable, Sendable {
    case whatsapp
    case gmail
    case email
    case telegram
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

    /// Readable brand accent color for borders, labels, and prominent action buttons in both Light and Dark mode.
    var accentColor: Color {
        switch self {
        case .whatsapp: AppColor.adaptive(light: 0x159947, dark: 0x25D366)
        case .gmail: AppColor.adaptive(light: 0xD93025, dark: 0xEA4335)
        case .email: AppColor.adaptive(light: 0x007AFF, dark: 0x0A84FF)
        case .telegram: AppColor.adaptive(light: 0x1682B8, dark: 0x29A9EB)
        case .slack: AppColor.adaptive(light: 0x611F69, dark: 0xC47AC8)
        case .discord: AppColor.adaptive(light: 0x4E5AE0, dark: 0x7289DA)
        case .linkedin: AppColor.adaptive(light: 0x0A66C2, dark: 0x378FE9)
        case .sms: AppColor.adaptive(light: 0x1F9E43, dark: 0x34C759)
        case .twitter: AppColor.adaptive(light: 0x3F4652, dark: 0x9BA3B4)
        case .github: AppColor.adaptive(light: 0x24292F, dark: 0xD0D7DE)
        case .other: AppColor.secondaryText
        }
    }

    /// Darker per-brand fill paired with `.white` text on Send buttons (>= 4.5:1 WCAG AA in Light and Dark mode).
    var buttonBackgroundHex: (light: UInt32, dark: UInt32) {
        switch self {
        case .whatsapp: (0x15803D, 0x15803D)
        case .gmail: (0xC5221F, 0xC5221F)
        case .email: (0x0066CC, 0x0066CC)
        case .telegram: (0x0E78AD, 0x0E78AD)
        case .slack: (0x611F69, 0x7C2D86)
        case .discord: (0x4752C4, 0x4752C4)
        case .linkedin: (0x0A66C2, 0x0A66C2)
        case .sms: (0x1C7D35, 0x1C7D35)
        case .twitter: (0x14171A, 0x2F3640)
        case .github: (0x24292F, 0x32383F)
        case .other: (0x3F4652, 0x4B5563)
        }
    }

    var buttonBackground: Color {
        let hex = buttonBackgroundHex
        return AppColor.adaptive(light: hex.light, dark: hex.dark)
    }

    /// Solid badge fill used behind white vector glyphs.
    var badgeFill: Color {
        switch self {
        case .whatsapp: Color(red: 0x25 / 255, green: 0xD3 / 255, blue: 0x66 / 255)
        case .gmail: .white
        case .email: Color(red: 0x0A / 255, green: 0x84 / 255, blue: 0xFF / 255)
        case .telegram: Color(red: 0x22 / 255, green: 0x9E / 255, blue: 0xD9 / 255)
        case .slack: Color(red: 0x4A / 255, green: 0x15 / 255, blue: 0x4B / 255)
        case .discord: Color(red: 0x58 / 255, green: 0x65 / 255, blue: 0xF2 / 255)
        case .linkedin: Color(red: 0x0A / 255, green: 0x66 / 255, blue: 0xC2 / 255)
        case .sms: Color(red: 0x34 / 255, green: 0xC7 / 255, blue: 0x59 / 255)
        case .twitter: Color(red: 0x14 / 255, green: 0x17 / 255, blue: 0x1A / 255)
        case .github: Color(red: 0x24 / 255, green: 0x29 / 255, blue: 0x2F / 255)
        case .other: AppColor.raised
        }
    }

    func headerTint(for scheme: ColorScheme) -> Color {
        guard self != .other else { return AppColor.raised.opacity(0.45) }
        return accentColor.opacity(scheme == .dark ? 0.13 : 0.085)
    }

    func borderColor(for scheme: ColorScheme) -> Color {
        guard self != .other else { return AppColor.separator }
        return accentColor.opacity(scheme == .dark ? 0.44 : 0.36)
    }

    /// Detect the channel brand case-insensitively from `channel`, `from`, `isEmail`, or optional hint text.
    static func detect(channel: String?, from: String? = nil, isEmail: Bool = false, hintText: String? = nil) -> ChannelBrand {
        let normalizedChannel = channel?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
        let normalizedFrom = from?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""

        if !normalizedChannel.isEmpty {
            if let direct = matchChannelToken(normalizedChannel) {
                if direct == .email && isGmailAddress(normalizedFrom) {
                    return .gmail
                }
                return direct
            }
        }

        if isGmailAddress(normalizedFrom) {
            return .gmail
        }

        if isEmail {
            return .email
        }

        if looksLikeEmailAddress(normalizedFrom) {
            return .email
        }

        if let hint = hintText?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(), !hint.isEmpty {
            if let matched = matchHintText(hint) {
                return matched
            }
        }

        return .other
    }

    private static func matchChannelToken(_ value: String) -> ChannelBrand? {
        if value == "whatsapp" || value == "wa" || value.contains("whatsapp") { return .whatsapp }
        if value == "gmail" || value == "googlemail" || value == "google mail" || value.contains("gmail") { return .gmail }
        if value == "telegram" || value == "tg" || value.contains("telegram") { return .telegram }
        if value.contains("github") { return .github }
        if value == "slack" || value.contains("slack") { return .slack }
        if value == "discord" || value.contains("discord") { return .discord }
        if value == "linkedin" || value.contains("linkedin") { return .linkedin }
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
        if hint.contains("github") { return .github }
        if hint.contains("slack") { return .slack }
        if hint.contains("discord") { return .discord }
        if hint.contains("linkedin") { return .linkedin }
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

// MARK: - Vector Badges & Shapes

/// Crisp, recognizable vector logo badge for each integration channel.
struct ChannelBadge: View {
    let brand: ChannelBrand
    var size: CGFloat = 22

    var body: some View {
        let corner = size * 0.28
        RoundedRectangle(cornerRadius: corner, style: .continuous)
            .fill(brand.badgeFill)
            .overlay {
                glyph
            }
            .overlay {
                if brand == .gmail || brand == .other {
                    RoundedRectangle(cornerRadius: corner, style: .continuous)
                        .stroke(brand == .gmail ? Color.black.opacity(0.12) : AppColor.separator, lineWidth: 0.75)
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
            GmailMView()
                .padding(size * 0.18)
        case .email:
            Image(systemName: "envelope.fill")
                .font(.system(size: size * 0.48, weight: .semibold))
                .foregroundStyle(.white)
        case .telegram:
            TelegramPlaneShape()
                .fill(.white)
                .padding(size * 0.20)
                .offset(x: -size * 0.02, y: size * 0.01)
        case .slack:
            SlackPinwheelView()
                .padding(size * 0.19)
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
                .foregroundStyle(AppColor.secondaryText)
        }
    }
}

/// Compact branded pill showing the channel badge and name.
struct ChannelBrandPill: View {
    let brand: ChannelBrand
    var label: String? = nil
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        HStack(spacing: 5) {
            ChannelBadge(brand: brand, size: 16)
            Text(label ?? brand.displayName)
                .font(.caption.weight(.semibold))
                .foregroundStyle(brand == .other ? AppColor.secondaryText : brand.accentColor)
        }
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(brand.headerTint(for: colorScheme), in: Capsule())
        .overlay(Capsule().stroke(brand.borderColor(for: colorScheme), lineWidth: 0.75))
    }
}

// MARK: - Custom Vector Shapes

private struct WhatsAppBubbleShape: Shape {
    func path(in rect: CGRect) -> Path {
        let w = rect.width
        let h = rect.height
        let cx = rect.midX
        let cy = rect.midY
        let r = min(w, h) * 0.46
        var p = Path()
        // Outer circle-like speech bubble with bottom-left tail (from ~138 deg around to ~108 deg)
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
                // Top-left blue horizontal + vertical
                Capsule().fill(Self.blue)
                    .frame(width: barL, height: barW)
                    .offset(x: -(barL / 2 + gap / 2), y: -(barW / 2 + gap / 2))
                // Top-right green vertical
                Capsule().fill(Self.green)
                    .frame(width: barW, height: barL)
                    .offset(x: barW / 2 + gap / 2, y: -(barL / 2 + gap / 2))
                // Bottom-right yellow horizontal
                Capsule().fill(Self.yellow)
                    .frame(width: barL, height: barW)
                    .offset(x: barL / 2 + gap / 2, y: barW / 2 + gap / 2)
                // Bottom-left pink vertical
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

        // Eye cutouts (even-odd fill)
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
        // Outer X bars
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

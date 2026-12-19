import Foundation
import SwiftUI

/// Pure SwiftUI light/dark adaptive color token (no AppKit or UIKit dependency).
public struct SwarmHubAdaptiveColor: ShapeStyle, Equatable, Hashable, Sendable {
    public let lightHex: UInt32
    public let darkHex: UInt32
    public let opacity: Double

    public init(light: UInt32, dark: UInt32, opacity: Double = 1.0) {
        self.lightHex = light
        self.darkHex = dark
        self.opacity = opacity
    }

    public func hex(for colorScheme: ColorScheme) -> UInt32 {
        colorScheme == .dark ? darkHex : lightHex
    }

    public func withOpacity(_ opacity: Double) -> SwarmHubAdaptiveColor {
        SwarmHubAdaptiveColor(light: lightHex, dark: darkHex, opacity: opacity)
    }

    public func rgbComponents(for colorScheme: ColorScheme) -> (red: Double, green: Double, blue: Double) {
        let hex = hex(for: colorScheme)
        return (
            red: Double((hex >> 16) & 0xFF) / 255.0,
            green: Double((hex >> 8) & 0xFF) / 255.0,
            blue: Double(hex & 0xFF) / 255.0
        )
    }

    public func color(for colorScheme: ColorScheme) -> Color {
        let rgb = rgbComponents(for: colorScheme)
        return Color(.sRGB, red: rgb.red, green: rgb.green, blue: rgb.blue, opacity: opacity)
    }

    public func resolve(in environment: EnvironmentValues) -> Color.Resolved {
        let rgb = rgbComponents(for: environment.colorScheme)
        return Color.Resolved(
            red: Float(rgb.red),
            green: Float(rgb.green),
            blue: Float(rgb.blue),
            opacity: Float(opacity)
        )
    }
}

/// Shared semantic palette aligned across macOS (`AppColor`) and iOS (`BotExchangePalette`).
public enum SwarmHubPalette {
    public static let card = SwarmHubAdaptiveColor(light: 0xF8F9FB, dark: 0x17171D)
    public static let raised = SwarmHubAdaptiveColor(light: 0xFFFFFF, dark: 0x1C1E23)
    public static let separator = SwarmHubAdaptiveColor(light: 0xDCDDE0, dark: 0x303037)
    public static let secondaryText = SwarmHubAdaptiveColor(light: 0x494D57, dark: 0xB4B7C2)
    public static let caution = SwarmHubAdaptiveColor(light: 0x9A5B0A, dark: 0xE8B25C)
    public static let failure = SwarmHubAdaptiveColor(light: 0xB42318, dark: 0xF97066)
    public static let good = SwarmHubAdaptiveColor(light: 0x117A4C, dark: 0x5AD19B)
    public static let fallbackInk = SwarmHubAdaptiveColor(light: 0x5C5F4C, dark: 0x8C8F78)
}

/// Reusable capsule pill badge shared across Todos, Playbooks, and Bot Exchange views.
public struct SharedPillBadge: View {
    public let text: String
    public let color: Color
    public let backgroundOpacity: Double
    public let horizontalPadding: CGFloat
    public let verticalPadding: CGFloat

    public init(
        _ text: String,
        color: Color,
        backgroundOpacity: Double = 0.14,
        horizontalPadding: CGFloat = 6,
        verticalPadding: CGFloat = 2
    ) {
        self.text = text
        self.color = color
        self.backgroundOpacity = backgroundOpacity
        self.horizontalPadding = horizontalPadding
        self.verticalPadding = verticalPadding
    }

    public var body: some View {
        Text(verbatim: text)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, horizontalPadding)
            .padding(.vertical, verticalPadding)
            .background(color.opacity(backgroundOpacity), in: Capsule())
            .lineLimit(1)
    }
}

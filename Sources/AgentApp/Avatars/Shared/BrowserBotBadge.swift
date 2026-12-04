import SwiftUI

/// The globe on the avatar of the one bot per server that holds the Browser Box, on the Mac and the iPhone, in the
/// avatar's bottom-left corner. An SF Symbol in a small blue circle (no browser maker's logo).
public struct BrowserBotBadge: View {
    nonisolated public static let symbol = "globe"
    nonisolated public static let label = "Browser bot"
    let avatarSize: CGFloat

    public init(avatarSize: CGFloat) { self.avatarSize = avatarSize }

    public var body: some View {
        let badge = max(12, round(avatarSize * 0.35))
        Image(systemName: Self.symbol)
            .font(.system(size: badge * 0.66, weight: .semibold)).foregroundStyle(.white)
            .frame(width: badge, height: badge)
            .background(Color.blue, in: Circle())
            .overlay(Circle().strokeBorder(.white.opacity(0.8), lineWidth: 1))
            .accessibilityElement()
            .accessibilityLabel(Self.label)
    }
}

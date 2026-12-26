import SwiftUI

/// Stands where the messages will be until the server has sent the current ones. The shapes do not move; the spinner is
/// left out with Reduce Motion.
struct ChatLoadingView: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    private static let bubbles: [(width: CGFloat, height: CGFloat, own: Bool)] = [
        (230, 58, false), (170, 36, true), (260, 76, false), (200, 36, false), (140, 36, true),
    ]

    var body: some View {
        VStack(spacing: 10) {
            Spacer(minLength: 0)
            ForEach(Self.bubbles.indices, id: \.self) { index in
                let bubble = Self.bubbles[index]
                RoundedRectangle(cornerRadius: 16)
                    .fill(.quaternary.opacity(0.5))
                    .frame(width: bubble.width, height: bubble.height)
                    .frame(maxWidth: .infinity, alignment: bubble.own ? .trailing : .leading)
            }
            HStack(spacing: 8) {
                if !reduceMotion { ProgressView().controlSize(.small) }
                Text(L10n.tr("Loading current messages…")).font(.footnote).foregroundStyle(.secondary)
            }
            .padding(.vertical, 6)
        }
        .padding(.horizontal, 14)
        .frame(minHeight: 0, maxHeight: .infinity, alignment: .bottom)
        .clipped()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(L10n.tr("Loading current messages…"))
        .accessibilityAddTraits(.updatesFrequently)
        .accessibilityIdentifier("chat.loading")
    }
}

/// Under messages the server has not confirmed. It stands below them, so its coming and going moves no row being read.
struct SavedMessagesNotice: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: 8) {
            if reduceMotion { Image(systemName: "clock.arrow.circlepath") } else { ProgressView().controlSize(.small) }
            Text(L10n.tr("Saved earlier, not current. Refreshing…"))
        }
        .font(.footnote.weight(.medium))
        .foregroundStyle(.orange)
        .frame(maxWidth: .infinity)
        .padding(.horizontal, 14).padding(.vertical, 8)
        .background(.bar)
        .overlay(alignment: .top) { Divider() }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("chat.savedNotice")
    }
}

import SwiftUI

/// The bots offered above the message box while an `@name` is being typed. A tap writes the name; the keyboard stays.
struct BotMentionList: View {
    static let visibleRows: CGFloat = 4.5
    @Environment(MobileStore.self) private var store
    let box: ComposerBox
    let draft: String
    @ScaledMetric(relativeTo: .body) private var rowHeight: CGFloat = 44

    var body: some View {
        if let typed = box.mention, typed.stands(in: draft) {
            let found = BotMention.suggestions(for: typed.partial, in: BotMention.candidates(from: store.bots))
            if !found.isEmpty { list(found) }
        }
    }

    private func list(_ found: [BotMention.Candidate]) -> some View {
        ScrollView {
            VStack(spacing: 0) {
                ForEach(found) { candidate in
                    Button { box.completeMention(with: candidate.name) } label: {
                        HStack(spacing: 10) {
                            BotMark(botID: candidate.bot.id, avatar: store.avatar(of: candidate.bot), size: 28, motion: .still)
                            Text(verbatim: "@" + candidate.name).lineLimit(1).truncationMode(.middle)
                            Spacer(minLength: 0)
                        }
                        .padding(.horizontal, 14)
                        .frame(height: rowHeight)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("chat.mention")
                }
            }
        }
        .scrollBounceBehavior(.basedOnSize)
        .scrollDismissesKeyboard(.never)
        .frame(maxHeight: rowHeight * min(CGFloat(found.count), Self.visibleRows))
        .background(.bar)
        .overlay(alignment: .top) { Divider() }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L10n.tr("Mention a bot"))
        .accessibilityIdentifier("chat.mentions")
    }
}

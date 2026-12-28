import SwiftUI

/// The bot's name in the bar above its chat, with its role or its next model under it. A click opens the bot's settings,
/// where its name and avatar are: the same sheet as Edit in the sidebar's context menu.
///
/// It takes values, not the bot: two `Bot`s with one id are equal, so a rename alone would not redraw it.
struct ChatHeaderTitle: View {
    /// The model that runs now, and the one the next turn starts on.
    struct ModelChange: Equatable { let current: String, next: String }

    /// How far the hover pill stands out around the text. The text itself stays where the header puts it.
    private static let pill = CGSize(width: 6, height: 3)

    let name: String
    let title: String
    let modelChange: ModelChange?
    let edit: () -> Void

    /// What the button shows, for VoiceOver: its label says what a press does.
    var spokenValue: String {
        let detail = modelChange.map { "\($0.current) → \($0.next)" } ?? title
        return detail.isEmpty ? name : "\(name), \(detail)"
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        HoverButtonSurface { hovered in
            Button(action: edit) {
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 5) {
                        Text(verbatim: name).font(.system(size: 15, weight: .semibold))
                        // Always laid out, so that nothing beside the name moves under the pointer.
                        Image(systemName: "pencil").font(.system(size: 11, weight: .medium)).foregroundStyle(.secondary)
                            .opacity(hovered ? 1 : 0).accessibilityHidden(true)
                    }
                    if let modelChange {
                        ViewThatFits(in: .horizontal) {
                            Text(verbatim: "\(modelChange.current) → \(modelChange.next)").fixedSize()
                            Text(verbatim: "Next turn · \(modelChange.next)")
                        }.font(.caption).foregroundStyle(.secondary)
                    } else if !title.isEmpty {
                        Text(verbatim: title).font(.caption).foregroundStyle(.secondary)
                    }
                }
                .lineLimit(1)
                .padding(.horizontal, Self.pill.width).padding(.vertical, Self.pill.height)
                .background(hovered ? Color.primary.opacity(0.055) : Color.clear, in: shape)
                .contentShape(shape)
            }
            .buttonStyle(.plain)
            .help(SimpleCopy.changeNameOrAvatar)
            .accessibilityLabel(SimpleCopy.changeNameOrAvatar)
            .accessibilityValue(spokenValue)
            .accessibilityIdentifier("chat.bot.edit")
            // The header is the window's drag strip; the strip leaves clicks on this probe to the button.
            .chromeProbe("chat_edit_bot")
            .padding(.horizontal, -Self.pill.width).padding(.vertical, -Self.pill.height)
        }
    }
}

extension AppStore {
    /// Opens the bot's settings from the bar above its chat. `source` names the control, for the click log.
    func editFromChatHeader(_ bot: Bot, source: String) {
        UIClickDiagnostics.shared.recordUIAction(action: "edit_bot", source: source, botID: bot.id, botName: bot.name)
        editingBot = bot
    }
}

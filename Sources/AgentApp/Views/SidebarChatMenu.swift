import SwiftUI

/// The one context menu of a sidebar chat, shared by a bot's row, a group's row and a pinned tile: everything a row
/// offers, plus Pin and Move to Section. `askNewSection` opens the name prompt with this chat to put in the new section;
/// `requestDelete` opens the delete confirmation the sidebar owns.
struct SidebarChatMenu: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.workspaceApprovals) private var inboxes
    let chat: SidebarChat
    let askNewSection: (UUID?) -> Void
    let requestDelete: () -> Void

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    @ViewBuilder private var content: some View {
        switch chat {
        case .bot(let bot):
            if store.supportsSleep(bot) {
                let sleeping = store.isSleeping(bot)
                Button(sleeping ? "Wake up" : "Put to sleep", systemImage: sleeping ? "sun.max" : "moon.zzz") {
                    store.setSleeping(!sleeping, for: bot)
                }.disabled(store.sleepChanges.contains(bot.id))
            }
            Button("Edit", systemImage: "pencil") { store.editingBot = bot }
            readMenu(unread: bot.isUnread) { store.markUnread(bot) }
            Button(bot.isHidden ? "Show in Sidebar" : "Hide from Sidebar", systemImage: bot.isHidden ? "eye" : "eye.slash") { store.setHidden(bot, !bot.isHidden) }
            Button(bot.notificationsEnabled ? "Mute Notifications" : "Enable Notifications", systemImage: bot.notificationsEnabled ? "bell.slash" : "bell") { bot.notificationsEnabled.toggle(); store.save() }
        case .group(let group):
            readMenu(unread: group.isUnread) { store.markUnread(group) }
            Button(group.isHidden ? "Show in Sidebar" : "Hide from Sidebar", systemImage: group.isHidden ? "eye" : "eye.slash") { store.setHidden(group, !group.isHidden) }
            Button(group.isMuted ? "Enable Notifications" : "Mute Notifications", systemImage: group.isMuted ? "bell" : "bell.slash") { group.isMuted.toggle(); store.save() }
        }
        Divider()
        if store.isPinned(chat.id) {
            Button("Unpin", systemImage: "pin.slash") { store.setPinned(chat.id, false) }
        } else {
            Button("Pin", systemImage: "pin") { store.setPinned(chat.id, true) }.disabled(!store.canPinMore)
        }
        moveMenu
        Divider()
        switch chat {
        case .bot: Button("Delete", systemImage: "trash", role: .destructive) { requestDelete() }
        case .group: Button("Delete Group", systemImage: "trash", role: .destructive) { requestDelete() }
        }
    }

    /// Mark as Read or Unread, and Dismiss attention while the chat reports a failed send.
    @ViewBuilder private func readMenu(unread: Bool, markUnread: @escaping () -> Void) -> some View {
        if unread { Button("Mark as Read", systemImage: "envelope.open") { store.markRead(chat) } }
        else { Button("Mark as Unread", systemImage: "circle.fill", action: markUnread) }
        let marks = store.clearableMarks(in: chat, inboxes: inboxes)
        if !marks.isEmpty { Button("Dismiss attention", systemImage: "xmark.circle") { store.dismiss(marks) } }
    }

    /// "Move to Section": each section with a tick on the current one, Unsectioned, and a new one.
    private var moveMenu: some View {
        let current: UUID? = store.sidebar.sectionID(of: chat.id)
        return Menu("Move to Section", systemImage: "folder") {
            ForEach(store.sidebar.sections) { section in
                Button { store.moveChat(chat.id, toSection: section.id) } label: {
                    if current == section.id { Label(section.name, systemImage: "checkmark") } else { Text(section.name) }
                }
            }
            Button { store.moveChat(chat.id, toSection: nil) } label: {
                if current == nil { Label("Unsectioned", systemImage: "checkmark") } else { Text("Unsectioned") }
            }
            Divider()
            Button("New Section…", systemImage: "plus") { askNewSection(chat.id) }
        }
    }
}

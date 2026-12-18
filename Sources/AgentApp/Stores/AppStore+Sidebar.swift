import AppKit

extension ChatMessage {
    var contributesToSidebarDate: Bool {
        guard role != .system else { return false }
        if !attachments.isEmpty { return true }
        // Ordinary prose on the first line remains visible regardless of later control fences.
        // NO_REPLY is the one silent marker that starts with a letter.
        if let first = content.first, first.isASCII, first.isLetter, first != "N", first != "n" { return true }
        guard !isSilent else { return false }
        let visible = role == .assistant ? SwarmhubBlock.visibleText(content) : content
        return !visible.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
}

/// One conversation in the sidebar's shared, most-recent-message-first list.
enum SidebarChat: Identifiable {
    case bot(Bot), group(GroupChat)

    var id: UUID {
        switch self { case .bot(let bot): bot.id; case .group(let group): group.id }
    }

    private var messageLists: [[ChatMessage]] {
        switch self {
        case .bot(let bot): [bot.messages]
        case .group(let group): [group.messages]
        }
    }

    /// Setup notices, empty streaming placeholders and drafts are not sent messages.
    func latestMessageDate(archive: ArchivedMessage?) -> Date {
        let cachedDate: Date = switch self {
        case .bot(let bot):
            bot.transcriptCache.latestSidebarDate(bot.messages, revision: bot.historyRevision)
        case .group(let group):
            group.transcriptCache.latestSidebarDate(group.messages, revision: group.historyRevision)
        }
        return max(archive?.timestamp ?? .distantPast, cachedDate)
    }
}

extension AppStore {
    var unhiddenChats: [SidebarChat] {
        bots.filter { !$0.isHidden }.map(SidebarChat.bot) + groups.filter { !$0.isHidden }.map(SidebarChat.group)
    }

    var sidebarChats: [SidebarChat] {
        let chats = unhiddenChats
        // Preserve the existing order for equal timestamps and chats without any messages.
        var dated: [(index: Int, chat: SidebarChat, date: Date)] = []
        for (index, chat) in chats.enumerated() {
            dated.append((index, chat, chat.latestMessageDate(archive: grokHistory.newestVisible(for: chat.id))))
        }
        dated.sort { $0.date == $1.date ? $0.index < $1.index : $0.date > $1.date }
        return dated.map(\.chat)
    }

    func openAndFocusComposer(_ helper: HerdrHelperSelection, of bot: Bot) {
        let window = NSApp?.keyWindow
        let leaving = openHerdrHelper == helper ? nil : window?.firstResponder as? NSTextView
        if let leaving, let window, window.firstResponder === leaving {
            window.makeFirstResponder(nil)
        }
        open(bot, helper: helper, revealInSidebar: false)
        composerFocus = nil
        helperComposerFocus = steeringTarget(helper, of: bot)?.id
        guard helperComposerFocus != nil else { composerKeyboard.cancel(); return }
        composerKeyboard.begin(in: window, leavingEditor: leaving) { [weak self] in
            self?.openHerdrHelper == helper && self?.showOnlyAttention == false
        }
    }

    func openAndFocusComposer(_ chat: SidebarChat) {
        let window = NSApp?.keyWindow
        let switching = openHerdrHelper != nil || openConversation?.id != chat.id
        let leaving = switching ? window?.firstResponder as? NSTextView : nil
        if let leaving, let window, window.firstResponder === leaving {
            window.makeFirstResponder(nil)
        }
        if helperComposerFocus != nil { helperComposerFocus = nil }
        open(chat)
        if case .bot(let bot) = chat, bot.isReadOnlyArchive {
            composerKeyboard.cancel()
            if composerFocus != nil { composerFocus = nil }
        } else {
            let id = chat.id
            composerFocus = id
            composerKeyboard.begin(in: window, leavingEditor: leaving) { [weak self] in self?.openConversation?.id == id && self?.openHerdrHelper == nil }
        }
    }

    func open(_ chat: SidebarChat, preserveScrollTarget: Bool = false) {
        switch chat {
        case .bot(let bot): open(bot, preserveScrollTarget: preserveScrollTarget)
        case .group(let group): open(group, preserveScrollTarget: preserveScrollTarget)
        }
    }

    /// Opens `chat` and jumps directly to the message identified by `identity`, suppressing bottom auto-scroll.
    func open(_ chat: SidebarChat, focusing identity: ChatMessageIdentity, highlight: Bool = true) {
        chatScroll.prepareForJump(chat.id)
        messageHighlight.clear()
        open(chat, preserveScrollTarget: true)
        requestScrollTarget(ChatMessageLocation(conversation: chat.id, identity: identity, highlight: highlight))
    }

    func open(_ chat: SidebarChat, focusing message: ChatMessage, highlight: Bool = true) {
        open(chat, focusing: ChatMessageIdentity(message), highlight: highlight)
    }
}

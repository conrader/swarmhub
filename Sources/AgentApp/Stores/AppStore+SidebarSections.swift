import Foundation

/// Pins, named sections and folds for the sidebar. The rules live in `SidebarOrganisation`; these only guard against
/// an offered restore, change it, and save. `sidebarChats` itself stays the plain recency order.
extension AppStore {
    var showsSampleTeam: Bool {
        let visible = unhiddenChats
        return !visible.isEmpty && visible.allSatisfy { chat in
            if case .bot(let bot) = chat { return bot.isDemo && bot.backend == .mock && bot.sampleRole != nil }
            return false
        }
    }

    var sidebarLayout: SidebarLayout {
        var hasher = Hasher()
        hasher.combine(bots.count)
        for bot in bots {
            hasher.combine(bot.id)
            hasher.combine(bot.isHidden)
            hasher.combine(bot.historyRevision)
            hasher.combine(bot.isDemo)
            hasher.combine(bot.backend)
            hasher.combine(bot.sampleRole)
            hasher.combine(bot.isReadOnlyArchive)
            hasher.combine(bot.transcriptCache.latestSidebarDate(bot.messages, revision: bot.historyRevision))
            hasher.combine(grokHistory.newestVisible(for: bot.id)?.dedupeKey)
        }
        hasher.combine(groups.count)
        for group in groups {
            hasher.combine(group.id)
            hasher.combine(group.isHidden)
            hasher.combine(group.historyRevision)
            hasher.combine(group.transcriptCache.latestSidebarDate(group.messages, revision: group.historyRevision))
            hasher.combine(grokHistory.newestVisible(for: group.id)?.dedupeKey)
        }
        let key = hasher.finalize()
        if let cached = lookupCaches.sidebarLayoutCache, cached.key == key, cached.organisation == sidebar {
            return cached.layout
        }
        let built = SidebarLayout.make(chats: showsSampleTeam ? unhiddenChats : sidebarChats, organisation: sidebar)
        lookupCaches.sidebarLayoutCache = (key, sidebar, built)
        return built
    }

    func isPinned(_ chat: UUID) -> Bool { sidebar.pinned.contains(chat) }
    var canPinMore: Bool { sidebar.canPinMore }

    /// Makes a section, with the chat in it when one is given. False for a refused name.
    @discardableResult
    func createSidebarSection(named name: String, adding chat: UUID? = nil) -> Bool {
        guard storeRestoreOffer == nil else { return false }
        guard sidebar.createSection(named: name, adding: chat) != nil else { return false }
        save(); sidebarLayoutChanged(); return true
    }

    @discardableResult
    func renameSidebarSection(_ id: UUID, to name: String) -> Bool {
        guard storeRestoreOffer == nil else { return false }
        guard sidebar.renameSection(id, to: name) else { return false }
        save(); sidebarLayoutChanged(); return true
    }

    /// Its chats return to Unsectioned; none is deleted.
    func deleteSidebarSection(_ id: UUID) {
        guard storeRestoreOffer == nil else { return }
        sidebar.deleteSection(id); save(); sidebarLayoutChanged()
    }

    func moveSidebarSection(_ id: UUID, by offset: Int) {
        guard storeRestoreOffer == nil else { return }
        sidebar.moveSection(id, by: offset); save(); sidebarLayoutChanged()
    }

    /// nil is the Unsectioned bucket.
    func setSidebarSectionCollapsed(_ id: UUID?, _ collapsed: Bool) {
        guard storeRestoreOffer == nil else { return }
        sidebar.setCollapsed(id, collapsed); save(); sidebarLayoutChanged()
    }

    /// Folds one of the places a chat stands in by its state. Needs you stays open.
    func setSidebarPlaceFolded(_ place: ListPlace, _ folded: Bool) {
        guard storeRestoreOffer == nil else { return }
        sidebar.setFolded(place, folded); save(); sidebarLayoutChanged()
    }

    func moveChat(_ chat: UUID, toSection section: UUID?) {
        guard storeRestoreOffer == nil else { return }
        sidebar.moveChat(chat, toSection: section); save(); sidebarLayoutChanged()
    }

    func setPinned(_ chat: UUID, _ pinned: Bool) {
        guard storeRestoreOffer == nil else { return }
        if pinned { guard sidebar.pin(chat) else { return } } else { sidebar.unpin(chat) }
        save(); sidebarLayoutChanged()
    }
}

import Foundation

struct NativeSidebarRow: Identifiable {
    let thread: HerdrClient.NativeThread
    let target: LiveTerminal
    let depth: Int
    var hasChildren: Bool
    let folded: Bool
    var id: LiveTerminal.Source { target.id }
}

private struct ThreadKey: Hashable {
    let provider: HerdrClient.ChildRuntime
    let id: String
}

/// Stable across snapshots, including when a running session receives its reply.
struct SidebarSessionID: Hashable {
    let parent: HerdrHelperParent
    let session: LiveTerminal.Source
    let serverID: String?
}

extension AppStore {
    private func nativeFoldsKey(for bot: Bot) -> String {
        "sidebar.foldedNativeSessions." + bot.id.uuidString + "." + herdrServer(for: bot).id
    }

    private func nativeFolds(for bot: Bot) -> Set<LiveTerminal.Source> {
        guard let data = defaults.data(forKey: nativeFoldsKey(for: bot)) else { return [] }
        return (try? JSONDecoder().decode(Set<LiveTerminal.Source>.self, from: data)) ?? []
    }

    func setNativeSessionFolded(_ closed: Bool, target: LiveTerminal.Source, for bot: Bot) {
        var folded = nativeFolds(for: bot)
        guard folded.contains(target) != closed else { return }
        if closed { folded.insert(target) } else { folded.remove(target) }
        let key = nativeFoldsKey(for: bot)
        if folded.isEmpty { defaults.removeObject(forKey: key) }
        else if let data = try? JSONEncoder().encode(folded) { defaults.set(data, forKey: key) }
        objectWillChange.send()
    }

    func nativeSidebarRows(_ list: HerdrClient.Helpers, for bot: Bot, includingFolded: Bool = false) -> [NativeSidebarRow] {
        let threads = SampleWorkspace.isCoordinator(bot) ? (list.claudeThreads ?? []) + (list.codexThreads ?? []) : list.nativeThreads
        let folded = nativeFolds(for: bot)
        let ids = Set(threads.map { ThreadKey(provider: $0.provider, id: $0.id) })
        let children = Dictionary(grouping: threads) { ThreadKey(provider: $0.provider, id: $0.parent) }
        let roots = threads.filter { !ids.contains(ThreadKey(provider: $0.provider, id: $0.parent)) }
        var pending = roots.reversed().map { ($0, 0) }
        var seen: Set<ThreadKey> = []
        var result: [NativeSidebarRow] = []
        while let (thread, depth) = pending.popLast() {
            let key = ThreadKey(provider: thread.provider, id: thread.id)
            guard seen.insert(key).inserted else { continue }
            let nested = children[key] ?? []
            let target = LiveTerminal(thread: thread, owner: list.parent, core: list.core)
            let closed = folded.contains(target.id)
            result.append(.init(thread: thread, target: target, depth: depth, hasChildren: !nested.isEmpty, folded: closed))
            if includingFolded || !closed {
                pending += nested.reversed().map { ($0, depth + 1) }
            }
        }
        return result
    }
}


// Both sidebar renderers walk the same ordered rows, including provider threads started by workspace helpers.
enum SidebarSessionItem: Identifiable {
    case workspace(SidebarHelperSession)
    case native(NativeSidebarRow, selection: HerdrHelperSelection, depth: Int)

    var id: LiveTerminal.Source {
        switch self {
        case .workspace(let row): .agent(row.helper.ref)
        case .native(let row, _, _): row.id
        }
    }

    var sidebarID: SidebarSessionID {
        .init(parent: selection.parent, session: id, serverID: selection.native?.server.id)
    }

    var depth: Int {
        switch self {
        case .workspace(let row): row.depth
        case .native(_, _, let depth): depth
        }
    }

    var selection: HerdrHelperSelection {
        switch self {
        case .workspace(let row): row.id
        case .native(_, let selection, _): selection
        }
    }

    var isWorking: Bool {
        switch self {
        case .workspace(let row): row.helper.isWorking
        case .native(let row, _, _): row.thread.isWorking
        }
    }

    var finished: Bool {
        switch self {
        case .native(let row, _, _): ["answered", "stopped", "finished"].contains(row.thread.state)
        case .workspace(let row): row.helper.showingAnswer || ["finished", "gone"].contains(row.helper.state)
        }
    }

    var finishedAt: Date? {
        guard finished else { return nil }
        switch self {
        case .native(let row, _, _):
            let ms = row.thread.completedMs ?? row.thread.createdMs
            return ms > 0 ? Date(timeIntervalSince1970: Double(ms) / 1000) : nil
        case .workspace(let row):
            if let ms = row.helper.reply?.atMs, ms > 0 {
                return Date(timeIntervalSince1970: Double(ms) / 1000)
            }
            return row.helper.createdMs > 0 ? Date(timeIntervalSince1970: Double(row.helper.createdMs) / 1000) : nil
        }
    }

    func withVisibleChildren(_ hasChildren: Bool) -> Self {
        switch self {
        case .workspace(var row):
            row.hasChildren = hasChildren
            return .workspace(row)
        case .native(var row, let selection, let depth):
            row.hasChildren = hasChildren
            return .native(row, selection: selection, depth: depth)
        }
    }

    var terminal: LiveTerminal? {
        switch self {
        case .workspace(let row): row.helper.isLive ? LiveTerminal(agent: row.helper.ref, title: row.helper.name, core: row.core) : nil
        case .native(let row, _, _): row.target
        }
    }
}

struct SidebarSessionGroup: Identifiable {
    let id: HerdrHelperParent
    let rows: [SidebarSessionItem]
}

extension AppStore {
    func sessionsExpanded(for bot: Bot) -> Bool { defaults.object(forKey: bot.sessionsExpandedKey) as? Bool ?? true }

    func setSessionsExpanded(_ expanded: Bool, for bot: Bot) {
        defaults.set(expanded, forKey: bot.sessionsExpandedKey)
        objectWillChange.send()
    }

    func sidebarRoots(for bot: Bot) -> [HerdrHelperParent] {
        Self.sortedSidebarRoots(herdrHelpers.keys.filter { $0.botID == bot.id && $0.source == nil && herdrHelpers[$0]?.hasSidebarSessions == true })
    }

    /// A pin only needs a full-width parent row if there is something to unfold.
    func sidebarSessionGroups(for bot: Bot, roots: [HerdrHelperParent]) -> [SidebarSessionGroup] {
        guard !roots.isEmpty else { return [] }
        return Self.sortedSidebarRoots(roots).compactMap { root in
            var rows = sidebarRows(under: root, for: bot, includeNestedFolds: !sessionsExpanded(for: bot))
            if showOnlyAttention { rows = Self.unfinishedSessions(rows) }
            return rows.isEmpty ? nil : SidebarSessionGroup(id: root, rows: rows)
        }
    }

    /// Needs Attention lists no answered, stopped or finished session; a finished one stays only as the path to an
    /// unfinished child. The normal sidebar keeps them for the stop window.
    static func unfinishedSessions(_ rows: [SidebarSessionItem]) -> [SidebarSessionItem] {
        var keep = Set<SidebarSessionID>(), parents = Set<SidebarSessionID>()
        var ancestors: [SidebarSessionItem] = []
        for item in rows {
            while let last = ancestors.last, last.depth >= item.depth { ancestors.removeLast() }
            if !item.finished {
                keep.insert(item.sidebarID)
                for ancestor in ancestors { keep.insert(ancestor.sidebarID); parents.insert(ancestor.sidebarID) }
            }
            ancestors.append(item)
        }
        return rows.compactMap { keep.contains($0.sidebarID) ? $0.withVisibleChildren(parents.contains($0.sidebarID)) : nil }
    }

    static func sortedSidebarRoots(_ roots: [HerdrHelperParent]) -> [HerdrHelperParent] {
        roots.sorted {
            if $0.groupRuntime != $1.groupRuntime { return ($0.groupRuntime ?? "") < ($1.groupRuntime ?? "") }
            return ($0.archive?.session.createdMs ?? .max) > ($1.archive?.session.createdMs ?? .max)
        }
    }

    /// The inspector and Back can navigate to a session even while its branch is folded.
    func revealSession(_ selection: HerdrHelperSelection, for bot: Bot) {
        guard selection.botID == bot.id else { return }
        let root = HerdrHelperParent(botID: bot.id, groupRuntime: selection.groupRuntime, archive: selection.archive)
        let rows = sessionRows(under: root, for: bot, includingFolded: true)
        let index = rows.firstIndex { row in
            let candidate = row.selection
            guard candidate.parent == selection.parent, candidate.helperID == selection.helperID else { return false }
            if let native = selection.native {
                return candidate.native?.server == native.server && candidate.native?.core == native.core
                    && candidate.native?.owner == native.owner && candidate.native?.thread.provider == native.thread.provider
            }
            return candidate.native == nil
        }
        guard let index else { return }
        var depth = rows[index].depth
        for row in rows[..<index].reversed() where row.depth < depth {
            switch row {
            case .native(let ancestor, _, _): setNativeSessionFolded(false, target: ancestor.id, for: bot)
            case .workspace(let ancestor): setHelperBranchFolded(false, branch: ancestor.branch, for: bot)
            }
            depth = row.depth
            if depth == 0 { break }
        }
        if !sessionsExpanded(for: bot) { setSessionsExpanded(true, for: bot) }
        if let bucket = sidebarLayout.sections.first(where: { $0.isCollapsed && $0.chats.contains { $0.id == bot.id } }) {
            setSidebarSectionCollapsed(bucket.id, false)
        }
        if let place = sidebarPlan.foldedPlace(of: bot.id) { setSidebarPlaceFolded(place, false) }
        if bot.isHidden && !showingHiddenBots { showingHiddenBots = true }
        sidebarReveal = (UUID(), rows[index].sidebarID)
    }

    func sessionRows(under parent: HerdrHelperParent, for bot: Bot, includingFolded: Bool = false) -> [SidebarSessionItem] {
        if includingFolded { return listedSessionRows(under: parent, for: bot, includingFolded: true) }
        return sidebarRows(under: parent, for: bot, includeNestedFolds: false)
    }

    /// Search results can outlive a server move, a new workspace process, or a removed helper.
    func openSidebarSession(_ id: SidebarSessionID, server: String, core: String) -> Bool {
        guard let bot = bots.first(where: { $0.id == id.parent.botID }), herdrServer(for: bot).id == server else { return false }
        let root = HerdrHelperParent(botID: bot.id, groupRuntime: id.parent.groupRuntime, archive: id.parent.archive)
        guard herdrHelpers[root]?.core == core,
              let row = sidebarRows(under: root, for: bot, includeNestedFolds: true).first(where: { $0.sidebarID == id }) else { return false }
        open(bot, helper: row.selection)
        return true
    }

    func sidebarRows(under parent: HerdrHelperParent, for bot: Bot, includeNestedFolds: Bool) -> [SidebarSessionItem] {
        let visible = listedSessionRows(under: parent, for: bot, includingFolded: includeNestedFolds)
        let removed = removedHelpers(for: bot)
        guard autoHideFinishedHelpers || !removed.isEmpty else { return visible }
        let current = now()
        let delay = TimeInterval(autoHideFinishedHelpersMinutes * 60)
        // A finished parent can still own a working child, including inside a folded branch.
        let full = includeNestedFolds ? visible : listedSessionRows(under: parent, for: bot, includingFolded: true)
        var keep = Set<SidebarSessionID>()
        var parentsWithChildren = Set<SidebarSessionID>()
        var ancestors: [SidebarSessionItem] = []
        var nextExpiry: Date?
        for item in full {
            while let last = ancestors.last, last.depth >= item.depth { ancestors.removeLast() }
            let manuallyRemoved = item.finished && removed.contains(item.removalKey)
            let autoHidden: Bool
            if item.finished && autoHideFinishedHelpers {
                if delay <= 0 {
                    autoHidden = true
                } else if let ended = item.finishedAt {
                    let hideAt = ended.addingTimeInterval(delay)
                    if current >= hideAt {
                        autoHidden = true
                    } else {
                        autoHidden = false
                        if nextExpiry == nil || hideAt < nextExpiry! { nextExpiry = hideAt }
                    }
                } else {
                    autoHidden = true
                }
            } else {
                autoHidden = false
            }
            if !manuallyRemoved && !autoHidden {
                keep.insert(item.sidebarID)
                for ancestor in ancestors {
                    keep.insert(ancestor.sidebarID)
                    parentsWithChildren.insert(ancestor.sidebarID)
                }
            }
            ancestors.append(item)
        }
        if let nextExpiry { scheduleFinishedHelperAutoHide(at: nextExpiry, now: current) }
        return visible.compactMap { item in
            guard keep.contains(item.sidebarID) else { return nil }
            return item.withVisibleChildren(parentsWithChildren.contains(item.sidebarID))
        }
    }

    func scheduleFinishedHelperAutoHide(at deadline: Date, now current: Date) {
        guard launchWorkEnabled else { return }
        if let existing = turns.finishedHelperHideDeadline, existing <= deadline, turns.finishedHelperHideTask != nil { return }
        turns.finishedHelperHideTask?.cancel()
        turns.finishedHelperHideDeadline = deadline
        let wait = max(0.25, deadline.timeIntervalSince(current) + 0.25)
        turns.finishedHelperHideTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(wait))
            guard !Task.isCancelled, let self else { return }
            self.turns.finishedHelperHideTask = nil
            self.turns.finishedHelperHideDeadline = nil
            self.objectWillChange.send()
        }
    }

    private func listedSessionRows(under parent: HerdrHelperParent, for bot: Bot, includingFolded: Bool) -> [SidebarSessionItem] {
        func native(under parent: HerdrHelperParent, depth: Int) -> [SidebarSessionItem] {
            guard let list = herdrHelpers[parent], !list.nativeThreads.isEmpty else { return [] }
            let server = herdrServer(for: bot)
            return nativeSidebarRows(list, for: bot, includingFolded: includingFolded).map { row in
                let selection = HerdrHelperSelection(botID: bot.id, helperID: row.thread.id, groupRuntime: parent.groupRuntime,
                                                     source: parent.source, archive: parent.archive,
                                                     native: .init(thread: row.thread, core: list.core, owner: list.parent, server: server))
                return .native(row, selection: selection, depth: depth + row.depth)
            }
        }
        var entries = native(under: parent, depth: 0)
        let helpers = includingFolded ? sidebarSessions(under: parent) : visibleHelperSessions(under: parent, for: bot)
        for helper in helpers {
            entries.append(.workspace(helper))
            if !helper.folded {
                let owner = helper.id.parent.children(of: helper.helper.ref, core: helper.core)
                entries += native(under: owner, depth: helper.depth + 1)
            }
        }
        return entries
    }
}

private struct RemovedHelper: Hashable, Codable {
    let core: String
    let source: LiveTerminal.Source
}

private extension SidebarSessionItem {
    var removalKey: RemovedHelper {
        switch self {
        case .workspace(let row): .init(core: row.core, source: id)
        case .native(let row, _, _): .init(core: row.id.child?.core ?? "", source: id)
        }
    }
}

extension AppStore {
    static let autoHideFinishedHelpersKey = "sidebar.autoHideFinishedHelpers"
    static let autoHideFinishedHelpersMinutesKey = "sidebar.autoHideFinishedHelpersMinutes"
    static let defaultAutoHideFinishedHelpersMinutes = 5
    static let autoHideFinishedHelpersMinutesRange = 0...120

    var autoHideFinishedHelpers: Bool {
        defaults.object(forKey: Self.autoHideFinishedHelpersKey) as? Bool ?? true
    }

    func setAutoHideFinishedHelpers(_ enabled: Bool) {
        defaults.set(enabled, forKey: Self.autoHideFinishedHelpersKey)
        turns.finishedHelperHideTask?.cancel()
        turns.finishedHelperHideTask = nil
        turns.finishedHelperHideDeadline = nil
        objectWillChange.send()
    }

    var autoHideFinishedHelpersMinutes: Int {
        guard let raw = defaults.object(forKey: Self.autoHideFinishedHelpersMinutesKey) as? Int else {
            return Self.defaultAutoHideFinishedHelpersMinutes
        }
        return min(max(raw, Self.autoHideFinishedHelpersMinutesRange.lowerBound),
                   Self.autoHideFinishedHelpersMinutesRange.upperBound)
    }

    func setAutoHideFinishedHelpersMinutes(_ minutes: Int) {
        let clamped = min(max(minutes, Self.autoHideFinishedHelpersMinutesRange.lowerBound),
                          Self.autoHideFinishedHelpersMinutesRange.upperBound)
        defaults.set(clamped, forKey: Self.autoHideFinishedHelpersMinutesKey)
        turns.finishedHelperHideTask?.cancel()
        turns.finishedHelperHideTask = nil
        turns.finishedHelperHideDeadline = nil
        objectWillChange.send()
    }

    private static let removedHelpersPrefix = "sidebar.removedHelpers."

    private func removedHelpersKey(for bot: Bot) -> String {
        Self.removedHelpersPrefix + bot.id.uuidString + "." + herdrServer(for: bot).id
    }

    private func removedHelpers(for bot: Bot) -> Set<RemovedHelper> {
        guard let data = defaults.data(forKey: removedHelpersKey(for: bot)) else { return [] }
        return (try? JSONDecoder().decode(Set<RemovedHelper>.self, from: data)) ?? []
    }

    func removeSidebarHelper(_ item: SidebarSessionItem, for bot: Bot) {
        guard item.finished else { return }
        var removed = removedHelpers(for: bot)
        guard removed.insert(item.removalKey).inserted else { return }
        if let data = try? JSONEncoder().encode(removed) {
            defaults.set(data, forKey: removedHelpersKey(for: bot))
            objectWillChange.send()
        }
    }

    var hasRemovedSidebarHelpers: Bool {
        defaults.dictionaryRepresentation().keys.contains { $0.hasPrefix(Self.removedHelpersPrefix) }
    }

    func restoreSidebarHelpers() {
        for key in defaults.dictionaryRepresentation().keys where key.hasPrefix(Self.removedHelpersPrefix) {
            defaults.removeObject(forKey: key)
        }
        objectWillChange.send()
    }
}

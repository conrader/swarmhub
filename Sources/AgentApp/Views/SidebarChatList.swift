import SwiftUI

/// The chats: the main bot with a big avatar, then five places by state: Needs you, Working, Finished, Resting and, under
/// the person's own folders, Sleeping. What needs the person stands above the scrolling rows, so it stays in sight.
struct SidebarChatList: View {
    @EnvironmentObject private var store: AppStore
    let low: Bool
    let actions: SidebarListActions

    var body: some View {
        AttentionObserving(cache: store.attentionCache) {
            SidebarPlannedList(plan: store.sidebarPlan, low: low, showsHidden: store.showingHiddenBots,
                               hasHidden: !store.hiddenChatBots.isEmpty || store.groups.contains(where: \.isHidden),
                               store: store, actions: actions).equatable()
        }
        .onContinuousHover { phase in
            switch phase {
            case .active: store.sidebarArranger.pointerMoved()
            case .ended: store.sidebarArranger.pointerLeft()
            }
        }
    }
}

/// What a row can ask of the sidebar, which owns the prompts and confirmations.
struct SidebarListActions {
    @Binding var botToDelete: Bot?
    @Binding var groupToDelete: GroupChat?
    let askNewSection: (UUID?) -> Void
    let askRename: (UUID) -> Void
    let askDelete: (UUID) -> Void
}

/// Drawn again only when a row changes its place, not whenever something is polled.
private struct SidebarPlannedList: View, Equatable {
    let plan: SidebarPlan
    let low: Bool, showsHidden: Bool, hasHidden: Bool
    let store: AppStore
    let actions: SidebarListActions
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Namespace private var travel

    nonisolated static func == (a: Self, b: Self) -> Bool {
        a.plan == b.plan && a.low == b.low && a.showsHidden == b.showsHidden && a.hasHidden == b.hasHidden && a.store === b.store
    }

    var body: some View {
        let chats = Dictionary(store.sidebarLayout.chats.map { ($0.id, $0) }) { first, _ in first }
        VStack(spacing: 0) {
            // A card that opens passes in front of the rows it came from.
            needsYou(chats).zIndex(1)
            SidebarSessionScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(items) { item in
                        switch item {
                        case .main(let id): if let chat = chats[id] { row(chat, plan.main?.place) }
                        case .title(let place): SidebarPlaceTitle(place: place, count: plan.count(place), folded: plan.folded.contains(place))
                        case .chat(let id, let place, _): if let chat = chats[id] { row(chat, place) }
                        case .folder(let folder): SidebarFolderHeader(folder: folder, askRename: actions.askRename, askDelete: actions.askDelete)
                        case .emptyFolder: SidebarEmptySectionLine()
                        }
                    }
                    hidden
                }.environment(\.listDrawsSelection, true)
                    .backgroundPreferenceValue(SelectedRowKey.self) { SlidingSelection(row: $0) }
                    .padding(.horizontal, SidebarMetrics.listInset).padding(.bottom, 8)
            }.chromeProbe("sidebar_list")
        }.animation(reduceMotion ? nil : Motion.settle.animation, value: plan)
    }

    @ViewBuilder private func needsYou(_ chats: [UUID: SidebarChat]) -> some View {
        let waiting = plan[.needsYou].compactMap { chats[$0] }
        if !waiting.isEmpty {
            let limit = SidebarMetrics.cardsInSight(low: low)
            VStack(alignment: .leading, spacing: 0) {
                SidebarPlaceTitle(place: .needsYou, count: waiting.count, folded: nil)
                if waiting.count <= limit {
                    cards(waiting)
                } else {
                    // Half of the next card shows, so that nobody misses it.
                    ScrollView { cards(waiting) }.frame(height: (CGFloat(limit) + 0.5) * 92)
                }
            }.padding(.horizontal, SidebarMetrics.listInset).transition(RowFade())
        }
    }

    private func cards(_ waiting: [SidebarChat]) -> some View {
        VStack(spacing: 0) { ForEach(waiting) { row($0, .needsYou) } }.padding(.horizontal, 1)
    }

    private enum Item: Identifiable {
        case main(UUID), title(ListPlace), chat(UUID, ListPlace, fades: Bool), folder(SidebarPlan.Folder), emptyFolder(UUID)
        var id: String {
            switch self {
            case .main(let id): "main." + id.uuidString
            case .title(let place): "title.\(place.rawValue)"
            // A chat keeps its identity from place to place, so its row travels there. Where it only fades, the row in
            // the new place is another one.
            case .chat(let id, let place, let fades): RowTravel.key(id, place: place, reduceMotion: fades)
            case .folder(let folder): "folder." + folder.id.uuidString
            case .emptyFolder(let id): "empty." + id.uuidString
            }
        }
    }

    private var items: [Item] {
        // A place with nobody in it has no title either.
        func rows(_ place: ListPlace) -> [Item] {
            plan[place].isEmpty ? [] : [Item.title(place)] + plan.shown(place).map { Item.chat($0, place, fades: reduceMotion) }
        }
        var items = (plan.top.map { [Item.main($0.id)] } ?? []) + rows(.working) + rows(.finished) + rows(.resting)
        for folder in plan.folders {
            items.append(.folder(folder))
            guard !folder.isFolded else { continue }
            if folder.members == 0 { items.append(.emptyFolder(folder.id)) }
            items += folder.chats.map { .chat($0, .resting, fades: reduceMotion) }
        }
        return items + rows(.sleeping)
    }

    /// A bot's row; under it, while it has helpers, one row for each. With a helper open the helper's row is the chosen one.
    private func row(_ chat: SidebarChat, _ place: ListPlace?) -> some View {
        // The identity stands outermost: the list scrolls to rows it has not built yet by it.
        line(chat, place).modifier(RowTravel(id: chat.id, place: place, namespace: travel)).id(chat.id)
    }

    @ViewBuilder private func line(_ chat: SidebarChat, _ place: ListPlace?) -> some View {
        let pinned = plan.pinned.contains(chat.id)
        switch chat {
        case .bot(let bot):
            SidebarBotSessions(bot: bot) { inset in
                BotRow(bot: bot, drafts: store.drafts, place: place, pinned: pinned, leads: bot.id == plan.main?.id, botToDelete: actions.$botToDelete,
                       askNewSection: actions.askNewSection, headerInset: inset)
            }
        case .group(let group):
            GroupRow(group: group, drafts: store.drafts, place: place, pinned: pinned, botToDelete: actions.$groupToDelete, askNewSection: actions.askNewSection)
        }
    }

    // Nothing hidden, nothing to unfold.
    @ViewBuilder private var hidden: some View {
        if hasHidden {
            Button {
                store.showingHiddenBots.toggle()
                UIClickDiagnostics.shared.recordUIAction(action: "toggle_hidden_chats", source: "sidebar_hidden_chats")
            } label: { SidebarTitleLine(title: L10n.tr("Hidden chats"), count: nil, folded: !showsHidden) }.buttonStyle(.plain)
        }
        if showsHidden {
            ForEach(store.hiddenChatBots) { row(.bot($0), nil) }
            ForEach(store.groups.filter(\.isHidden)) { row(.group($0), nil) }
        }
    }
}

/// One quiet line of 11 points over a run of rows: its name, how many there are and, if it folds, a chevron.
struct SidebarTitleLine: View {
    let title: String; let count: Int?; let folded: Bool?
    var symbol: String? = nil
    /// Without one the title is its own tooltip, for a name that is cut. A tooltip of the whole line belongs here too:
    /// the title's would hide it.
    var tooltip: String? = nil

    var body: some View {
        HStack(spacing: 6) {
            if let symbol { Image(systemName: symbol).font(.system(size: 10, weight: .medium)).accessibilityHidden(true) }
            Text(verbatim: title).font(.system(size: 11, weight: .semibold)).lineLimit(1).truncationMode(.tail).help(tooltip ?? title)
            if let count { Text(verbatim: "\(count)").font(.system(size: 11).monospacedDigit()).contentTransition(.numericText()) }
            Spacer(minLength: 4)
            if let folded { Image(systemName: folded ? "chevron.right" : "chevron.down").font(.system(size: 9, weight: .semibold)).accessibilityHidden(true) }
        }.foregroundStyle(AppColor.quietText).padding(.horizontal, SidebarMetrics.rowPadding)
            .frame(height: SidebarMetrics.sectionHeader, alignment: .center).padding(.top, 6).contentShape(Rectangle())
    }
}

/// A place's title. The whole line folds and unfolds it, as a folder's does; Needs you has no fold.
private struct SidebarPlaceTitle: View {
    @EnvironmentObject private var store: AppStore
    let place: ListPlace; let count: Int; let folded: Bool?

    var body: some View {
        let meaning = place.title + "\n" + HoverHelp.place(place)
        Group {
            if let folded {
                let help = meaning + "\n" + (folded ? L10n.tr("Show %@", place.title) : L10n.tr("Hide %@", place.title))
                Button { store.setSidebarPlaceFolded(place, !folded) } label: { SidebarTitleLine(title: place.title, count: count, folded: folded, tooltip: help) }
                    .buttonStyle(.plain).help(help)
                    .accessibilityValue(folded ? L10n.tr("Folded") : L10n.tr("Open"))
            } else {
                SidebarTitleLine(title: place.title, count: count, folded: nil, tooltip: meaning).help(meaning)
            }
        }
        .accessibilityLabel(count == 1 ? L10n.tr("%@, 1 chat", place.title) : L10n.tr("%@, %lld chats", place.title, count))
        .accessibilityAddTraits(.isHeader)
    }
}

/// A folder's header: the whole line folds and unfolds it. The menu renames, moves and deletes the folder.
struct SidebarFolderHeader: View {
    @EnvironmentObject private var store: AppStore
    let folder: SidebarPlan.Folder
    let askRename: (UUID) -> Void
    let askDelete: (UUID) -> Void

    var body: some View {
        let count = folder.chats.count, index = store.sidebar.sections.firstIndex { $0.id == folder.id }
        Button { store.setSidebarSectionCollapsed(folder.id, !folder.isFolded) } label: {
            SidebarTitleLine(title: folder.name, count: count, folded: folder.isFolded, symbol: "folder")
        }.buttonStyle(.plain)
            .help(folder.isFolded ? L10n.tr("Show %@", folder.name) : L10n.tr("Hide %@", folder.name))
            .accessibilityLabel(count == 1 ? L10n.tr("%@, 1 chat", folder.name) : L10n.tr("%@, %lld chats", folder.name, count))
            .accessibilityValue(folder.isFolded ? L10n.tr("Folded") : L10n.tr("Open"))
            .accessibilityAddTraits(.isHeader)
            .contextMenu {
                Button(L10n.tr("Rename…"), systemImage: "pencil") { askRename(folder.id) }
                Button(L10n.tr("Move Up"), systemImage: "arrow.up") { store.moveSidebarSection(folder.id, by: -1) }.disabled(index == nil || index == 0)
                Button(L10n.tr("Move Down"), systemImage: "arrow.down") { store.moveSidebarSection(folder.id, by: 1) }
                    .disabled(index == nil || index == store.sidebar.sections.count - 1)
                Divider()
                Button(L10n.tr("Delete Section…"), systemImage: "trash", role: .destructive) { askDelete(folder.id) }
            }
    }
}

/// Inbox, Todos, Message board and Integrations: a row each or, in a low window, one icon each in the same line.
struct SidebarPlace: View {
    let title: String; let symbol: String; var count: String? = nil; var urgent = false
    let selected: Bool; let low: Bool; let help: String; let identifier: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Group {
                if low {
                    Image(systemName: symbol).font(.system(size: 14)).foregroundStyle(selected ? AppColor.text : AppColor.secondaryText)
                        .overlay(alignment: .topTrailing) { if count != nil { Circle().fill(urgent ? AppColor.main : AppColor.quietText).frame(width: 5, height: 5).offset(x: 5, y: -3) } }
                        .frame(maxWidth: .infinity)
                } else {
                    HStack(spacing: 9) {
                        Image(systemName: symbol).font(.system(size: 13)).foregroundStyle(AppColor.secondaryText).frame(width: 18)
                        Text(verbatim: title).font(.system(size: 13)).foregroundStyle(AppColor.text).lineLimit(1).layoutPriority(1)
                        Spacer(minLength: 4)
                        if let count { badge(count) }
                    }.padding(.horizontal, SidebarMetrics.rowPadding)
                }
            }.frame(height: 28).contentShape(Rectangle())
                .background(selected ? AppColor.selection : .clear, in: RoundedRectangle(cornerRadius: SidebarMetrics.controlRadius, style: .continuous))
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : []).accessibilityLabel(title)
            .help(HoverHelp.sidebarPlace(title: title, count: count, help: help, low: low)).accessibilityIdentifier(identifier)
    }

    /// Only what waits for the person is black; every other number is quiet.
    @ViewBuilder private func badge(_ count: String) -> some View {
        if urgent {
            Text(verbatim: count).font(.system(size: 11, weight: .semibold).monospacedDigit()).foregroundStyle(AppColor.onMain)
                .padding(.horizontal, 5).frame(minWidth: 18, minHeight: 18).background(AppColor.main, in: Capsule())
        } else {
            Text(verbatim: count).font(.system(size: 11).monospacedDigit()).foregroundStyle(selected ? AppColor.secondaryText : AppColor.quietText).lineLimit(1)
        }
    }
}

import SwiftUI

/// Workspace sidebar geometry in points.
enum SidebarMetrics {
    static let rowHeight: CGFloat = 46, mark: CGFloat = 28, rowPadding: CGFloat = 9, markGap: CGFloat = 10
    /// The bot's face before each of its helpers.
    static let helperMark: CGFloat = 16
    /// The selected row's highlight sits this far in from the column edges.
    static let listInset: CGFloat = 10
    static let selectionRadius: CGFloat = 9, cardRadius: CGFloat = 12, controlRadius: CGFloat = 7, nameSize: CGFloat = 13, fragmentSize: CGFloat = 12
    /// The top utility row centers 28 pt controls cleanly across macOS's 28 pt title zone.
    static let topRow: CGFloat = 36, roundButton: CGFloat = 28, bottomBar: CGFloat = 48
    /// Below this height the places over the list become one row of icons, so that the bots keep their room.
    static let lowWindow: CGFloat = 700
    /// So many cards stand in sight above the scrolling rows; more of them scroll in the same room.
    static func cardsInSight(low: Bool) -> Int { low ? 2 : 3 }
    static let sectionHeader: CGFloat = 27
    /// The main bot over the list. A mark is drawn larger than its box and raised, so the big one needs room over it.
    static let mainMark: CGFloat = 52, mainTopInset: CGFloat = 17
    static let width: (min: CGFloat, ideal: CGFloat, max: CGFloat) = (224, 264, 340)
    /// Settings → Your name (simple page); its first letter is the bottom round button.
    static let accountNameKey = "accountName"
    static func initial(of name: String) -> String {
        name.trimmingCharacters(in: .whitespacesAndNewlines).first.map { String($0).uppercased() } ?? "K"
    }
}

/// The time in a row: "now", "12 min", "3h", "2d". Short, so the name keeps its room.
enum ListTime {
    static func text(_ date: Date, now: Date, locale: Locale = Locale(identifier: L10n.renderLocale ?? L10n.bundle.preferredLocalizations.first ?? "en")) -> String {
        let seconds = max(0, now.timeIntervalSince(date))
        if seconds < 60 { return L10n.tr("now") }
        let units: Set<Duration.UnitsFormatStyle.Unit> = seconds < 3600 ? [.minutes] : seconds < 86_400 ? [.hours] : seconds < 604_800 ? [.days] : [.weeks]
        let style = Duration.UnitsFormatStyle(allowedUnits: units, width: seconds < 3600 ? .abbreviated : .narrow, maximumUnitCount: 1,
                                              fractionalPart: .hide(rounded: .down)).locale(locale)
        return Duration.seconds(seconds).formatted(style)
    }

    /// The time in words, for a tooltip and VoiceOver: "1 hour", "3 hours, 20 minutes", "2 days, 1 hour".
    static func words(_ date: Date, now: Date, locale: Locale = Locale(identifier: L10n.renderLocale ?? L10n.bundle.preferredLocalizations.first ?? "en")) -> String {
        let style = Duration.UnitsFormatStyle(allowedUnits: [.days, .hours, .minutes], width: .wide, maximumUnitCount: 2,
                                              fractionalPart: .hide(rounded: .down)).locale(locale)
        return Duration.seconds(max(0, now.timeIntervalSince(date))).formatted(style)
    }
}

/// What stands beside a chat's name. Nothing is ever drawn on a bot's face.
struct RowMarks {
    var mainBot: String?
    var browser = false, sleeping = false, muted = false, pinned = false, draft = false, unread = false
}

/// Name and time over one plain sentence.
private struct RowText: View {
    let name: String; let standing: ChatStanding; let place: ListPlace; let marks: RowMarks; let now: Date
    var headerInset: CGFloat = 0
    var selected = false
    /// Quiet text would fall under 4.5:1 on a tinted row.
    private var quiet: Color { selected ? AppColor.secondaryText : AppColor.quietText }

    private func mark(_ symbol: String, _ label: String, help: String? = nil) -> some View {
        Image(systemName: symbol).font(.system(size: 9, weight: .medium)).foregroundStyle(quiet).help(help ?? label).accessibilityLabel(label)
    }

    var body: some View {
        let card = place == .needsYou
        VStack(alignment: .leading, spacing: card ? 2 : 1) {
            HStack(alignment: .firstTextBaseline, spacing: 5) {
                Text(verbatim: name).font(.system(size: SidebarMetrics.nameSize, weight: marks.unread || card ? .semibold : .medium))
                    .foregroundStyle(AppColor.text).lineLimit(1).help(name).layoutPriority(1)
                if let main = marks.mainBot { HerdrMainBotStar(label: main) }
                if marks.browser { mark("globe", BrowserBotBadge.label) }
                if marks.sleeping { mark("moon.zzz", L10n.tr("Sleeping"), help: HoverHelp.place(.sleeping)) }
                if marks.muted { mark("bell.slash", L10n.tr("Muted")) }
                if marks.pinned { mark("pin", L10n.tr("Pinned")) }
                Spacer(minLength: 2)
                if marks.draft { mark("pencil", L10n.tr("Unsent draft")) }
                if let since = standing.since {
                    Text(verbatim: ListTime.text(since, now: now)).font(.system(size: 11).monospacedDigit()).foregroundStyle(quiet)
                        .lineLimit(1).fixedSize().help(HoverHelp.chatTime(standing.place, moment: since.hoverMoment))
                }
            }.padding(.trailing, headerInset)
            // An empty sentence still takes its line, so every row is the same height.
            Text(verbatim: standing.sentence.isEmpty ? " " : standing.sentence).font(.system(size: SidebarMetrics.fragmentSize))
                .foregroundStyle(card || place == .finished ? AppColor.text : AppColor.secondaryText)
                .lineLimit(card ? 3 : 1).truncationMode(.tail).fixedSize(horizontal: false, vertical: card)
                .contentTransition(.opacity).help(standing.sentence)
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// One chat in the list: a quiet row, or a raised card while it needs the person. The card's button only opens the chat.
private struct ListRow<Face: View>: View {
    let id: UUID; let name: String; let standing: ChatStanding; let place: ListPlace; let marks: RowMarks; let now: Date
    let selected: Bool; let hovering: Bool; let tint: BotTint
    var headerInset: CGFloat = 0
    var mark = SidebarMetrics.mark
    @ViewBuilder let face: () -> Face

    var body: some View {
        let card = place == .needsYou
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: card ? .top : .center, spacing: SidebarMetrics.markGap) {
                face()
                RowText(name: name, standing: standing, place: place, marks: marks, now: now, headerInset: headerInset, selected: selected)
            }
            if card, !selected {
                Text((standing.action ?? .lookFirst).title).font(.system(size: 12, weight: .medium)).foregroundStyle(AppColor.onMain)
                    .padding(.horizontal, 10).frame(height: 24)
                    .background(AppColor.main.opacity(hovering ? 0.86 : 1), in: RoundedRectangle(cornerRadius: SidebarMetrics.controlRadius, style: .continuous))
                    .padding(.leading, mark + SidebarMetrics.markGap)
            }
        }.padding(.top, mark > SidebarMetrics.mark ? SidebarMetrics.mainTopInset - SidebarMetrics.rowPadding : 0)
            .modifier(RowChrome(id: id, selected: selected, hovering: hovering, card: card, tint: tint))
    }
}

/// The main bot over the places of the list: its big avatar, and under it its name and the one sentence of a row.
private struct MainBotTile<Face: View>: View {
    let id: UUID; let name: String; let standing: ChatStanding; let marks: RowMarks
    let selected: Bool; let hovering: Bool; let tint: BotTint
    @ViewBuilder let face: () -> Face

    private func mark(_ symbol: String, _ label: String, help: String? = nil) -> some View {
        Image(systemName: symbol).font(.system(size: 9, weight: .medium)).foregroundStyle(selected ? AppColor.secondaryText : AppColor.quietText)
            .help(help ?? label).accessibilityLabel(label)
    }

    var body: some View {
        VStack(spacing: 1) {
            face().padding(.bottom, 4)
            HStack(alignment: .firstTextBaseline, spacing: 5) {
                Text(verbatim: name).font(.system(size: SidebarMetrics.nameSize, weight: marks.unread ? .semibold : .medium))
                    .foregroundStyle(AppColor.text).lineLimit(1).help(name).layoutPriority(1)
                if let main = marks.mainBot { HerdrMainBotStar(label: main) }
                if marks.browser { mark("globe", BrowserBotBadge.label) }
                if marks.sleeping { mark("moon.zzz", L10n.tr("Sleeping"), help: HoverHelp.place(.sleeping)) }
                if marks.draft { mark("pencil", L10n.tr("Unsent draft")) }
                // No title over it says that it has finished.
                if marks.unread { SidebarStatusDot(unread: true).help(HoverHelp.place(.finished)).alignmentGuide(.firstTextBaseline) { $0[.bottom] - 1 } }
            }
            // An empty sentence still takes its line, so the list under it stays where it is.
            Text(verbatim: standing.sentence.isEmpty ? " " : standing.sentence).font(.system(size: SidebarMetrics.fragmentSize))
                .foregroundStyle(marks.unread ? AppColor.text : AppColor.secondaryText)
                .lineLimit(1).truncationMode(.tail).contentTransition(.opacity).help(standing.sentence)
        }.frame(maxWidth: .infinity).padding(.top, SidebarMetrics.mainTopInset).padding(.bottom, 7)
            .modifier(RowChrome(id: id, selected: selected, hovering: hovering, tint: tint, height: nil))
    }
}

struct RowChrome: ViewModifier {
    let id: UUID; let selected: Bool; let hovering: Bool; var card = false; var tint: BotTint = .app
    /// nil: as high as what stands in it.
    var height: CGFloat? = SidebarMetrics.rowHeight
    @Environment(\.listDrawsSelection) private var listDrawsSelection
    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: card ? SidebarMetrics.cardRadius : SidebarMetrics.selectionRadius, style: .continuous)
        if card {
            content.padding(SidebarMetrics.rowPadding).contentShape(shape)
                .background(selected ? AnyShapeStyle(tint.selectedCard) : AnyShapeStyle(AppColor.raised), in: shape)
                .overlay { shape.strokeBorder(AppColor.hairline, lineWidth: 0.5) }
                .compositingGroup().shadow(color: AppColor.shadow, radius: 3, y: 1)
                .padding(.bottom, 6)
        } else {
            content.padding(.horizontal, SidebarMetrics.rowPadding).frame(height: height).contentShape(shape)
                .background(selected ? AnyShapeStyle(listDrawsSelection ? AnyShapeStyle(.clear) : AnyShapeStyle(tint.selectedRow))
                            : hovering ? AnyShapeStyle(AppColor.hover) : AnyShapeStyle(.clear), in: shape)
                .anchorPreference(key: SelectedRowKey.self, value: .bounds) {
                    selected && listDrawsSelection ? SelectedRow(id: id, tint: tint, bounds: $0) : nil
                }
        }
    }
}

struct SidebarStatusDot: View {
    var unread = false

    var body: some View {
        Circle().fill(.tint).frame(width: unread ? 6 : 5, height: unread ? 6 : 5)
            .padding(3)
            .background {
                if unread { Circle().fill(.tint.opacity(0.13)) }
            }
            .accessibilityHidden(true)
    }
}

enum SidebarRowState {
    static func accessibilityValue(place: ListPlace, sleeping: Bool, unread: Bool, muted: Bool = false, failed: Bool = false) -> String {
        [place.title, sleeping && place != .sleeping ? L10n.tr("Sleeping") : nil, unread ? L10n.tr("Unread") : nil, muted ? L10n.tr("Muted") : nil,
         failed ? TurnKey.notSentLabel : nil].compactMap { $0 }.joined(separator: ", ")
    }
}

/// A bot in the list: its face, name, one sentence, time and context actions.
struct BotRow: View {
    @ObservedObject var bot: Bot
    let drafts: ComposerDrafts
    var selected: Bool? = nil
    /// Where the list draws the row. It can lag behind the bot's state while the pointer moves; nil asks the store.
    var place: ListPlace? = nil
    var pinned = false
    /// It is the main bot, which stands over the list with a big avatar. While it needs the person it is a card with the same avatar.
    var leads = false
    @Binding var botToDelete: Bot?
    var askNewSection: (UUID?) -> Void = { _ in }
    var headerInset: CGFloat = 0

    var body: some View {
        BotRowBody(bot: bot, draftEntry: drafts.entry(for: bot.id), explicitSelected: selected, explicitPlace: place, pinned: pinned, leads: leads,
                   botToDelete: $botToDelete, askNewSection: askNewSection, headerInset: headerInset)
    }
}

private struct BotRowBody: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.activityNow) private var fixedNow
    @ObservedObject var bot: Bot; @ObservedObject var draftEntry: ComposerDrafts.Entry
    let explicitSelected: Bool?; let explicitPlace: ListPlace?; let pinned: Bool; let leads: Bool; @Binding var botToDelete: Bot?
    var askNewSection: (UUID?) -> Void = { _ in }
    var headerInset: CGFloat = 0
    @State private var hovering = false
    // Delivery and attention changes publish on the attention cache.
    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    @ViewBuilder private var content: some View {
        let pollingBox = store.herdrPolling.botBox(for: bot.id)
        let _ = (pollingBox.presenceRevision, pollingBox.helpersRevision, pollingBox.reading)
        let chat = SidebarChat.bot(bot), draft = draftEntry.text
        let selected = explicitSelected ?? store.workspaceSelection.isDirectBotSelected(bot.id)
        let place = explicitPlace ?? store.listPlace(of: chat)
        let sleeping = store.isSleeping(bot), works = store.isWorking(bot)
        let marks = RowMarks(mainBot: store.herdrMainBotLabel(bot), browser: store.isBrowserBot(bot), sleeping: sleeping, pinned: pinned,
                             draft: !draft.isEmpty && (place == .needsYou || place == .working), unread: bot.isUnread)
        let mark = leads ? SidebarMetrics.mainMark : SidebarMetrics.mark
        let program = store.sidebarProgram(for: bot)
        Button { store.openAndFocusComposer(chat) } label: {
            RowTicking(fast: works) { tick in
                let now = fixedNow ?? tick
                let standing = ChatStanding(store.facts(for: chat, draft: draft, now: now))
                let face = BotAvatar(bot: bot, size: mark, motion: .list, isWorking: works, isHovered: hovering, probe: "sidebar",
                                     isWaiting: place == .needsYou, isAsleep: sleeping)
                if leads, place != .needsYou {
                    MainBotTile(id: bot.id, name: bot.name, standing: standing, marks: marks, selected: selected, hovering: hovering, tint: bot.colours) { face }
                } else {
                    ListRow(id: bot.id, name: bot.name, standing: standing, place: place, marks: marks, now: now, selected: selected, hovering: hovering,
                            tint: bot.colours, headerInset: headerInset, mark: mark) { face }
                }
            }.onHover { hovering = $0 }
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
            .accessibilityValue([SidebarRowState.accessibilityValue(place: place, sleeping: sleeping, unread: bot.isUnread, failed: store.hasConfirmedSendFailure(bot)), program]
                .compactMap { $0 }.joined(separator: ", "))
            .accessibilityIdentifier("sidebar.bot." + bot.name)
            .contextMenu { SidebarChatMenu(chat: chat, askNewSection: askNewSection) { botToDelete = bot } }
    }
}

/// On the row of a bot that has stood at a window in its terminal for an hour or longer: the hand of the chat header,
/// which here opens that terminal. A button of its own beside the row's, so a click on it does not open the chat.
struct StuckWindowMark: View {
    static let width: CGFloat = 22
    @EnvironmentObject private var store: AppStore
    @Environment(\.activityNow) private var fixedNow
    @ObservedObject var bot: Bot
    let window: HerdrStuckWindow

    static func waits(_ name: String, since: Date, now: Date) -> String {
        L10n.tr("%@ has been waiting at a window in its terminal for %@.", name, ListTime.words(since, now: now))
    }

    var body: some View {
        TimelineView(.everyMinute) { _ in
            let waits = Self.waits(bot.name, since: window.since, now: fixedNow ?? .now), opens = L10n.tr("Opens that terminal so you can answer.")
            Button { store.openStuckWindow(of: bot) } label: {
                Image(systemName: "hand.raised.fill").font(.system(size: 10)).foregroundStyle(AppColor.caution)
                    .frame(width: Self.width, height: 24).contentShape(Rectangle())
            }.buttonStyle(.plain).help(waits + " " + opens)
                .accessibilityLabel(waits).accessibilityHint(opens)
                .accessibilityIdentifier("sidebar.stuck_window." + bot.name)
        }
    }
}

/// A working row reads its line every five seconds; every other row only needs its time once a minute.
private struct RowTicking<Content: View>: View {
    let fast: Bool
    @ViewBuilder let content: (Date) -> Content
    var body: some View {
        if fast { SidebarTicking(content: content) } else { TimelineView(.everyMinute) { _ in content(.now) } }
    }
}

/// A group in the list: its members' faces, name, "<Member>: …" sentence and the same context actions as a bot.
struct GroupRow: View {
    @ObservedObject var group: GroupChat
    let drafts: ComposerDrafts
    var place: ListPlace? = nil
    var pinned = false
    @Binding var botToDelete: GroupChat?
    var askNewSection: (UUID?) -> Void = { _ in }

    var body: some View {
        GroupRowBody(group: group, draftEntry: drafts.entry(for: group.id), explicitPlace: place, pinned: pinned,
                     botToDelete: $botToDelete, askNewSection: askNewSection)
    }
}

private struct GroupRowBody: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.activityNow) private var fixedNow
    @ObservedObject var group: GroupChat; @ObservedObject var draftEntry: ComposerDrafts.Entry
    let explicitPlace: ListPlace?; let pinned: Bool; @Binding var botToDelete: GroupChat?
    var askNewSection: (UUID?) -> Void = { _ in }
    @State private var hovering = false
    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    @ViewBuilder private var content: some View {
        let chat = SidebarChat.group(group), draft = draftEntry.text
        let selected = store.workspaceSelection.isGroupSelected(group.id)
        let works = store.isStreaming(in: group)
        let place = explicitPlace ?? store.listPlace(of: chat)
        let marks = RowMarks(muted: group.isMuted, pinned: pinned, draft: !draft.isEmpty && (place == .needsYou || place == .working), unread: group.isUnread)
        Button { store.openAndFocusComposer(chat) } label: {
            RowTicking(fast: works) { tick in
                let now = fixedNow ?? tick
                ListRow(id: group.id, name: group.name, standing: ChatStanding(store.facts(for: chat, draft: draft, now: now)), place: place, marks: marks, now: now,
                        selected: selected, hovering: hovering, tint: .app) {
                    GroupAvatarStack(group: group, members: store.members(of: group), size: SidebarMetrics.mark, isHovered: hovering,
                                     halo: place == .needsYou ? AppColor.raised : AppColor.sidebar, probe: "group:\(group.id)")
                }
            }.onHover { hovering = $0 }
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
            .accessibilityValue(SidebarRowState.accessibilityValue(place: place, sleeping: false, unread: group.isUnread, muted: group.isMuted))
            .contextMenu { SidebarChatMenu(chat: chat, askNewSection: askNewSection) { botToDelete = group } }
    }
}

/// A 28 pt round chrome button with a subtle filled circle and hover feedback (top row `+` menu).
struct RoundSidebarLabel: View {
    let symbol: String?; var text: String? = nil
    var body: some View {
        HoverButtonSurface { hovered in
            Group {
                if let text { Text(text).font(.system(size: 13, weight: .semibold)) }
                else if let symbol { Image(systemName: symbol).font(.system(size: 13, weight: .medium)) }
            }
            .foregroundStyle(hovered ? .primary : .secondary)
            .frame(width: SidebarMetrics.roundButton, height: SidebarMetrics.roundButton)
            .background(Circle().fill(Color.primary.opacity(hovered ? 0.13 : 0.08)))
            .contentShape(Circle())
        }
    }
}

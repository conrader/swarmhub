import SwiftUI

/// Workspace sidebar geometry in points.
enum SidebarMetrics {
    static let rowHeight: CGFloat = 54, mark: CGFloat = 28, rowPadding: CGFloat = 9, markGap: CGFloat = 9
    /// The selected row's highlight sits this far in from the column edges.
    static let listInset: CGFloat = 12
    static let selectionRadius: CGFloat = 7, nameSize: CGFloat = 13, fragmentSize: CGFloat = 12, badge: CGFloat = 12
    /// How strongly the open chat's row is washed with the accent.
    static let selectionWash = 0.14
    /// The top utility row centers 28 pt controls cleanly across macOS's 28 pt title zone.
    static let topRow: CGFloat = 36, roundButton: CGFloat = 28, bottomBar: CGFloat = 48
    /// Pinned strip: big marks, three to a line, the name under each. The tile's top inset leaves room for the mark's
    /// canvas, which is drawn larger than the mark and raised.
    static let pinnedMark: CGFloat = 52, pinnedColumns = 3, pinnedNameSize: CGFloat = 12, maxPinned = 9, pinnedTopInset: CGFloat = 17
    static let sectionHeader: CGFloat = 27
    static let width: (min: CGFloat, ideal: CGFloat, max: CGFloat) = (224, 236, 320)
    static func showsTimestamp(_ date: Date, program: String?, headerInset: CGFloat) -> Bool {
        date != .distantPast && program == nil && headerInset == 0
    }

    /// Settings → Your name (simple page); its first letter is the bottom round button.
    static let accountNameKey = "accountName"
    static func initial(of name: String) -> String {
        name.trimmingCharacters(in: .whitespacesAndNewlines).first.map { String($0).uppercased() } ?? "K"
    }
}

/// Name over a one-line grey fragment, both truncated with "…"; unread makes the name semibold.
private struct RowText: View {
    let name: String; let fragment: String; let unread: Bool
    var program: String? = nil
    var date: Date = .distantPast
    var mainBotLabel: String? = nil
    var headerInset: CGFloat = 0
    private var title: some View {
        HStack(spacing: 5) {
            Text(verbatim: name).font(.system(size: SidebarMetrics.nameSize, weight: unread ? .bold : .semibold))
                .foregroundStyle(.primary).lineLimit(1).help(name)
            if let mainBotLabel { HerdrMainBotStar(label: mainBotLabel) }
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Group {
                if let program {
                    let runtime = Text(verbatim: program).font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(AppColor.secondaryText).lineLimit(1).truncationMode(.tail).help(program)
                    HStack(spacing: 5) {
                        title.layoutPriority(1)
                        Spacer(minLength: 4)
                        runtime
                    }
                } else if SidebarMetrics.showsTimestamp(date, program: program, headerInset: headerInset) {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        title.layoutPriority(1)
                        Spacer(minLength: 0)
                        Text(date, format: .dateTime.month(.abbreviated).day())
                            .font(.system(size: 10).monospacedDigit())
                            .foregroundStyle(AppColor.secondaryText)
                            .lineLimit(1)
                            .help(date.formatted(date: .complete, time: .shortened))
                            .accessibilityHidden(true)
                    }
                } else {
                    title
                }
            }.padding(.trailing, headerInset)
            // A blank fragment still takes its line, so every row is the same height.
            Text(verbatim: fragment.isEmpty ? " " : fragment).font(.system(size: SidebarMetrics.fragmentSize)).foregroundStyle(AppColor.secondaryText)
                .lineLimit(1).truncationMode(.tail).help(fragment)
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct RowChrome: ViewModifier {
    let selected: Bool; let hovering: Bool
    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: SidebarMetrics.selectionRadius)
        content.padding(.horizontal, SidebarMetrics.rowPadding).frame(height: SidebarMetrics.rowHeight).contentShape(shape)
            .background(selected ? AnyShapeStyle(TintShapeStyle().opacity(SidebarMetrics.selectionWash)) : hovering ? AnyShapeStyle(AppColor.selection.opacity(0.6)) : AnyShapeStyle(.clear), in: shape)
            .overlay(alignment: .leading) {
                if selected {
                    Capsule().fill(.tint).frame(width: 2, height: 18)
                        .padding(.leading, 3).accessibilityHidden(true)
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

struct SidebarBotBadge: View {
    let failed: Bool
    let needsAttention: Bool

    static func accessibilityValue(sleeping: Bool, unread: Bool, attention: Bool, failed: Bool) -> String {
        [sleeping ? "Sleeping" : nil, unread ? "Unread" : nil, attention ? "Needs attention" : nil,
         failed ? TurnKey.notSentLabel : nil].compactMap { $0 }.joined(separator: ", ")
    }

    var body: some View {
        if failed || needsAttention {
            let ink = failed ? AppColor.failure : AppColor.caution
            Image(systemName: failed ? "exclamationmark" : "bell.fill")
                .font(.system(size: 7, weight: .semibold))
                .foregroundStyle(ink)
                .frame(width: SidebarMetrics.badge, height: SidebarMetrics.badge)
                .background(ink.opacity(0.19), in: Circle())
                .background(AppColor.sidebar, in: Circle())
                .offset(x: 2, y: 2)
                .accessibilityHidden(true)
        }
    }
}

/// A bot in the sidebar: its mark (with a badge when it needs attention), name, latest-message line and context actions.
struct BotRow: View {
    @ObservedObject var bot: Bot
    let drafts: ComposerDrafts
    var selected: Bool? = nil
    @Binding var botToDelete: Bot?
    var askNewSection: (UUID?) -> Void = { _ in }
    var headerInset: CGFloat = 0

    var body: some View {
        BotRowBody(bot: bot, draftEntry: drafts.entry(for: bot.id), explicitSelected: selected,
                   botToDelete: $botToDelete, askNewSection: askNewSection, headerInset: headerInset)
    }
}

private struct BotRowBody: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.activityNow) private var fixedNow
    @ObservedObject var bot: Bot; @ObservedObject var draftEntry: ComposerDrafts.Entry
    let explicitSelected: Bool?; @Binding var botToDelete: Bot?
    var askNewSection: (UUID?) -> Void = { _ in }
    var headerInset: CGFloat = 0
    @State private var hovering = false
    // Delivery and attention changes publish on the attention cache.
    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    @ViewBuilder private var content: some View {
        let pollingBox = store.herdrPolling.botBox(for: bot.id)
        let _ = (pollingBox.presenceRevision, pollingBox.helpersRevision, pollingBox.reading)
        let selected = explicitSelected ?? store.workspaceSelection.isDirectBotSelected(bot.id)
        let answering = store.isAnswering(bot), coding = store.hasActiveCodingAgent(bot), attention = store.needsAttention(bot)
        let failed = store.hasConfirmedSendFailure(bot)
        let main = store.herdrMainBotLabel(bot)
        let draftText = draftEntry.text
        let date = SidebarChat.bot(bot).latestMessageDate(archive: store.grokHistory.newestVisible(for: bot.id))
        // Sample bots say so instead of showing their canned last message.
        let fragment = { (now: Date) in
            // A bot on a quota fallback says on what, and until when.
            if !answering, store.herdrPrompts[bot.id] == nil, !bot.isUnread, draftText.isEmpty,
               let line = store.herdrFallbackLine(for: bot, now: now) { return line }
            // An agent that waits at a question says so, whatever its last message was.
            if let cap = bot.sessionCapCents, !answering, store.herdrPrompts[bot.id] == nil, !bot.isUnread, draftText.isEmpty {
                if let amount = store.herdrPresence(for: bot)?.usage?.opencodeCostUsd, amount.isFinite, amount > 0 {
                    let spent = amount < 0.0001 ? "<0.0001" : amount.formatted(.number.precision(.fractionLength(2...4)))
                    let limit = (Decimal(cap) / 100).formatted(.number.precision(.fractionLength(2)))
                    return "$" + spent + " / $" + limit
                }
                return HerdrBotRequest.capLabel(cap)
            }
            if let summary = bot.sampleSidebarDetail, draftText.isEmpty { return summary }
            if bot.isDemo { return SimpleCopy.sampleLabel }
            if !answering, store.herdrPrompts[bot.id] != nil { return HerdrPrompt.sidebar }
            return bot.transcriptCache.sidebarFragment(
                messages: bot.messages, revision: bot.historyRevision, draft: draftText,
                isWorking: answering, archiveNewest: store.grokHistory.newestVisible(for: bot.id),
                working: store.workingLine(for: bot, now: now)
            )
        }
        Button { store.openAndFocusComposer(.bot(bot)) } label: {
            HStack(spacing: SidebarMetrics.markGap) {
                BotAvatar(bot: bot, size: SidebarMetrics.mark, motion: .list, isWorking: answering, isHovered: hovering,
                          probe: "sidebar", hasActiveCodingAgent: coding, isBrowserBot: store.isBrowserBot(bot))
                    .overlay(alignment: .bottomTrailing) {
                        SidebarBotBadge(failed: failed, needsAttention: attention)
                    }
                // Re-read the phase during a pause in text, even when no stream event arrives (`SidebarClock`, every 5 s).
                if answering {
                    SidebarTicking { now in RowText(name: bot.name, fragment: fragment(fixedNow ?? now), unread: bot.isUnread, program: store.sidebarProgram(for: bot), date: date, mainBotLabel: main, headerInset: headerInset) }
                } else if let cap = bot.sessionCapCents, store.herdrPrompts[bot.id] == nil, !bot.isUnread, draftText.isEmpty,
                          !(store.herdrFallbackLine(for: bot, now: fixedNow ?? .now) != nil) {
                    SidebarCapRowText(name: bot.name, cap: cap, usageEntry: store.usageEntry(for: bot), unread: bot.isUnread,
                                      program: store.sidebarProgram(for: bot), date: date, mainBotLabel: main, headerInset: headerInset)
                } else {
                    RowText(name: bot.name, fragment: fragment(fixedNow ?? .now), unread: bot.isUnread, program: store.sidebarProgram(for: bot), date: date, mainBotLabel: main, headerInset: headerInset)
                }
                if store.isSleeping(bot) {
                    Image(systemName: "moon.zzz.fill").font(.system(size: 10)).foregroundStyle(.secondary).accessibilityHidden(true)
                }
                if bot.isUnread || answering || coding {
                    SidebarStatusDot(unread: bot.isUnread).offset(y: headerInset > 0 ? 9 : 0)
                }
            }.modifier(RowChrome(selected: selected, hovering: hovering)).onHover { hovering = $0 }
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
            .accessibilityValue(SidebarBotBadge.accessibilityValue(sleeping: store.isSleeping(bot), unread: bot.isUnread, attention: attention, failed: failed))
            .contextMenu { SidebarChatMenu(chat: .bot(bot), askNewSection: askNewSection) { botToDelete = bot } }
    }
}

/// A group in the sidebar: its member cluster (no badge), name, "<Member>: …" line and the same context actions as a bot.
struct GroupRow: View {
    @ObservedObject var group: GroupChat
    let drafts: ComposerDrafts
    @Binding var botToDelete: GroupChat?
    var askNewSection: (UUID?) -> Void = { _ in }

    var body: some View {
        GroupRowBody(group: group, draftEntry: drafts.entry(for: group.id),
                     botToDelete: $botToDelete, askNewSection: askNewSection)
    }
}

private struct GroupRowBody: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.activityNow) private var fixedNow
    @ObservedObject var group: GroupChat; @ObservedObject var draftEntry: ComposerDrafts.Entry; @Binding var botToDelete: GroupChat?
    var askNewSection: (UUID?) -> Void = { _ in }
    @State private var hovering = false
    var body: some View {
        let selected = store.workspaceSelection.isGroupSelected(group.id)
        let working = store.isStreaming(in: group)
        let draftText = draftEntry.text
        let date = SidebarChat.group(group).latestMessageDate(archive: store.grokHistory.newestVisible(for: group.id))
        let fragment = { (now: Date) in SidebarFragment.text(messages: group.messages, draft: draftText,
                                            isWorking: working,
                                            archiveNewest: store.grokHistory.newestVisible(for: group.id),
                                            author: { id in id.flatMap { id in store.bots.first { $0.id == id }?.name } },
                                            working: store.workingLine(for: group, now: now)) }
        Button { store.openAndFocusComposer(.group(group)) } label: {
            HStack(spacing: SidebarMetrics.markGap) {
                GroupAvatarStack(group: group, members: store.members(of: group), size: SidebarMetrics.mark, isHovered: hovering,
                                 halo: selected ? AppColor.selection : AppColor.sidebar, probe: "group:\(group.id)")
                if working {
                    SidebarTicking { now in RowText(name: group.name, fragment: fragment(fixedNow ?? now), unread: group.isUnread, date: date) }
                } else {
                    RowText(name: group.name, fragment: fragment(fixedNow ?? .now), unread: group.isUnread, date: date)
                }
                if group.isMuted { Image(systemName: "bell.slash").font(.system(size: 10)).foregroundStyle(AppColor.secondaryText).accessibilityHidden(true) }
                if group.isUnread || working { SidebarStatusDot(unread: group.isUnread) }
            }.modifier(RowChrome(selected: selected, hovering: hovering)).onHover { hovering = $0 }
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
            .accessibilityValue([group.isUnread ? "Unread" : nil, group.isMuted ? "Muted" : nil].compactMap { $0 }.joined(separator: ", ")).contextMenu {
            SidebarChatMenu(chat: .group(group), askNewSection: askNewSection) { botToDelete = group }
        }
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

/// Isolated spend/cap row text so session token/cost ticks only invalidate capped bot subtitles.
private struct SidebarCapRowText: View {
    let name: String
    let cap: Int
    @ObservedObject var usageEntry: BotUsageEntry
    let unread: Bool
    var program: String? = nil
    var date: Date = .distantPast
    var mainBotLabel: String? = nil
    var headerInset: CGFloat = 0

    var body: some View {
        let fragment: String = {
            if let amount = usageEntry.usage?.opencodeCostUsd, amount.isFinite, amount > 0 {
                let spent = amount < 0.0001 ? "<0.0001" : amount.formatted(.number.precision(.fractionLength(2...4)))
                let limit = (Decimal(cap) / 100).formatted(.number.precision(.fractionLength(2)))
                return "$" + spent + " / $" + limit
            }
            return HerdrBotRequest.capLabel(cap)
        }()
        RowText(name: name, fragment: fragment, unread: unread, program: program, date: date, mainBotLabel: mainBotLabel, headerInset: headerInset)
    }
}

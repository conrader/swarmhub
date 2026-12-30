import SwiftUI

extension Bot {
    var sessionsExpandedKey: String { "sidebar.sessionsExpanded.\(id)" }
}

/// What the folded rows under a bot are, in words: "2 sessions, 1 working, 1 background command".
enum SidebarSessionCount {
    static func text(sessions: Int, working: Int, commands: Int) -> String {
        var parts: [String] = []
        if sessions > 0 || commands == 0 { parts.append(sessions == 1 ? "1 session" : "\(sessions) sessions") }
        if working > 0 { parts.append("\(working) working") }
        if commands > 0 { parts.append(commands == 1 ? "1 background command" : "\(commands) background commands") }
        return parts.joined(separator: ", ")
    }
}

/// The disclosure belongs to the bot. Direct and group sessions keep their own identities.
struct SidebarBotSessions<ParentRow: View>: View {
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let explicitGroups: [SidebarSessionGroup]?
    let parentRow: (CGFloat) -> ParentRow

    init(bot: Bot, groups: [SidebarSessionGroup]? = nil, @ViewBuilder row: @escaping (CGFloat) -> ParentRow) {
        self.bot = bot
        explicitGroups = groups
        parentRow = row
    }

    var body: some View {
        let pollingBox = store.herdrPolling.botBox(for: bot.id)
        let _ = (pollingBox.helpersRevision, pollingBox.presenceRevision)
        let groups = explicitGroups ?? store.sidebarSessionGroups(for: bot, roots: store.sidebarRoots(for: bot))
        let expanded = store.sessionsExpanded(for: bot)
        // Needs Attention has no room for what only runs along.
        let commands = store.showOnlyAttention ? [] : store.backgroundCommands(of: bot)
        let hasSessions = !groups.isEmpty || !commands.isEmpty
        let sessions = groups.reduce(0) { $0 + $1.rows.count }, count = sessions + commands.count
        let working = expanded ? 0 : groups.reduce(0) { $0 + $1.rows.filter(\.isWorking).count }
        let summary = SidebarSessionCount.text(sessions: sessions, working: working, commands: commands.count)
        let countWidth: CGFloat = count < 10 ? 17 : (count < 100 ? 23 : 29)
        let disclosureWidth: CGFloat = expanded ? 28 : countWidth + 11
        // The bot's own terminal opens from its chat header; the row keeps the sessions disclosure, and the mark of a
        // window that has waited there for an hour.
        let stuck = store.stuckWindow(of: bot)
        let controlsWidth: CGFloat = (stuck == nil ? 0 : StuckWindowMark.width) + (hasSessions ? disclosureWidth : 0)
        parentRow(controlsWidth)
            .overlay(alignment: .topTrailing) {
                HStack(spacing: 0) {
                    if let stuck { StuckWindowMark(bot: bot, window: stuck) }
                    if hasSessions {
                        Button {
                            store.setSessionsExpanded(!expanded, for: bot)
                        } label: {
                            HStack(spacing: 3) {
                                if !expanded {
                                    Text(count > 99 ? "99+" : String(count))
                                        .font(.system(size: 11, weight: .semibold)).monospacedDigit()
                                        .frame(width: countWidth, height: 17)
                                        .overlay {
                                            if working > 0 {
                                                Capsule().strokeBorder(.tint, style: StrokeStyle(lineWidth: 1.3, lineCap: .round, dash: [0.5, 2.3]))
                                            }
                                        }
                                }
                                Image(systemName: expanded ? "chevron.down" : "chevron.right")
                            }.font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                                .frame(width: disclosureWidth, height: 24).contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Sessions for " + bot.name)
                        .accessibilityValue(expanded ? "Expanded" : "Collapsed, " + summary)
                        .help(expanded ? "Hide sessions" : "Show " + summary)
                    }
                }.padding(.top, 3)
            }
        if hasSessions && expanded {
            VStack(alignment: .leading, spacing: 2) {
                ForEach(groups) { group in
                    let parent = group.id
                    if let archive = parent.archive, groups.count > 1 {
                        let started = Date(timeIntervalSince1970: Double(archive.session.createdMs) / 1000)
                        let when = started.formatted(date: .abbreviated, time: .shortened)
                        Text([store.helperGroupNames[parent], when].compactMap { $0 }.joined(separator: " · "))
                            .font(.caption).foregroundStyle(.secondary).padding(.leading, 10)
                    } else if let group = store.helperGroupNames[parent] {
                        Text(group).font(.caption).foregroundStyle(.secondary).padding(.leading, 10)
                    }
                    ForEach(group.rows) { item in
                        Group {
                            switch item {
                            case .workspace(let row):
                                HerdrHelperRow(bot: bot, row: row, selected: !store.coversChat && store.openHerdrHelper == row.id) {
                                    store.openAndFocusComposer(row.id, of: bot)
                                }
                            case .native(let row, let selection, _):
                                SidebarNativeThread(bot: bot, row: row, selection: selection)
                            }
                        }.padding(.leading, CGFloat(min(item.depth, 5)) * 10)
                            .contextMenu {
                                if item.finished {
                                    Button("Remove from sidebar", systemImage: "sidebar.left") { store.removeSidebarHelper(item, for: bot) }
                                }
                            }
                            .id(item.sidebarID)
                    }
                }
                ForEach(commands) { SidebarCommandRow(command: $0) }
            }
            .padding(.leading, 8)
            .padding(.trailing, 4)
            .overlay(alignment: .leading) { Rectangle().fill(AppColor.separator).frame(width: 1).accessibilityHidden(true) }
            .padding(.leading, SidebarMetrics.rowPadding + SidebarMetrics.mark / 2)
            .padding(.top, 1)
            .padding(.bottom, 5)
        }
    }
}

/// A shell command that the bot left running, under its helpers: a dot where a helper has its face, what the command
/// does in up to two lines, and how long it has run. The dot and the time stand on the first line. The command itself is
/// in the tooltip (#todo-7026). It has no conversation, so it opens nothing.
struct SidebarCommandRow: View {
    static let height: CGFloat = 26
    let command: HerdrClient.BackgroundCommand

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 7) {
            Image(systemName: "circle.dotted").font(.system(size: 11, weight: .semibold)).foregroundStyle(Color.accentColor)
                .frame(width: SidebarMetrics.helperMark)
            Text(verbatim: command.label).font(.system(size: 11))
                .foregroundStyle(AppColor.secondaryText).lineLimit(2).truncationMode(.tail).multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
            if command.startedMs != nil {
                LiveDurationText(font: .monospacedSystemFont(ofSize: 10, weight: .regular), alignment: .right) { now in
                    command.elapsed(at: now).map { ActivityCopy.duration($0, compact: true) }
                }.fixedSize()
            }
        }.padding(.leading, 5).padding(.trailing, 3).padding(.vertical, 4).frame(minHeight: Self.height)
            .contentShape(Rectangle()).help(HoverHelp.backgroundCommand(command, started: Date.hoverMoment(ms: command.startedMs)))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(L10n.tr("Runs in the background: %@", command.label))
            .accessibilityHint(Text(verbatim: command.command))
    }
}

struct SidebarTerminalButton: View {
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let target: LiveTerminal

    var body: some View {
        let server = store.herdrServer(for: bot)
        let selected = store.showInfo && store.inspectorTerminal?.target?.id == target.id && store.inspectorTerminal?.server == server
        Button {
            store.previewInInspector(.init(server: server, target: target), fallbackBot: bot)
        } label: {
            Image(systemName: "terminal").font(.caption).foregroundStyle(.secondary)
                .frame(width: 24, height: 24)
                .background(selected ? AppColor.selection : Color.clear, in: RoundedRectangle(cornerRadius: 4))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
        .help(HoverHelp.terminalPreview(target.title))
        .accessibilityLabel("Preview terminal for " + target.title)
    }
}

/// Two tight lines: face, name, time and buttons, then the state and the model. What the helper does right now is in the
/// tooltip (#todo-6765).
private struct SidebarSessionRow<Clock: View>: View {
    @Environment(\.colorSchemeContrast) private var contrast
    @State private var hovering = false
    let bot: Bot
    let mark: HelperMark
    let name: String
    let detail: String
    let selected: Bool
    let target: LiveTerminal?
    let folded: Bool
    let toggleBranch: (() -> Void)?
    let accessibilityName: String
    let accessibilityDetail: String
    let helpText: String
    let open: () -> Void
    @ViewBuilder let clock: () -> Clock

    private var controlsWidth: CGFloat { (target == nil ? 0 : 24) + (toggleBranch == nil ? 0 : 24) }

    private var title: some View { Text(verbatim: name).font(.system(size: 12, weight: .semibold)) }
    private var subtitle: some View { Text(verbatim: detail).font(.system(size: 11)).foregroundStyle(AppColor.secondaryText) }
    private var duration: some View { clock().font(.system(size: 10, design: .monospaced)).foregroundStyle(.secondary) }

    var body: some View {
        ZStack(alignment: .topTrailing) {
            Button(action: open) {
                HStack(alignment: .firstTextBaseline, spacing: 7) {
                    // A face has no baseline of its own: its middle stands on the middle of the name's capitals.
                    HelperBotAvatar(bot: bot, mark: mark).alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
                    ViewThatFits(in: .horizontal) {
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(alignment: .firstTextBaseline, spacing: 3) {
                                title.fixedSize()
                                Spacer(minLength: 0)
                                duration.fixedSize()
                            }.padding(.trailing, controlsWidth)
                            Color.clear.frame(height: 14).overlay(alignment: .leading) { subtitle }
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            title.padding(.trailing, controlsWidth)
                            HStack(alignment: .firstTextBaseline, spacing: 3) {
                                subtitle.frame(maxWidth: .infinity, alignment: .leading)
                                duration.fixedSize()
                            }
                        }
                    }.lineLimit(1)
                }.padding(.leading, 5).padding(.trailing, 3).padding(.top, HerdrHelperRow.titleTop)
                    .frame(maxWidth: .infinity, minHeight: HerdrHelperRow.height, alignment: .top).contentShape(Rectangle())
            }.buttonStyle(.plain).accessibilityLabel(accessibilityName).accessibilityValue(accessibilityDetail)
                .accessibilityAddTraits(selected ? .isSelected : []).help(helpText)
            HStack(spacing: 0) {
                if let toggleBranch {
                    Button(action: toggleBranch) {
                        Image(systemName: folded ? "chevron.right" : "chevron.down")
                            .font(.caption).frame(width: 24, height: 24).contentShape(Rectangle())
                    }.buttonStyle(.plain).accessibilityLabel("Sessions for " + name)
                        .accessibilityValue(folded ? "Collapsed" : "Expanded")
                        .help((folded ? "Show" : "Hide") + " the sessions that " + name + " started")
                }
                if let target { SidebarTerminalButton(bot: bot, target: target) }
            }
        }
        .background(selected ? AppColor.selection : hovering ? AppColor.selection.opacity(0.6) : .clear,
                    in: RoundedRectangle(cornerRadius: SidebarMetrics.selectionRadius))
        .overlay {
            if selected, contrast == .increased {
                RoundedRectangle(cornerRadius: SidebarMetrics.selectionRadius).strokeBorder(.primary).allowsHitTesting(false)
            }
        }
        .onHover { hovering = $0 }
    }
}

struct HerdrHelperRow: View {
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let row: SidebarHelperSession
    let selected: Bool
    let open: () -> Void
    private var helper: HerdrClient.Helper { row.helper }
    static let height: CGFloat = 40
    /// Puts the middle of the name on the middle of the 24 pt buttons in the row's corner, with room for the face's ring.
    static let titleTop: CGFloat = 4

    var body: some View {
        SidebarSessionRow(bot: bot, mark: helper.mark, name: helper.name, detail: Self.fragment(helper), selected: selected,
                          target: helper.isLive ? LiveTerminal(agent: helper.ref, title: helper.name, core: row.core) : nil,
                          folded: row.folded, toggleBranch: row.hasChildren ? { store.setHelperBranchFolded(!row.folded, branch: row.branch, for: bot) } : nil,
                          accessibilityName: ["Helper " + helper.name, helper.runLine, helper.statusLine].filter { !$0.isEmpty }.joined(separator: ", "),
                          accessibilityDetail: [Self.state(helper), Self.rowDetail(helper), helper.runLine].filter { !$0.isEmpty }.joined(separator: " · "),
                          helpText: Self.tooltip(helper),
                          open: open, clock: { sessionTime })
    }

    @ViewBuilder private var sessionTime: some View {
        let start = Date(timeIntervalSince1970: Double(helper.createdMs) / 1000)
        if helper.isWorking && helper.createdMs > 1_000_000_000_000 {
            LiveDurationText(
                font: .monospacedSystemFont(ofSize: 10, weight: .regular),
                alignment: .right
            ) { now in
                ActivityCopy.duration(max(0, now.timeIntervalSince(start)), compact: true)
            }.help(HoverHelp.sessionTime(working: true))
        } else if helper.showingAnswer, let end = helper.reply?.atMs, Double(end) >= Double(helper.createdMs) {
            Text(ActivityCopy.duration((Double(end) - Double(helper.createdMs)) / 1000, compact: true)).monospacedDigit()
                .help(HoverHelp.sessionTime(working: false))
        }
    }

    nonisolated private static func rowDetail(_ helper: HerdrClient.Helper) -> String {
        if helper.showingAnswer, let answer = helper.resultPreview {
            return answer.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        }
        if helper.isLive, let activity = helper.sidebarSummary.flatMap(HelperAssignment.readable) { return activity }
        return helper.taskLine
    }

    /// The state in a word or two; `statusLine` has the whole sentence.
    nonisolated private static func state(_ helper: HerdrClient.Helper) -> String {
        if helper.showingAnswer { return helper.statusLine }
        return switch (helper.state, helper.status?.state) {
        case ("live", "blocked"): "Needs input"
        case ("live", "error"): "Reported an error"
        case ("finished", _): "Stopped"
        default: helper.statusLine
        }
    }

    /// The line under the name: "Working · Opus 5.6".
    nonisolated static func fragment(_ helper: HerdrClient.Helper) -> String {
        [state(helper), helper.runLine].filter { !$0.isEmpty }.joined(separator: " · ")
    }

    /// Everything the line leaves out: the whole status, the tool or the answer, and the assignment.
    nonisolated static func tooltip(_ helper: HerdrClient.Helper) -> String {
        let detail = rowDetail(helper)
        return [helper.name, helper.runLine, helper.statusLine, detail == helper.taskLine ? "" : brief(detail), helper.assignment ?? ""]
            .filter { !$0.isEmpty }.joined(separator: " · ")
    }

    /// An answer can be pages long; a tooltip shows how it begins.
    nonisolated static func brief(_ text: String) -> String {
        let line = text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        return line.count > 200 ? line.prefix(200) + "…" : line
    }
}

/// Provider-native threads have a transcript on their owning launch, even when Core has no child PTY.
private struct SidebarNativeThread: View {
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let row: NativeSidebarRow
    let selection: HerdrHelperSelection

    var body: some View {
        let thread = row.thread
        let current = store.openHerdrHelper?.native
        let selected = !store.coversChat && store.openHerdrHelper?.parent == selection.parent
            && current?.owner == selection.native?.owner && current?.core == selection.native?.core && current?.server == selection.native?.server
            && current?.thread.id == thread.id && current?.thread.provider == thread.provider
        let detail = thread.state == "answered" && !thread.reply.isEmpty ? thread.reply : (HelperAssignment.readable(thread.task) ?? thread.taskName ?? "")
        let summary = thread.sidebarSummary.flatMap(HelperAssignment.readable) ?? detail
        let subtitle = [thread.statusLine, thread.model ?? ""].filter { !$0.isEmpty }.joined(separator: " · ")
        return SidebarSessionRow(bot: bot, mark: thread.mark, name: thread.name, detail: subtitle, selected: selected, target: row.target,
                                 folded: row.folded, toggleBranch: row.hasChildren ? { store.setNativeSessionFolded(!row.folded, target: row.id, for: bot) } : nil,
                                 accessibilityName: thread.provider.label + " agent " + thread.name + ", " + thread.statusLine,
                                 accessibilityDetail: [summary, thread.model ?? ""].filter { !$0.isEmpty }.joined(separator: " · "),
                                 helpText: ["Open session for " + thread.name, HerdrHelperRow.brief(summary)].filter { !$0.isEmpty }.joined(separator: " · "),
                                 open: { store.openAndFocusComposer(selection, of: bot) }, clock: { NativeThreadDuration(thread: thread) })
    }
}

struct NativeThreadDuration: View {
    let thread: HerdrClient.NativeThread

    var stateOverride: String? = nil
    var showsStatus = false

    var body: some View {
        let state = stateOverride ?? thread.state
        if state == "working", thread.createdMs > 0 {
            LiveDurationText(
                font: showsStatus
                    ? .monospacedDigitSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
                    : .monospacedSystemFont(ofSize: 10, weight: .regular),
                alignment: showsStatus ? .left : .right
            ) { now in
                Self.captionText(thread: thread, state: state, showsStatus: showsStatus, now: Int64((now.timeIntervalSince1970 * 1000).rounded()))
            }.help(HoverHelp.sessionTime(working: true))
        } else {
            caption(state, now: nil)
        }
    }

    private static func captionText(thread: HerdrClient.NativeThread, state: String, showsStatus: Bool, now: Int64?) -> String? {
        let status = showsStatus ? HerdrClient.NativeThread.statusLabel(state) : nil
        if let ms = thread.elapsedMs(nowMs: now, state: state) {
            let elapsed = ActivityCopy.duration(Double(ms) / 1000, compact: true)
            return [status, elapsed].compactMap { $0 }.joined(separator: " · ")
        }
        return status
    }

    @ViewBuilder private func caption(_ state: String, now: Int64?) -> some View {
        if let text = Self.captionText(thread: thread, state: state, showsStatus: showsStatus, now: now) {
            if thread.elapsedMs(nowMs: now, state: state) == nil {
                Text(verbatim: text)
            } else {
                Text(verbatim: text).help(HoverHelp.sessionTime(working: false))
            }
        }
    }
}

extension HerdrClient.Helper {
    var mark: HelperMark { .helper(isLive: isLive, status: status?.state, answered: answered == true) }
}

extension HerdrClient.NativeThread {
    var mark: HelperMark { .thread(state: state) }
}

extension HelperMark {
    var colour: Color {
        switch self {
        case .working: .accentColor
        case .answered: AppColor.good
        case .needsYou: AppColor.caution
        case .failed: AppColor.failure
        case .ended, .idle: .secondary
        }
    }
}

/// The bot's own face, small, before each of its helpers in the sidebar, with the helper's state round it. The face
/// itself stays still: only the ring of a working helper turns, by the rules of Settings → Appearance → Avatar motion.
struct HelperBotAvatar: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @ObservedObject private var settings = AvatarMotionSettings.shared
    @ObservedObject private var activity = AvatarActivity.shared
    let bot: Bot
    let mark: HelperMark

    var body: some View {
        let size = SidebarMetrics.helperMark, pose = mark.pose
        BotAvatar(bot: bot, size: size, isWorking: pose == .working, isWaiting: pose == .needsYou, isAsleep: pose == .asleep)
            .modifier(HelperMarkFrame(mark: mark, size: size, colour: mark.colour,
                                      turn: HelperMark.turn(preference: settings.effective, reduceMotion: reduceMotion, canMove: activity.canIdle)))
    }
}

/// A helper's state as one small symbol, where its bot is already named: working, waiting at a prompt, failed, answered, ended.
struct HerdrHelperGlyph: View {
    let helper: HerdrClient.Helper
    var body: some View {
        let mark = helper.mark
        let symbol = switch mark {
        case .working: "circle.dotted"
        case .ended: "stop.circle"
        default: mark.badge ?? "circle.dashed"
        }
        Image(systemName: symbol).foregroundStyle(mark.colour).accessibilityHidden(true)
    }
}

/// Helpers available from the conversation and their latest result. It folds to one line ("Hide"), remembered
/// across chats, for a person who does not want it taking room above the message box.
struct HerdrHelperAgentsCard: View {
    let helpers: [HerdrClient.Helper]
    let tint: BotTint
    let openTerminal: (HerdrClient.Helper) -> Void
    let openDetails: (HerdrClient.Helper) -> Void
    @AppStorage("chat.helperAgents.collapsed") private var collapsed = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text("Helper agents").font(WorkspaceType.row).foregroundStyle(tint.ink).accessibilityAddTraits(.isHeader)
                if collapsed {
                    Text(Self.summary(helpers)).font(.caption).foregroundStyle(AppColor.secondaryText).lineLimit(1)
                }
                Spacer(minLength: 4)
                Button {
                    collapsed.toggle()
                } label: {
                    Label(collapsed ? "Show" : "Hide", systemImage: collapsed ? "chevron.up" : "chevron.down")
                }
                .buttonStyle(.appleGhost).controlSize(.small)
                .help(collapsed ? "Show helper agents" : "Hide helper agents")
                .accessibilityIdentifier("chat.helperAgents.toggle")
            }
            if !collapsed {
                if helpers.count > 3 {
                    ScrollView { rows }.frame(height: 144)
                } else {
                    rows
                }
            }
        }
        .padding(.vertical, 6)
        .overlay(alignment: .top) {
            Rectangle().fill(AppColor.separator).frame(height: 0.5).allowsHitTesting(false)
        }
        .modifier(ReadingInset())
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("chat.helperAgents")
    }

    /// The folded card's one line: the helper and its state, or how many there are and how many work.
    nonisolated static func summary(_ helpers: [HerdrClient.Helper]) -> String {
        if helpers.count == 1, let helper = helpers.first { return "\(helper.name) · \(helper.statusLine)" }
        let working = helpers.filter(\.isWorking).count
        return "\(helpers.count) helpers" + (working > 0 ? ", \(working) working" : "")
    }

    private var rows: some View {
        VStack(spacing: 6) {
            ForEach(helpers) { helper in
                HStack(spacing: 8) {
                    HerdrHelperGlyph(helper: helper).font(.callout).frame(width: 16)
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(helper.name).font(WorkspaceType.detail.weight(.semibold)).lineLimit(1).help(helper.name)
                            if !helper.runLine.isEmpty {
                                Text(helper.runLine).font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(1)
                            }
                        }
                        if let result = helper.resultPreview {
                            Text(result).font(.callout).lineLimit(2).accessibilityLabel("Result from \(helper.name): \(result)")
                        } else {
                            Text(helper.statusLine).font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(1)
                        }
                        if helper.resultPreview == nil, !helper.taskLine.isEmpty {
                            Text(helper.taskLine).font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(2).help(helper.taskLine)
                        }
                    }
                    Spacer(minLength: 4)
                    if helper.isLive {
                        Button("Terminal", systemImage: "terminal") { openTerminal(helper) }
                            .labelStyle(.iconOnly)
                            .help("Open terminal for \(helper.name)")
                            .accessibilityLabel("Open terminal for \(helper.name)").accessibilityIdentifier("chat.helper.terminal.\(helper.id)")
                    }
                    Button("Details") { openDetails(helper) }.accessibilityLabel("Details for \(helper.name)")
                }.buttonStyle(.appleSecondary).controlSize(.small)
            }
        }
    }
}

/// Overview's helpers of a Herdr bot, each as a card, with how many run of the number the server allows. Nothing without helpers.
struct HerdrHelpersSection: View {
    let bot: Bot
    static func count(_ list: HerdrClient.Helpers) -> String {
        HerdrHelpersSectionBody.count(list)
    }
    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrHelpersSectionBody(store: relay.store, bot: bot)
        }
    }
}

private struct HerdrHelpersSectionBody: View {
    let store: AppStore
    let bot: Bot
    var body: some View {
        let _ = store.herdrPolling.botBox(for: bot.id).helpersRevision
        if let list = store.herdrHelpers[bot.id], !list.helpers.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .firstTextBaseline) {
                    Text("\(bot.name)’s helper sessions").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                    Spacer(minLength: 4)
                    Text(Self.count(list)).font(.callout).foregroundStyle(AppColor.secondaryText)
                }
                ForEach(list.helpers.filter { !$0.hasOpenTask }) { helper in
                    HerdrHelperCard(helper: helper, selected: store.isOpen(helper, of: bot)) { store.open(helper, of: bot) }
                }
                Text("\(bot.name) hands parts of its work to helpers.\(list.stopAfterSeconds.map { " Each one leaves \(HerdrHelperPolicyDraft.delayLabel($0)) after it answers." } ?? "")")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    /// "2 of 3 running", or "2 running" when the server states no limit.
    nonisolated static func count(_ list: HerdrClient.Helpers) -> String {
        let running = list.helpers.filter(\.isLive).count
        return list.limit.map { "\(running) of \($0) running" } ?? "\(running) running"
    }
}

/// One helper as a card: its state and name, its task, and the difficulty and model as the server names them (in
/// full, never shortened). Pressing it opens the helper's read-only view.
struct HerdrHelperCard: View {
    let helper: HerdrClient.Helper; let selected: Bool; let open: () -> Void

    var body: some View {
        Button(action: open) {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .firstTextBaseline, spacing: 7) {
                    HerdrHelperGlyph(helper: helper).font(.system(size: 13, weight: .semibold))
                    Text(helper.name).font(.system(size: 13, weight: .semibold)).foregroundStyle(.primary).lineLimit(1)
                    Spacer(minLength: 4)
                    Text(helper.statusLine).font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(1)
                }
                if let task = helper.assignment, !task.isEmpty {
                    Text(task).font(WorkspaceType.detail).foregroundStyle(AppColor.secondaryText).lineLimit(2).multilineTextAlignment(.leading).fixedSize(horizontal: false, vertical: true)
                }
                if !helper.runLine.isEmpty { Text(helper.runLine).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true).multilineTextAlignment(.leading) }
            }
            .inspectorCard(padding: 10, selected: selected).contentShape(RoundedRectangle(cornerRadius: AppleMetrics.corner, style: .continuous))
        }.buttonStyle(.plain).help("Helper \(helper.name): \(helper.statusLine). \(helper.assignment ?? "")")
            .accessibilityLabel("Helper \(helper.name), \(helper.runLine), \(helper.statusLine)")
            .accessibilityValue(helper.assignment ?? "")
            .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

/// A helper, read-only, in place of its bot's chat: its task, its tool steps, its latest reply and its terminal.
/// It follows the helper's session on the bridge's event stream (polling it every two seconds where there is none)
/// while the helper runs, and reads it once more when it has ended. A helper the
/// server no longer lists stays on screen as it was last read until the person leaves it.
struct HerdrHelperView: View {
    @Environment(\.compactWorkspaceHeight) private var compactHeight
    @EnvironmentObject private var store: AppStore
    @ObservedObject var bot: Bot
    let selection: HerdrHelperSelection
    let groupName: String?
    let closeOverviewDetails: (() -> Void)?
    /// The helper and its Core as last listed, and its log as last read (a render passes all three in).
    @State private var helper: HerdrClient.Helper?; @State private var core: String?
    @State private var log: HerdrClient.HelperLog?; @State private var problem = ""
    private struct ReadKey: Equatable {
        let selection: HerdrHelperSelection
        let core: String?
        let helper: HerdrClient.AgentRef?
        let attempt: Int
    }
    @State private var showDetails = false
    @State private var readAttempt = 0
    @State private var logServer: HerdrServer?
    @State private var guidance = ""
    @State private var controlError = ""
    @State private var promotion: Task<Void, Never>?
    @State private var stopping = false
    @State private var stopped = false
    @State private var terminal: HerdrTerminalTarget?

    init(bot: Bot, selection: HerdrHelperSelection, helper: HerdrClient.Helper? = nil, core: String? = nil, log: HerdrClient.HelperLog? = nil, groupName: String? = nil, closeOverviewDetails: (() -> Void)? = nil) {
        self.bot = bot; self.selection = selection
        self.groupName = groupName; self.closeOverviewDetails = closeOverviewDetails
        _helper = State(initialValue: helper); _core = State(initialValue: core); _log = State(initialValue: log)
    }

    private var listed: HerdrClient.Helper? { store.herdrHelpers[selection.parent]?.sidebarSessions.first { $0.id == selection.helperID } }
    private var shown: HerdrClient.Helper? { listed ?? helper }
    private var unavailable: Bool { store.herdrHelperReads[selection.parent] == .unavailable }

    var body: some View {
        let pollingBox = store.herdrPolling.botBox(for: bot.id)
        let _ = (pollingBox.helpersRevision, pollingBox.presenceRevision)
        let back = store.backDestination(for: selection, of: bot)
        let pinActions = compactHeight && closeOverviewDetails == nil && !showDetails
        let backTitle = "Back to " + back.name
        VStack(spacing: 0) {
            HStack(spacing: 11) {
                if let closeOverviewDetails {
                    Button("Done", action: closeOverviewDetails)
                        .buttonStyle(.appleSecondary)
                        .keyboardShortcut(.cancelAction)
                } else {
                    ShowSidebarItem()
                    Button {
                        store.open(back, of: bot)
                    } label: { Image(systemName: "chevron.left") }
                        .buttonStyle(.appleIcon).help(backTitle).accessibilityLabel(backTitle)
                }
                BotAvatar(bot: bot, size: 26)
                VStack(alignment: .leading, spacing: 1) {
                    Text([shown?.name ?? "Helper", "Helper of " + back.delegatorName(for: bot)].joined(separator: " · "))
                        .font(.system(size: 14, weight: .semibold)).lineLimit(2).fixedSize(horizontal: false, vertical: true)
                    Text([stopped ? "Stopped" : unavailable ? "Status unavailable" : shown?.statusLine, groupName ?? store.helperGroupNames[selection.parent] ?? selection.groupRuntime].compactMap { $0 }.joined(separator: " · ")).font(.callout).foregroundStyle(AppColor.secondaryText).lineLimit(1)
                }
                Spacer()
                HStack(spacing: 8) {
                    if let shown {
                        if !shown.runLine.isEmpty {
                            FactChip(text: shown.runLine).help(shown.difficultyLine.map { "\(bot.name) called this an \($0.lowercased()), and helpers for those run on \(shown.runLine)." } ?? "The model this helper runs on")
                        }
                        if listed?.isLive == true && !unavailable && !stopped {
                            ChatTerminalMenuButton(
                                server: store.herdrServer(for: bot),
                                target: LiveTerminal(agent: shown.ref, title: shown.name, core: store.herdrHelpers[selection.parent]?.core ?? core),
                                beforePreview: {
                                    if let closeOverviewDetails {
                                        closeOverviewDetails()
                                        store.open(bot, helper: selection)
                                    }
                                },
                                openInteractive: {
                                    terminal = HerdrTerminalTarget(agent: shown.ref, title: "\(bot.name) · \(shown.name)")
                                }
                            )
                        }
                    }
                    if closeOverviewDetails == nil { ShowDetailsItem() }
                }
            }.padding(.horizontal, ChromeMetrics.headerPadding).frame(height: 54).windowDragStrip(probe: "helper_header").background(AppColor.chat)
            Rectangle().fill(AppColor.separator).frame(height: 0.5)
            ScrollView {
                VStack(alignment: .leading, spacing: compactHeight ? 8 : 12) {
                    if unavailable {
                        StatusCard(kind: .info, title: "Helper activity is unavailable.", detail: "Showing the last details received from \(store.herdrServer(for: bot).name).")
                    } else if listed == nil, shown != nil {
                        StatusCard(kind: .info, title: "This helper has finished.", detail: "This is how it looked at the end.")
                    } else if let listed, Self.waitsForAnswer(listed), !stopped {
                        // A question in its own terminal (a permission, a sign-in, a notice) holds the helper until a
                        // person answers there; nothing here answers it.
                        StatusCard(kind: .warning, title: Self.waitTitle(listed),
                                   detail: "It asked in its terminal and does nothing until you answer there.") {
                            Button(listed.status?.kind?.lowercased() == "auth" ? "Sign in here" : "Answer here") {
                                terminal = HerdrTerminalTarget(agent: listed.ref, title: "\(bot.name) · \(listed.name)")
                            }.buttonStyle(.appleProminent).controlSize(.small).accessibilityIdentifier("helper.answer")
                        }
                    }
                    if showDetails || closeOverviewDetails != nil {
                    helperPart("Task", detail: stopped ? "Stopped" : shown?.statusLine) {
                        if let task = shown?.task ?? log?.tasks.first?.text, !task.isEmpty {
                            Text(Self.assignment(task)).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        } else if log == nil {
                            quiet(problem.isEmpty ? "Loading…" : "Task unavailable.")
                        } else { quiet("No task recorded.") }
                        ForEach(Array(followUps(after: shown?.task).enumerated()), id: \.offset) { _, text in
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Follow-up").font(.caption).foregroundStyle(.secondary)
                                Text(Self.assignment(text)).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }
                    HelperGuidanceCard(selection: selection, bot: bot)
                    helperPart(log.map { "Steps (\($0.tools.count))" } ?? "Steps", detail: shown?.runLine) {
                        if let tools = log?.tools, !tools.isEmpty { ForEach(tools, id: \.seq) { step($0, running: shown?.isWorking == true) } }
                        else if log == nil { quiet(problem.isEmpty ? "Loading…" : "Steps unavailable.") }
                        else { quiet("No steps yet.") }
                    }
                    if let items = log?.publications, !items.isEmpty {
                        helperPart("Published results", detail: nil) {
                            publicationCards(items.compactMap(HerdrPublishedResult.init), from: shown)
                        }
                    }
                    helperPart(shown?.answered != true && log?.draft?.isEmpty == false ? "Reply so far" : "Latest reply", detail: nil) {
                        if let text = log?.latestReply(answered: shown?.answered == true), !text.isEmpty {
                            NativeSessionReply(text: text, media: latestMedia(for: shown))
                        } else if let latest = shown?.resultPreview {
                            NativeSessionReply(text: latest, media: previewMedia(shown))
                            if shown?.reply?.truncated == true { quiet("Showing the saved excerpt.") }
                        } else {
                            if stopped { quiet("Stopped before replying.") }
                            else if log == nil { quiet(problem.isEmpty ? "Loading…" : "Reply unavailable.") }
                            else if shown?.isLive == false || shown?.answered == true { quiet("No reply recorded.") }
                            else { quiet("No reply yet.") }
                        }
                        if let screen = log?.screen, !screen.isEmpty {
                            Divider()
                            ScrollView([.horizontal, .vertical]) {
                                Text(screen).font(.system(size: 11, design: .monospaced)).textSelection(.enabled).fixedSize()
                                    .frame(maxWidth: .infinity, alignment: .leading).padding(8)
                            }.frame(maxWidth: .infinity, alignment: .leading)
                                .frame(maxHeight: 150).fixedSize(horizontal: false, vertical: true)
                                .background(AppColor.sidebar, in: RoundedRectangle(cornerRadius: 4))
                                .accessibilityLabel("Terminal output")
                        }
                    }
                    } else {
                        HelperGuidanceHistory(selection: selection, bot: bot) { instructions in
                            conversation(shown, guidance: instructions)
                        }
                    }
                    if closeOverviewDetails == nil {
                        Button(showDetails ? "Show conversation" : "Session details") { showDetails.toggle() }
                        if showDetails { RemoveFinishedHelperButton(selection: selection, bot: bot) }
                    }
                    if !pinActions { steerButton }
                    if let shown, listed?.isLive == true && !unavailable && !stopped {
                        VStack(alignment: .leading, spacing: 8) {
                            if selection.archive == nil && (showDetails || closeOverviewDetails != nil) {
                                HStack {
                                    TextField("Guide this helper through \(bot.name)…", text: $guidance)
                                        .onSubmit { guide(shown) }
                                        .accessibilityIdentifier("helper.guidance")
                                    Button("Send to \(bot.name)") { guide(shown) }
                                        .disabled(guidance.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                                }
                            }
                            if !pinActions { stopButton(shown) }
                        }.disabled(stopping)
                    }
                    if let shown, let core {
                        let existing = store.promotedBot(for: shown.ref, core: core, parent: bot)
                        Button(existing.map { "Open \($0.name) chat" } ?? "Promote to bot", systemImage: "person.crop.circle.badge.plus") {
                            controlError = ""
                            promotion = Task {
                                defer { promotion = nil }
                                do {
                                    let promoted = try await store.promoteHelper(shown, core: core, selection: selection, of: bot)
                                    guard !Task.isCancelled else { return }
                                    closeOverviewDetails?()
                                    store.open(promoted)
                                } catch { controlError = error.localizedDescription }
                            }
                        }
                        .disabled(promotion != nil || (existing == nil && (unavailable || listed == nil)))
                        .accessibilityIdentifier("helper.promote")
                        .help("Open a permanent chat with this helper’s model, tasks and replies.")
                    }
                    if !controlError.isEmpty {
                        Text(controlError).font(.callout).foregroundStyle(AppColor.caution)
                    }
                    if !problem.isEmpty {
                        Text(problem).font(.caption).foregroundStyle(AppColor.caution).textSelection(.enabled)
                        Button("Retry history") { readAttempt += 1 }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.vertical, compactHeight ? 8 : 18)
                .modifier(ReadingInset())
            }
            if pinActions {
                CompactHelperFooter {
                    HStack {
                        if let shown, listed?.isLive == true && !unavailable && !stopped {
                            stopButton(shown).disabled(stopping)
                        }
                        steerButton
                    }
                } composer: { composer }
            } else { composer }
        }.background(AppColor.chat)
            .sheet(item: $terminal) { target in HerdrTerminalSheet(bot: bot, agent: target.agent, title: target.title) }
            .task(id: ReadKey(selection: selection, core: store.herdrHelpers[selection.parent]?.core ?? core,
                              helper: shown?.ref, attempt: readAttempt)) {
                problem = ""
                await follow()
            }
            .onDisappear { promotion?.cancel() }
            .onChange(of: listed) { _, now in if let now { helper = now } }
            .onChange(of: store.herdrHelpers[selection.parent]?.core) { _, now in if let now { core = now } }
    }

    @ViewBuilder private var composer: some View {
        if !showDetails, closeOverviewDetails == nil, let target = store.steeringTarget(selection, of: bot) {
            let canStop = shown?.isWorking == true && listed?.isLive == true && !unavailable && !stopped
            HelperChatComposer(
                target: target,
                bot: bot,
                draft: store.helperChatDrafts[target.id] ?? "",
                canStop: canStop,
                isStopping: stopping,
                stop: shown.map { current in { triggerStop(current) } }
            ).id(target.id)
        }
    }

    private var steerButton: some View {
        Button(selection.archive == nil ? "Steer via " + bot.name : "Open " + (store.groupOwningHelper(selection, of: bot)?.name ?? bot.name), systemImage: "arrow.right") {
            if store.beginHelperSteering(selection, of: bot) { closeOverviewDetails?() }
            else { controlError = "The group session that started this helper is no longer available." }
        }.buttonStyle(.appleProminent).controlSize(.large).accessibilityIdentifier("helper.steerViaParent")
    }

    private func stopButton(_ shown: HerdrClient.Helper) -> some View {
        Button("Stop helper", systemImage: "stop.circle") {
            triggerStop(shown)
        }.buttonStyle(.appleDestructive).controlSize(.large).accessibilityIdentifier("helper.stop")
    }

    private func triggerStop(_ shown: HerdrClient.Helper) {
        stopping = true
        controlError = ""
        Task {
            defer { stopping = false }
            do {
                try await store.stopHelper(shown, selection: selection, of: bot)
                stopped = true
                await store.refreshHerdrHelpers(on: store.herdrServer(for: bot).id)
            } catch { controlError = error.localizedDescription }
        }
    }

    private func guide(_ helper: HerdrClient.Helper) {
        guard !stopping, !guidance.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if store.guideHelper(helper, selection: selection, of: bot, instruction: guidance) {
            guidance = ""
            closeOverviewDetails?()
        } else {
            controlError = store.errorMessage ?? "The parent session could not accept this instruction."
        }
    }

    private func quiet(_ text: String) -> some View { Text(text).font(WorkspaceType.detail).foregroundStyle(AppColor.secondaryText) }

    /// "Running a command" and its command line; the last unfinished step of a working helper is the one running now.
    private func step(_ call: HerdrClient.ToolCall, running: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: call.failed ? "xmark.circle" : call.finished ? "checkmark.circle" : running ? "circle.dotted" : "circle")
                .font(.system(size: 11)).foregroundStyle(call.failed ? Color.red : call.finished ? AppColor.sage : .secondary).frame(width: 14)
            let tool = HerdrBackend.toolName(call.tool)
            HelperStepContent(label: tool == "bash" ? (running && !call.finished ? "Running command" : "Command") : ActivityCopy.label(tool),
                              detail: call.detail, start: call.startedMs, end: call.completedMs, running: running && !call.finished)
        }
    }

    private func media(for helper: HerdrClient.Helper?, server: HerdrServer?, entry: String, results: [HerdrPublishedResult] = []) -> HelperReplyMedia? {
        guard let helper, let core, let server, store.herdrServer(id: server.id) == server, !bot.isDemo else { return nil }
        return .init(server: server, core: core, agent: helper.ref, entry: ["managed", entry],
                     published: results.isEmpty ? nil : .init(serverID: server.id, items: results))
    }

    private var draftEntry: String { "draft-" + String(log?.tasks.last?.id ?? 0) }

    private func latestMedia(for shown: HerdrClient.Helper?) -> HelperReplyMedia? {
        let writing = shown?.answered != true && log?.draft?.isEmpty == false
        let id = writing ? nil : log?.replies.last?.id
        return media(for: shown, server: logServer, entry: id.map(String.init) ?? draftEntry,
                     results: log?.results(forReply: id ?? Int.max) ?? [])
    }

    @ViewBuilder private func publicationCards(_ items: [HerdrPublishedResult], from helper: HerdrClient.Helper?) -> some View {
        if let source = media(for: helper, server: logServer, entry: "", results: items), let results = source.published {
            HerdrReplyFiles(messageID: source.publicationID, results: results)
        }
    }

    private func previewMedia(_ shown: HerdrClient.Helper?) -> HelperReplyMedia? {
        guard let listed, listed == shown, let result = listed.reply else { return nil }
        return media(for: listed, server: store.herdrAgentPresence[bot.id]?.server, entry: String(result.id))
    }

    private func chatTask(_ text: String, from helper: HerdrClient.Helper?, followUp: Bool = false) -> some View {
        helperPart(followUp ? "Follow-up" : "Task", detail: helper?.statusLine) {
            Text(Self.assignment(text)).textSelection(.enabled)
        }.accessibilityElement(children: .contain).accessibilityIdentifier("helper.chatTask")
    }

    @ViewBuilder private func chatSteps(_ helper: HerdrClient.Helper?) -> some View {
        if let tools = log?.tools {
            HelperChatSteps(steps: tools, title: "Steps (\(tools.count))", model: helper?.runLine) { call in
                step(call, running: helper?.isWorking == true)
            }
        }
    }

    @ViewBuilder private func conversation(_ shown: HerdrClient.Helper?, guidance: [ChatMessage]) -> some View {
        let history = HelperConversationEvent.timeline(journal: log.map { $0.tasks + $0.replies + $0.publications } ?? [],
                                                       guidance: guidance)
        let draft = shown?.answered == true ? nil : log?.draft.flatMap { $0.isEmpty ? nil : $0 }
        let lastReply = log?.replies.last
        let currentTask = log?.tasks.last?.id
        let hasCurrentReply = lastReply.map { reply in
            guard let currentTask else { return true }
            return reply.answerTo.map { $0.id == currentTask } ?? (reply.id > currentTask)
        } ?? false
        let showStepsAtReply = draft == nil && hasCurrentReply
        if log?.tasks.isEmpty != false, let task = shown?.task { chatTask(task, from: shown) }
        ForEach(history) { event in
            switch event {
            case .guidance(let message):
                HelperChatGuidance(message: message, botName: bot.name)
            case .journal(let item):
                if let result = HerdrPublishedResult(item) {
                    publicationCards([result], from: shown)
                } else if item.kind == "reply" {
                    let current = showStepsAtReply && item.id == lastReply?.id
                    if current { chatSteps(shown) }
                    HelperChatReply(title: current ? "Latest reply" : "Reply", text: item.text,
                                    media: media(for: shown, server: logServer, entry: String(item.id),
                                                 results: log?.results(forReply: item.id) ?? []),
                                    output: current ? log?.screen : nil)
                } else {
                    chatTask(item.text, from: shown, followUp: item.id != log?.tasks.first?.id)
                }
            }
        }
        if !showStepsAtReply {
            chatSteps(shown)
            let preview = lastReply == nil ? shown?.resultPreview : nil
            HelperChatReply(title: draft == nil ? "Latest reply" : "Reply so far", text: draft ?? preview,
                            placeholder: shown?.answered == true ? "No reply recorded." : "No reply yet.",
                            media: draft == nil ? previewMedia(shown) : latestMedia(for: shown), output: log?.screen)
        }
    }

    /// A running helper that Herdr says is held at a question in its terminal.
    nonisolated static func waitsForAnswer(_ helper: HerdrClient.Helper) -> Bool {
        helper.isLive && helper.status?.state == "blocked"
    }

    nonisolated static func waitTitle(_ helper: HerdrClient.Helper) -> String {
        helper.status?.kind?.lowercased() == "auth" ? "\(helper.name) needs you to sign in" : "\(helper.name) is waiting for your answer"
    }

    static func assignment(_ source: String) -> AttributedString {
        guard HelperAssignment.readable(source) != nil else { return AttributedString(HelperAssignment.unavailable) }
        var result = AttributedString()
        var start = source.startIndex
        for span in source.ranges(of: #/`[^`]+`/#) {
            result.append(AttributedString(source[start..<span.lowerBound]))
            var code = AttributedString(source[span].dropFirst().dropLast())
            code.inlinePresentationIntent = .code
            code.font = .body.monospaced()
            result.append(code)
            start = span.upperBound
        }
        result.append(AttributedString(source[start...]))
        return result.highlightingInlineCode
    }

    /// Every later task the helper was given (`helper send`).
    private func followUps(after task: String?) -> [String] {
        let texts = (log?.tasks ?? []).map(\.text)
        return texts.first == task || task == nil ? Array(texts.dropFirst()) : texts.filter { $0 != task }
    }

    private func follow() async {
        if let listed { helper = listed }
        if let known = store.herdrHelpers[selection.parent]?.core { core = known }
        // The helper's own session on the event stream; a server without one, or a stream that breaks, is polled.
        if (listed ?? helper)?.isLive == true, await followStream() { return }
        while !Task.isCancelled {
            let live = listed?.isLive == true
            await read()
            // An ended helper changes no more: that read was the last one.
            guard live else { return }
            try? await Task.sleep(for: .seconds(2))
        }
    }

    /// Follows the helper on its event stream until its session ends (true). Its terminal is not in the stream and is
    /// read every two seconds beside it. False when the stream could not be opened or broke: the caller polls.
    private func followStream() async -> Bool {
        let server = store.herdrServer(for: bot)
        guard store.launchWorkEnabled, let helper = listed ?? helper, let events = try? store.herdrHelperEvents(helper.ref, of: bot) else { return false }
        let screens = Task { @MainActor in
            while !Task.isCancelled {
                if let screen = await store.herdrHelperScreen(helper.ref, of: bot), !Task.isCancelled { if log == nil { log = HerdrClient.HelperLog() }; log?.screen = screen }
                try? await Task.sleep(for: .seconds(2))
            }
        }
        defer { screens.cancel() }
        var held = HerdrClient.HelperLog(), draftID: String?
        do {
            for try await event in events {
                guard held.apply(event, draftID: &draftID) else { return false }
                if case .heartbeat = event { continue }
                held.screen = log?.screen
                guard !Task.isCancelled else { return true }
                show(held, server: server)
                if case .end = event { return true }
            }
        } catch {}
        return false
    }

    private func show(_ fresh: HerdrClient.HelperLog, server: HerdrServer) {
        logServer = server
        if fresh != log { log = fresh }
        problem = ""
    }

    private func read() async {
        guard let helper = listed ?? helper, let core else {
            if !Task.isCancelled { problem = "The workspace hasn’t reported this helper’s history." }
            return
        }
        do {
            let server = store.herdrServer(for: bot)
            let fresh = try await store.herdrHelperLog(helper.ref, core: core, of: bot, includeScreen: helper.isLive)
            guard !Task.isCancelled else { return }
            show(fresh, server: server)
        } catch { if log == nil, !Task.isCancelled { problem = error.localizedDescription } }
    }
}

@MainActor
func helperPart<Content: View>(_ title: String, detail: String?, @ViewBuilder content: () -> Content) -> some View {
    helperPart(title, detail: {
        if let detail, !detail.isEmpty { Text(verbatim: detail) }
    }, content: content)
}

func helperPart<Detail: View, Content: View>(_ title: String, @ViewBuilder detail: () -> Detail, @ViewBuilder content: () -> Content) -> some View {
    VStack(alignment: .leading, spacing: 0) {
        HStack(spacing: 8) {
            Text(title).font(WorkspaceType.row).accessibilityAddTraits(.isHeader)
            Spacer(minLength: 4)
            detail().font(.callout.monospaced()).foregroundStyle(AppColor.secondaryText).lineLimit(1)
        }.padding(.horizontal, 12).padding(.vertical, 8)
        Divider()
        VStack(alignment: .leading, spacing: 6) { content() }
            .frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 12).padding(.vertical, 10)
    }.background(AppColor.card, in: RoundedRectangle(cornerRadius: 7))
        .overlay { RoundedRectangle(cornerRadius: 7).strokeBorder(AppColor.separator) }
}

struct RemoveFinishedHelperButton: View {
    @EnvironmentObject private var store: AppStore
    let selection: HerdrHelperSelection
    let bot: Bot

    var body: some View {
        let root = HerdrHelperParent(botID: bot.id, groupRuntime: selection.groupRuntime, archive: selection.archive)
        if let item = store.sessionRows(under: root, for: bot).first(where: { $0.selection == selection && $0.finished }) {
            Button("Remove from sidebar") {
                store.removeSidebarHelper(item, for: bot)
                store.open(bot)
            }
        }
    }
}

import SwiftUI
@preconcurrency import BotAvatarsKit

/// Where a row leads: a bot's chat, or a helper's conversation.
enum BotRoute: Hashable {
    case bot(String, connection: UUID)
    case helper(SessionRef, title: String, connection: UUID)

    @MainActor func chat(in store: MobileStore) -> ChatView? {
        guard case .bot(let id, let epoch) = self, epoch == store.connectionID,
              let bot = store.bots.first(where: { $0.id == id }) else { return nil }
        return ChatView(bot: bot, connection: epoch)
    }
}

/// The bots as the Mac's sidebar shows them: the main bot over the list, then the places (Needs you, Working, Finished,
/// Resting, the Mac's folders, Sleeping), each bot with its running and recently finished helpers under it.
struct BotListView: View {
    let connection: UUID
    @Environment(MobileStore.self) private var store
    @State private var search = ""
    @State private var path: [BotRoute] = []
    @State private var showsMeetingRecorder = false
    @State private var showsVault = false
    @State private var newBot: BotEditorDraft?
    /// A bot just created here, opened once the editor is away.
    @State private var createdBotID: String?

    private var sections: [BotListSection] {
        let query = search.trimmingCharacters(in: .whitespaces)
        guard query.isEmpty else {
            let found = store.bots.filter { $0.name.localizedCaseInsensitiveContains(query) }
            return [BotListSection(id: "search", title: nil, kind: .search, collapsed: false,
                                   bots: BotListModel.newestFirst(found, localLatestAtMs: store.listSnapshot.latestAtMsByBot))]
        }
        return store.listSnapshot.sections
    }

    var body: some View {
        NavigationStack(path: $path) {
            List {
                ConnectionBanner()
                if let problem = store.problem {
                    Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                }
                ForEach(sections) { section in
                    if let title = section.title {
                        Section {
                            if !section.collapsed { rows(section.bots) }
                        } header: {
                            SectionHeader(title: title, count: section.bots.count, collapsed: section.collapsed,
                                          unread: section.bots.contains { $0.unread > 0 }) {
                                guard connection == store.connectionID else { return }
                                withAnimation(.snappy) { store.folds[section.id] = !section.collapsed }
                            }
                        }
                    } else {
                        Section { rows(section.bots, lead: section.kind == .main) }
                    }
                }
            }
            .listStyle(.plain)
            .overlay {
                if store.bots.isEmpty && !store.refreshing && store.problem == nil {
                    EmptyDestination(title: "No bots yet", symbol: "person.2", description: L10n.tr("Tap + to create one. Bots from SwarmHub for Mac appear here too."))
                }
            }
            .searchable(text: $search, prompt: "Bots")
            .refreshable { await store.refresh(in: connection) }
            .navigationTitle("Bots")
            .toolbar {
                ToolbarItemGroup(placement: .topBarTrailing) {
                    MeetingRecorderToolbarButton(recorder: store.meetingRecorder) {
                        showsMeetingRecorder = true
                    }
                    Button {
                        showsVault = true
                    } label: {
                        Image(systemName: store.vaultRequests.isEmpty ? "lock.shield" : "lock.shield.fill")
                    }
                    .accessibilityLabel(store.vaultRequests.isEmpty ? "Vault" : "Vault, \(store.vaultRequests.count) pending")
                    .accessibilityIdentifier("botList.vault")
                    Menu("More", systemImage: "ellipsis.circle") {
                        Button("Vault", systemImage: "lock.shield") {
                            showsVault = true
                        }
                        Button("Meeting Recorder", systemImage: "waveform.circle") {
                            showsMeetingRecorder = true
                        }
                        Button("Mark All as Read", systemImage: "envelope.open") { Task { await store.markAllRead(in: connection) } }
                            .disabled(!store.listSnapshot.hasUnread)
                    }
                    Button {
                        newBot = store.newBotDraft()
                    } label: {
                        Image(systemName: "plus")
                    }
                    .disabled(connection != store.connectionID || store.api == nil)
                    .accessibilityLabel(L10n.tr("New bot"))
                    .accessibilityIdentifier("botList.newBot")
                }
            }
            .sheet(item: $newBot, onDismiss: openCreatedBot) { draft in
                MobileBotEditorSheet(draft: draft, connection: connection) { createdBotID = $0.id }
            }
            .sheet(isPresented: $showsMeetingRecorder) {
                MeetingRecorderSheet(connection: connection)
            }
            .sheet(isPresented: $showsVault) {
                MobileVaultSheet(connection: connection)
            }
            .onChange(of: path.isEmpty, initial: true) { _, isEmpty in
                PhoneAvatarActivity.shared.update(botsListAtRoot: isEmpty)
            }
            .onChange(of: store.bots) { _, bots in
                if let name = store.openAtLaunch, let bot = bots.first(where: { $0.name == name }) {
                    store.openAtLaunch = nil
                    path = [.bot(bot.id, connection: connection)]
                }
            }
            .onChange(of: store.pendingBotNavigation, initial: true) { _, botID in
                guard let botID else { return }
                store.pendingBotNavigation = nil
                guard store.bots.contains(where: { $0.id == botID }) else { return }
                path = [.bot(botID, connection: connection)]
            }
            .navigationDestination(for: BotRoute.self) { route in
                switch route {
                case .bot:
                    route.chat(in: store).id(route)
                case .helper(let session, let title, let epoch):
                    if epoch == store.connectionID {
                        HelperTranscriptView(session: session, title: title, connection: epoch)
                    }
                }
            }
        }
    }

    private func openCreatedBot() {
        guard let id = createdBotID else { return }
        createdBotID = nil
        guard connection == store.connectionID, store.bots.contains(where: { $0.id == id }) else { return }
        path = [.bot(id, connection: connection)]
    }

    @ViewBuilder private func rows(_ bots: [Bot], lead: Bool = false) -> some View {
        let snapshot = store.listSnapshot
        ForEach(bots) { bot in
            let row = snapshot.rowsByBot[bot.id]
            let failed = row?.failedSend ?? store.hasConfirmedSendFailure(for: bot, in: connection)
            NavigationLink(value: BotRoute.bot(bot.id, connection: connection)) {
                if let row {
                    BotRow(row: row, lead: lead).equatable()
                } else {
                    BotRow(bot: bot, main: bot.main || bot.id == store.mainBot, mission: store.missions[bot.id],
                           avatar: store.avatar(of: bot), activity: store.activity(of: bot),
                           browserBot: BotListModel.isBrowserBot(bot, holder: store.browserBot), failedSend: failed)
                        .equatable()
                }
            }
            .accessibilityValue(failed ? MessageDelivery.failureLabel : "")
            .swipeActions(edge: .trailing) {
                if bot.unread > 0 {
                    Button("Mark as Read", systemImage: "envelope.open") { Task { await store.markRead(bot, in: connection) } }.tint(.blue)
                }
            }
            let avatar = row?.avatar ?? store.avatar(of: bot)
            ForEach(snapshot.helperRowsByBot[bot.id] ?? []) { helper in
                if let session = helper.transcript {
                    NavigationLink(value: BotRoute.helper(session, title: helper.name, connection: connection)) {
                        HelperRowView(helper: helper, botID: bot.id, avatar: avatar).equatable()
                    }
                } else {
                    HelperRowView(helper: helper, botID: bot.id, avatar: avatar).equatable()
                }
            }
            ForEach(snapshot.commandsByBot[bot.id] ?? []) { CommandRowView(command: $0) }
        }
    }
}

/// A section's name, the way the Mac's sidebar shows it, and a tap to fold or open it on this phone.
struct SectionHeader: View {
    let title: String
    let count: Int
    let collapsed: Bool
    let unread: Bool
    let toggle: () -> Void

    var body: some View {
        Button(action: toggle) {
            HStack(spacing: 6) {
                Image(systemName: "chevron.right").font(.caption2.weight(.semibold))
                    .rotationEffect(.degrees(collapsed ? 0 : 90))
                Text(title).font(.footnote.weight(.semibold))
                if collapsed {
                    Text("\(count)").font(.caption2).foregroundStyle(.secondary)
                    if unread { Circle().fill(.tint).frame(width: 6, height: 6).accessibilityLabel("Unread") }
                }
                Spacer()
            }
            .foregroundStyle(.secondary)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(title), \(collapsed ? "folded" : "open")")
        .accessibilityHint(collapsed ? "Shows its bots" : "Hides its bots")
    }
}

/// Shows a calm "Taking longer than usual…" notice while a refresh is still in flight with zero failures,
/// and "Can't reach … · Check that Tailscale is on." only after repeated or persistent failures.
struct ConnectionBanner: View {
    @Environment(MobileStore.self) private var store

    var body: some View {
        if store.health.failuresInARow > 0 || store.health.pending {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                switch store.health.banner(at: context.date) {
                case .slow(let updated):
                    VStack(alignment: .leading, spacing: 2) {
                        Label("Taking longer than usual to refresh…", systemImage: "clock").font(.footnote.weight(.semibold))
                        if let updated {
                            Text(ConnectionHealth.updatedText(updated))
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    .foregroundStyle(.secondary)
                    .accessibilityElement(children: .combine)
                case .unreachable(let updated):
                    VStack(alignment: .leading, spacing: 2) {
                        Label("Can't reach \(store.serverName)", systemImage: "wifi.exclamationmark").font(.footnote.weight(.semibold))
                        Text([updated.map { ConnectionHealth.updatedText($0) }, "Check that Tailscale is on."].compactMap { $0 }.joined(separator: " · "))
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    .foregroundStyle(.orange)
                    .accessibilityElement(children: .combine)
                case nil:
                    EmptyView()
                }
            }
        }
    }
}

struct BotRow: View, Equatable {
    let bot: Bot
    let main: Bool
    let mission: Mission?
    let avatar: BotListModel.Avatar
    let activity: BotActivity
    /// It holds the server's Browser Box: a globe on its avatar, as on the Mac.
    var browserBot = false
    var failedSend = false
    let preview: String?
    let timeText: String?
    let place: ListPlace
    var pinned = false
    var stuckSince: Date?
    /// The main bot over the list, larger than the others.
    var lead = false

    static let size: CGFloat = 40, leadSize: CGFloat = 52
    private var size: CGFloat { lead ? Self.leadSize : Self.size }
    /// Why it needs the person when its agent does not wait itself: a question card, or a message that was not sent.
    var needLabel: String? {
        guard place == .needsYou, activity != .waiting else { return nil }
        return failedSend ? L10n.tr(MessageDelivery.failureLabel) : BotActivity.waiting.label
    }

    init(row: BotListModel.Row, lead: Bool = false) {
        self.bot = row.bot
        self.main = row.main
        self.mission = row.mission
        self.avatar = row.avatar
        self.activity = row.activity
        self.browserBot = row.browserBot
        self.failedSend = row.failedSend
        self.preview = row.preview
        self.timeText = row.timeText
        self.place = row.place
        self.pinned = row.pinned
        self.stuckSince = row.stuckSince
        self.lead = lead
    }

    init(bot: Bot, main: Bool, mission: Mission?, avatar: BotListModel.Avatar, activity: BotActivity,
         browserBot: Bool = false, failedSend: Bool = false) {
        self.bot = bot
        self.main = main
        self.mission = mission
        self.avatar = avatar
        self.activity = activity
        self.browserBot = browserBot
        self.failedSend = failedSend
        self.preview = BotListModel.preview(bot.last)
        self.timeText = bot.last.map { BotListModel.listTime($0.atMs) }
        self.place = .of(need: activity == .waiting || failedSend, works: activity == .working, unread: bot.unread > 0, sleeping: bot.sleeping)
        self.stuckSince = bot.blockedWindow?.stuckSince(now: .now)
    }

    var body: some View {
        HStack(spacing: 12) {
            BotMark(botID: bot.id, avatar: avatar, size: size, working: activity != .idle)
                .overlay(alignment: .bottomLeading) {
                    if browserBot { BrowserBotBadge(avatarSize: size).offset(x: -1, y: 1) }
                }
                .overlay(alignment: .bottomTrailing) {
                    if failedSend {
                        Image(systemName: "exclamationmark")
                            .font(.system(size: 9, weight: .bold)).foregroundStyle(.white)
                            .frame(width: 15, height: 15)
                            .background(.red, in: Circle())
                            .offset(x: 1, y: 1)
                            .accessibilityHidden(true)
                    }
                }
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(bot.name).font(.headline).lineLimit(1)
                    if main { Image(systemName: "star.fill").font(.caption2).foregroundStyle(.yellow).accessibilityLabel("Main bot") }
                    if let mission, mission.state != "stopped" {
                        Image(systemName: "flag.fill").font(.caption2).foregroundStyle(.secondary).accessibilityLabel("Mission: \(mission.objective)")
                    }
                    if pinned {
                        Image(systemName: "pin.fill").font(.caption2).foregroundStyle(.tertiary).accessibilityLabel(L10n.tr("Pinned"))
                    }
                    if let stuckSince { StuckWindowMark(name: bot.name, since: stuckSince) }
                    Spacer(minLength: 4)
                    if let timeText {
                        Text(timeText).font(.caption)
                            .foregroundStyle(bot.unread > 0 ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
                    }
                }
                HStack(spacing: 6) {
                    if let needLabel {
                        ActivityLabel(activity: .waiting, label: needLabel)
                    } else if let label = activity.label {
                        ActivityLabel(activity: activity, label: label)
                    }
                    if let preview {
                        Text(preview).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                    } else if activity == .idle, !bot.model.isEmpty, bot.model != "@provider-default" {
                        Text(bot.model).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    if bot.unread > 0 {
                        Text("\(bot.unread)").font(.caption.bold()).foregroundStyle(.white)
                            .padding(.horizontal, 7).padding(.vertical, 2).background(.tint, in: Capsule())
                            .accessibilityLabel("\(bot.unread) unread")
                    }
                }
            }
        }
        .padding(.vertical, 2)
    }

    static func colour(for id: String) -> String {
        ["blue", "orange", "green", "purple"][id.unicodeScalars.reduce(0) { $0 + Int($1.value) } % 4]
    }
}

/// A bot that has stood at a window in its terminal for an hour or longer (the Mac's `StuckWindowMark`). The phone has no
/// terminal to open, so the mark only says so.
struct StuckWindowMark: View {
    let name: String
    let since: Date

    static func label(_ name: String, since: Date, now: Date, locale: String? = nil) -> String {
        let format = DateComponentsFormatter()
        format.allowedUnits = [.day, .hour]; format.unitsStyle = .full; format.maximumUnitCount = 1
        var calendar = Calendar.current
        if let locale { calendar.locale = Locale(identifier: locale) }
        format.calendar = calendar
        let waited = format.string(from: max(3600, now.timeIntervalSince(since))) ?? ElapsedText.short(now.timeIntervalSince(since))
        return L10n.tr("%@ has been waiting at a window in its terminal for %@.", name, waited, locale: locale)
    }

    var body: some View {
        Image(systemName: "hand.raised.fill").font(.caption2).foregroundStyle(.orange)
            .accessibilityLabel(Self.label(name, since: since, now: .now))
            .accessibilityIdentifier("botList.stuckWindow")
    }
}

/// Working (green) or waiting for you (orange), always with its word.
struct ActivityLabel: View {
    let activity: BotActivity
    let label: String

    var body: some View {
        let tint = activity == .working ? Color.green : Color.orange
        HStack(spacing: 4) {
            Circle().fill(tint).frame(width: 7, height: 7)
            Text(label).font(.caption.weight(.medium)).foregroundStyle(tint)
        }
        .fixedSize()
        .accessibilityElement(children: .combine)
    }
}

/// A helper under its bot: indented, with the bot's small face, the helper's state round it, and its model.
struct HelperRowView: View, Equatable {
    let helper: HelperRow
    let botID: String
    let avatar: BotListModel.Avatar

    var body: some View {
        HStack(spacing: 8) {
            HelperBotMark(botID: botID, avatar: avatar, mark: helper.mark).frame(width: 18)
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 6) {
                    Text(helper.name).font(.subheadline).lineLimit(1)
                    Spacer(minLength: 4)
                    HelperTime(helper: helper)
                }
                Text([helper.state, helper.model].filter { !$0.isEmpty }.joined(separator: " · "))
                    .font(.caption).foregroundStyle(helper.working ? AnyShapeStyle(.green) : AnyShapeStyle(.secondary)).lineLimit(1)
            }
        }
        .padding(.leading, 52 + CGFloat(helper.depth) * 14)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Helper \(helper.name), \(helper.state)\(helper.model.isEmpty ? "" : ", \(helper.model)")")
    }
}

/// How long a helper has worked, ticking, or how long it took.
struct HelperTime: View {
    let helper: HelperRow

    var body: some View {
        if helper.working, helper.timeText(now: .now) != nil {
            TimelineView(.periodic(from: .now, by: 1)) { context in label(helper.timeText(now: context.date) ?? "") }
        } else if let took = helper.timeText(now: .now) {
            label(took)
        }
    }

    private func label(_ text: String) -> some View {
        Text(verbatim: text).font(.caption2.monospacedDigit()).foregroundStyle(.secondary).lineLimit(1).fixedSize()
    }
}

/// A shell command that the bot left running (the Mac's `SidebarCommandRow`): a dot where a helper has its face, what
/// the command does in up to two lines, and how long it has run. The dot and the time stand on the first line.
struct CommandRowView: View {
    let command: Agent.BackgroundCommand

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: "circle.dotted").font(.caption.weight(.semibold)).foregroundStyle(.tint).frame(width: 18)
            Text(verbatim: command.label).font(.caption)
                .foregroundStyle(.secondary).lineLimit(2).multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
            if let started = command.startedMs {
                Text(Date(timeIntervalSince1970: Double(started) / 1000), style: .relative)
                    .font(.caption2.monospacedDigit()).foregroundStyle(.secondary).lineLimit(1).fixedSize()
            }
        }
        .padding(.leading, 52)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Runs in the background: \(command.label)")
        .accessibilityHint(Text(verbatim: command.command))
    }
}

extension HelperMark {
    /// The phone's own colours for the same words (`ActivityLabel`).
    var colour: Color {
        switch self {
        case .working, .answered: .green
        case .needsYou: .orange
        case .failed: .red
        case .ended, .idle: .secondary
        }
    }
}

/// The Mac's `HelperBotAvatar`: the bot's face, small and still, with the helper's ring or badge.
struct HelperBotMark: View {
    let botID: String
    let avatar: BotListModel.Avatar
    let mark: HelperMark
    var size: CGFloat = 16
    @ObservedObject private var activity = PhoneAvatarActivity.shared
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        BotMark(botID: botID, avatar: avatar, size: size, motion: .still, pose: mark.pose)
            .modifier(HelperMarkFrame(mark: mark, size: size, colour: mark.colour,
                                      turn: HelperMark.turn(preference: .byContext, reduceMotion: reduceMotion || activity.lowPower, canMove: activity.active)))
    }
}

/// The bot's avatar exactly as the Mac sidebar draws it (`BotAvatar` there): its mark through the shared
/// `AvatarMarkView`, looking towards the row, breathing and blinking while the list is on screen, working while the bot
/// works and celebrating briefly when it finishes; a classic avatar as the Mac's picture or face, never moving.
/// The motion rules are the Mac's (`AvatarMotion.mode`): Reduce Motion, Low Power Mode and a backgrounded app draw the
/// still pose, which needs no clock. Live marks share the kit's one display link, which runs only while a live mark
/// is on screen; a row that scrolls away leaves it.
struct BotMark: View {
    let botID: String
    let avatar: BotListModel.Avatar
    var size: CGFloat = 40
    /// Answering, waiting at a question or approval, or running code: what the Mac counts as working in its sidebar.
    var working = false
    var motion: AvatarMotionContext = .list
    var pose: AvatarPose = .resting
    @ObservedObject private var activity = PhoneAvatarActivity.shared
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var celebrating = false

    private var still: Bool { reduceMotion || activity.lowPower }

    var body: some View {
        let mode = AvatarMotion.mode(look: avatar.look, context: motion, isWorking: working, isHovered: false, reduceMotion: still,
                                     preference: .byContext, isCelebrating: celebrating, canIdle: activity.active)
        Group {
            switch avatar.look {
            case .mark(let shape, let colour):
                AvatarMarkView(shape: shape, colour: colour, size: size, mode: mode, seed: avatar.seed, facing: .sidebar, context: motion,
                               pose: pose, hops: mode == .celebrating ? 1 : 0)
            case .classic(let name):
                PhoneClassicAvatar(name: name)
                    .modifier(ClassicAvatarFrame(size: size, accent: AvatarLook.accent(avatar.accent),
                                                 raised: Color(.secondarySystemBackground), separator: Color(.separator)))
            }
        }
        .frame(width: size, height: size)
        .overlay(alignment: .bottomTrailing) {
            if still && working { Circle().fill(.green).frame(width: 7, height: 7).offset(x: 1, y: 1) }
        }
        .accessibilityHidden(true)
        .onChange(of: working) { was, now in
            // A finished turn, as the Mac reacts to a reply: once per cooldown, for the Mac's duration.
            if was && !now && activity.completed(botID) { celebrating = true }
        }
        .task(id: celebrating) {
            guard celebrating else { return }
            try? await Task.sleep(for: .seconds(AvatarCompletions.duration))
            celebrating = false
        }
    }
}

/// A classic avatar's picture: a flat face drawn in code, or one of the Mac's bundled pictures (`Resources/Avatars`).
struct PhoneClassicAvatar: View {
    let name: BotAvatarName

    var body: some View {
        if name.isFlatFace {
            FlatBotFace(name: name)
        } else if let image = Self.image(name.rawValue) {
            Image(uiImage: image).resizable()
        } else {
            FlatBotFace(name: .faceCoral)
        }
    }

    @MainActor private static var cache: [String: UIImage] = [:]
    @MainActor static func image(_ name: String) -> UIImage? {
        if let cached = cache[name] { return cached }
        let url = Bundle.main.url(forResource: name, withExtension: "png")
            ?? Bundle.main.url(forResource: name, withExtension: "png", subdirectory: "Avatars")
        guard let url, let image = UIImage(contentsOfFile: url.path) else { return nil }
        cache[name] = image
        return image
    }
}

/// Whether the phone's marks may move: the app is in front, on the Bots tab, at the list root (not hidden behind
/// a pushed chat or helper transcript), and not in Low Power Mode. Also the completion cooldown, shared by every row.
@MainActor final class PhoneAvatarActivity: ObservableObject {
    static let shared = PhoneAvatarActivity()
    @Published private(set) var active = true
    @Published private(set) var lowPower = ProcessInfo.processInfo.isLowPowerModeEnabled
    private(set) var sceneActive = true
    private(set) var botsTabSelected = true
    private(set) var botsListAtRoot = true
    private var completions = AvatarCompletions()
    private var observer: NSObjectProtocol?

    init(observePowerState: Bool = true) {
        if observePowerState {
            observer = NotificationCenter.default.addObserver(forName: .NSProcessInfoPowerStateDidChange, object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    let next = ProcessInfo.processInfo.isLowPowerModeEnabled
                    if self.lowPower != next { self.lowPower = next }
                }
            }
        }
    }

    func update(sceneActive: Bool? = nil, botsTabSelected: Bool? = nil, botsListAtRoot: Bool? = nil) {
        if let sceneActive { self.sceneActive = sceneActive }
        if let botsTabSelected { self.botsTabSelected = botsTabSelected }
        if let botsListAtRoot { self.botsListAtRoot = botsListAtRoot }
        let next = self.sceneActive && self.botsTabSelected && self.botsListAtRoot
        if active != next { active = next }
    }

    func completed(_ botID: String, now: Date = .now) -> Bool { completions.completed(botID.lowercased(), now: now) }
}

/// What a helper was asked and answered, with live steer / follow-up and stop controls.
struct HelperTranscriptView: View {
    @Environment(MobileStore.self) private var store
    let session: SessionRef
    let title: String
    let connection: UUID
    @State private var lines: [ChatLine] = []
    @State private var problem: String?
    @State private var loaded = false
    @State private var reloadRevision = 0

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    if let problem {
                        Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                    }
                    if loaded && lines.isEmpty && problem == nil {
                        EmptyDestination(title: "Nothing saved yet", symbol: "terminal", description: "The helper's task and answer appear here once the workspace has them.")
                    }
                    ForEach(ChatTimeline.entries(lines)) { entry in
                        if let day = entry.dayTitle {
                            DayLine(title: day).equatable()
                        } else if let line = entry.line {
                            LineView(line: line, time: entry.time, choiceState: .closed(reason: "Read-only")) { _, _ in false }.equatable()
                        }
                    }
                }
                .padding(.horizontal, 14).padding(.vertical, 10)
            }
            MobileHelperControlBar(session: session, title: title, connection: connection) {
                reloadRevision += 1
            }
        }
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
        .task(id: "\(session.core)/\(session.address)/\(session.createdMs)#\(reloadRevision)") {
            while !Task.isCancelled {
                do { lines = try await store.helperTranscript(session, in: connection); problem = nil } catch { problem = error.localizedDescription }
                loaded = true
                try? await Task.sleep(for: .seconds(5))
            }
        }
    }
}

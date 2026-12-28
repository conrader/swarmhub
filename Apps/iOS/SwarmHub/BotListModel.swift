import Foundation
import SwarmHubCore

/// The Mac's sidebar arrangement as the workspace keeps it (`GET /api/app/layout`): pins, sections, folds and each
/// bot's look, keyed by the server's bot ids. The phone reads it and never writes it.
struct PhoneLayout: Decodable, Sendable, Equatable {
    struct Section: Decodable, Sendable, Equatable {
        let id: String
        let name: String
        var collapsed = false
        var bots: [String] = []
        enum CodingKeys: String, CodingKey { case id, name, collapsed, bots }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(String.self, forKey: .id)
            name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
            collapsed = try c.decodeIfPresent(Bool.self, forKey: .collapsed) ?? false
            bots = try c.decodeIfPresent([String].self, forKey: .bots) ?? []
        }
    }
    typealias Mark = AvatarMark
    /// A bot's look as the Mac stores it (`ServerSidebarLayout.Look`): classic avatar, mark words, accent colour, and
    /// for a Grok import the id its look derives from.
    struct Look: Decodable, Sendable, Equatable {
        var avatarName: String?
        var avatarMark: Mark?
        var colour: String?
        var avatarSeed: String?
        enum CodingKeys: String, CodingKey { case avatarName = "avatar_name", avatarMark = "avatar_mark", colour, avatarSeed = "avatar_seed" }
        init(avatarName: String?, avatarMark: Mark?, colour: String?, avatarSeed: String? = nil) {
            self.avatarName = avatarName; self.avatarMark = avatarMark; self.colour = colour; self.avatarSeed = avatarSeed
        }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            avatarName = try? c.decodeIfPresent(String.self, forKey: .avatarName)
            avatarMark = try? c.decodeIfPresent(Mark.self, forKey: .avatarMark)
            colour = try? c.decodeIfPresent(String.self, forKey: .colour)
            avatarSeed = try? c.decodeIfPresent(String.self, forKey: .avatarSeed)
        }
    }

    var pinned: [String] = []
    var sections: [Section] = []
    var unsectionedCollapsed = false
    var bots: [String: Look] = [:]

    enum CodingKeys: String, CodingKey { case pinned, sections, unsectionedCollapsed = "unsectioned_collapsed", bots }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        pinned = (try? c.decodeIfPresent([String].self, forKey: .pinned)) ?? []
        sections = (try? c.decodeIfPresent([Section].self, forKey: .sections)) ?? []
        unsectionedCollapsed = (try? c.decodeIfPresent(Bool.self, forKey: .unsectionedCollapsed)) ?? false
        bots = (try? c.decodeIfPresent([String: Look].self, forKey: .bots)) ?? [:]
    }

    /// A plain decoder: bot ids are dictionary keys and must not go through a key strategy.
    static func decode(_ data: Data) throws -> PhoneLayout { try JSONDecoder().decode(PhoneLayout.self, from: data) }

    /// `{"revision": n, "layout": {...} | null}`.
    static func decodeAnswer(_ data: Data) throws -> PhoneLayout? {
        struct Answer: Decodable { let layout: PhoneLayout? }
        do { return try JSONDecoder().decode(Answer.self, from: data).layout } catch { throw WorkspaceAPI.Failure.undecodable }
    }
}

/// `GET /api/agents/{address}/{created_ms}/helpers`, as much as the list shows.
struct HelperList: Decodable, Sendable, Equatable {
    struct Ref: Decodable, Sendable, Equatable { let address: String; let createdMs: Int64 }
    struct Helper: Decodable, Sendable, Equatable {
        struct Status: Decodable, Sendable, Equatable { let state: String }
        struct Reply: Decodable, Sendable, Equatable { let id: Int; var atMs: Int64? = nil }
        let address: String
        let createdMs: Int64
        let name: String
        var model: String? = nil
        var modelLabel: String? = nil
        let state: String
        var status: Status? = nil
        var answered: Bool? = nil
        var openTask: Bool? = nil
        var reply: Reply? = nil

        var isLive: Bool { state == "live" }
        /// The Mac's `Helper.hasOpenTask`: the helper works on its task. One that is blocked, failed or done does not.
        var hasOpenTask: Bool { isLive && answered != true && (openTask ?? !["blocked", "error", "done"].contains(status?.state ?? "")) }
        var isWorking: Bool { isLive && status?.state == "working" }
        var showingAnswer: Bool { answered == true && !(isLive && ["working", "blocked", "error"].contains(status?.state ?? "")) }
        /// The Mac's `Helper.statusLine`.
        var statusLine: String {
            if showingAnswer { return "Answered" }
            switch state {
            case "live":
                switch status?.state {
                case "working": return "Working"
                case "blocked": return "Waiting for an answer"
                case "error": return "Reported an error"
                case "done": return "Finishing"
                default: return "Starting"
                }
            case "finished": return "Stopped without an answer"
            case "gone": return "Session ended"
            default: return "Gone"
            }
        }
    }
    /// A session a helper started in its own program (Codex, Claude, OpenCode, Gemini).
    struct Thread: Decodable, Sendable, Equatable {
        let id: String
        let parent: String
        let name: String
        var model: String? = nil
        let createdMs: Int64
        var completedMs: Int64? = nil
        let state: String
        var taskName: String? = nil
    }
    let core: String
    let parent: Ref
    var helpers: [Helper] = []
    var lastResult: Helper? = nil
    var recentSessions: [Helper]? = nil
    var codexThreads: [Thread]? = nil
    var claudeThreads: [Thread]? = nil
    var opencodeThreads: [Thread]? = nil
    var geminiThreads: [Thread]? = nil

    var threads: [Thread] { [codexThreads, claudeThreads, opencodeThreads, geminiThreads].compactMap { $0 }.flatMap { $0 } }
    /// The Mac's `sidebarSessions`: running helpers, the last answer, recent sessions, each once.
    var sessions: [Helper] {
        var seen = Set<String>()
        return (helpers + [lastResult].compactMap { $0 } + (recentSessions ?? [])).filter { seen.insert("\($0.address)/\($0.createdMs)").inserted }
    }
}

/// One row of the list: a bot, or a helper under it.
struct HelperRow: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let state: String
    let model: String
    let mark: HelperMark
    let depth: Int
    /// Where its conversation is kept, for the phone's read-only view; nil for a program's own session.
    let transcript: SessionRef?

    var working: Bool { mark == .working }
}

enum BotActivity: Equatable, Sendable {
    case working, waiting, idle

    var label: String? {
        switch self {
        case .working: "Working"
        case .waiting: "Waiting for you"
        case .idle: nil
        }
    }
}

struct BotListSection: Identifiable, Equatable, Sendable {
    enum Kind: Equatable, Sendable { case pinned, section, rest, sleeping }
    let id: String
    /// nil: one list with no headers, as the Mac shows while nothing is arranged.
    let title: String?
    let kind: Kind
    let collapsed: Bool
    let bots: [Bot]
}

/// The rules of the phone's bot list, free of the views so they can be tested.
enum BotListModel {
    /// Local newest conversation activity for a bot (e.g., pending outbox send, held burst, or newly loaded
    /// transcript line) so the list bumps the bot immediately before the next `/api/bots` poll finishes.
    struct LocalActivity: Equatable, Sendable {
        let atMs: Int64
        var preview: String? = nil
    }

    /// The Mac's `SidebarLayout.make`: Pinned in pin order, then the sections in order, then the rest; inside each,
    /// newest conversation first. `folds` are the person's own folds on this phone, by section id ("unsectioned").
    /// The bots in `asleep` leave all of them and stand together at the end, as on the Mac; with none there is no such section.
    static func sections(_ bots: [Bot], layout: PhoneLayout?, folds: [String: Bool],
                         localLatestAtMs: [String: Int64] = [:], asleep: Set<String> = []) -> [BotListSection] {
        let all = newestFirst(bots, localLatestAtMs: localLatestAtMs)
        let sleepers = all.filter { asleep.contains($0.id) }
        guard !sleepers.isEmpty else { return arranged(all, layout: layout, folds: folds) }
        let awake = all.filter { !asleep.contains($0.id) }
        return (awake.isEmpty ? [] : arranged(awake, layout: layout, folds: folds))
            + [BotListSection(id: "sleeping", title: "Sleeping", kind: .sleeping, collapsed: folds["sleeping"] ?? false, bots: sleepers)]
    }

    /// A sleeping bot with nothing to look at. One that works, waits or has news stays where that is seen, and so does the
    /// main bot.
    static func isAsleep(_ bot: Bot, main: Bool, activity: BotActivity) -> Bool {
        bot.sleeping && !main && bot.unread == 0 && activity == .idle
    }

    private static func arranged(_ recent: [Bot], layout: PhoneLayout?, folds: [String: Bool]) -> [BotListSection] {
        guard let layout, !(layout.pinned.isEmpty && layout.sections.isEmpty) else {
            return [BotListSection(id: "all", title: nil, kind: .rest, collapsed: false, bots: recent)]
        }
        let byID = Dictionary(recent.map { ($0.id.lowercased(), $0) }, uniquingKeysWith: { first, _ in first })
        var pinnedIDs = Set<String>()
        let pinned = layout.pinned.compactMap { id -> Bot? in
            guard let bot = byID[id.lowercased()], pinnedIDs.insert(bot.id).inserted else { return nil }
            return bot
        }
        var home: [String: Int] = [:]
        for (index, section) in layout.sections.enumerated() {
            for id in section.bots where home[id.lowercased()] == nil { home[id.lowercased()] = index }
        }
        var members = Array(repeating: [Bot](), count: layout.sections.count)
        var loose: [Bot] = []
        for bot in recent where !pinnedIDs.contains(bot.id) {
            if let index = home[bot.id.lowercased()] { members[index].append(bot) } else { loose.append(bot) }
        }
        var result: [BotListSection] = []
        if !pinned.isEmpty { result.append(.init(id: "pinned", title: "Pinned", kind: .pinned, collapsed: false, bots: pinned)) }
        for (index, section) in layout.sections.enumerated() where !members[index].isEmpty {
            result.append(.init(id: section.id, title: section.name, kind: .section, collapsed: folds[section.id] ?? section.collapsed, bots: members[index]))
        }
        if !loose.isEmpty {
            let headed = !layout.sections.isEmpty
            result.append(.init(id: "unsectioned", title: headed ? "Unsectioned" : nil, kind: .rest,
                                collapsed: headed && (folds["unsectioned"] ?? layout.unsectionedCollapsed), bots: loose))
        }
        return result
    }

    /// Newest conversation first; bots with none keep the order they came in (main bot, unread, name).
    static func newestFirst(_ bots: [Bot], localLatestAtMs: [String: Int64] = [:]) -> [Bot] {
        MobileStore.ordered(bots, main: bots.first(where: \.main)?.id).enumerated()
            .sorted { a, b in
                let x = max(a.element.last?.atMs ?? 0, localLatestAtMs[a.element.id] ?? 0)
                let y = max(b.element.last?.atMs ?? 0, localLatestAtMs[b.element.id] ?? 0)
                return x == y ? a.offset < b.offset : x > y
            }
            .map(\.element)
    }

    /// Derives the newest visible local message or active outgoing send for a bot, ignoring drafts and failed sends.
    @MainActor
    static func localActivity(chat: MobileStore.Chat?, heldBurst: MobileStore.HeldBurst?) -> LocalActivity? {
        var best: LocalActivity?
        if let chat {
            if let line = chat.lines.last(where: { line in
                guard line.delivery?.isFailure != true else { return false }
                return preview(line) != nil || !line.attachments.isEmpty || !line.attachmentNames.isEmpty
            }) {
                let text = preview(line) ?? (line.role == .person ? "You: Attachment" : "Attachment")
                best = LocalActivity(atMs: line.atMs, preview: text)
            }
            for item in chat.outbox where !item.delivery.isFailure {
                let text = personPreview(item.text, hasAttachments: !item.attachments.isEmpty)
                guard text != nil || !item.attachments.isEmpty else { continue }
                if best == nil || item.atMs > best!.atMs {
                    best = LocalActivity(atMs: item.atMs, preview: text)
                }
            }
        }
        if let burst = heldBurst {
            let merged = burst.mergedText
            let text = personPreview(merged, hasAttachments: !burst.attachments.isEmpty)
            if text != nil || !burst.attachments.isEmpty {
                let burstAtMs = Int64(burst.createdAt.timeIntervalSince1970 * 1000)
                if best == nil || burstAtMs > best!.atMs {
                    best = LocalActivity(atMs: burstAtMs, preview: text)
                }
            }
        }
        return best
    }

    private static func personPreview(_ raw: String, hasAttachments: Bool) -> String? {
        let body = Transcript.splitAnswerQuote(raw)?.body ?? raw
        let compact = body.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        if !compact.isEmpty { return "You: " + compact }
        return hasAttachments ? "You: Attachment" : nil
    }

    // MARK: State

    /// Pre-indexed live agents and active codejob owners from a workspace snapshot: O(B + A) across the list
    /// instead of scanning every agent for every bot.
    struct AgentIndex: Sendable {
        private let byName: [String: Agent]
        private let bySuffix: [String: Agent]
        private let workingCodejobOwners: Set<String>

        init(workspace: Workspace?) {
            guard let workspace else {
                byName = [:]
                bySuffix = [:]
                workingCodejobOwners = []
                return
            }
            var names: [String: Agent] = [:]
            var suffixes: [String: Agent] = [:]
            for agent in workspace.agents where agent.state == "live" && agent.parent == nil {
                if names[agent.name] == nil { names[agent.name] = agent }
                if let sfx = MobileStore.suffix(agent.name), suffixes[sfx] == nil { suffixes[sfx] = agent }
            }
            byName = names
            bySuffix = suffixes
            var owners = Set<String>()
            for job in workspace.codejobs where job.isWorking {
                owners.insert(job.owner.lowercased())
            }
            workingCodejobOwners = owners
        }

        func liveAgent(of bot: Bot) -> Agent? {
            if let exact = byName[bot.agentName] { return exact }
            if let sfx = MobileStore.suffix(bot.agentName) { return bySuffix[sfx] }
            return nil
        }

        func hasWorkingCodejob(for botID: String) -> Bool {
            workingCodejobOwners.contains(botID.lowercased())
        }
    }

    /// Precomputed display data for one bot row, so `BotRow.body` never recomputes previews, dates, or activity.
    struct Row: Identifiable, Equatable, Sendable {
        let bot: Bot
        let main: Bool
        let mission: Mission?
        let avatar: Avatar
        let activity: BotActivity
        let browserBot: Bool
        let failedSend: Bool
        let preview: String?
        let timeText: String?

        var id: String { bot.id }
    }

    /// Precomputed bot list snapshot derived once per store update.
    struct Snapshot: Equatable, Sendable {
        var sections: [BotListSection] = []
        var rowsByBot: [String: Row] = [:]
        var activitiesByBot: [String: BotActivity] = [:]
        var helperRowsByBot: [String: [HelperRow]] = [:]
        /// What each bot has running in the background, under its helpers. It changes nothing in `activitiesByBot`.
        var commandsByBot: [String: [Agent.BackgroundCommand]] = [:]
        var latestAtMsByBot: [String: Int64] = [:]
        var hasUnread: Bool = false
    }

    static func snapshot(bots: [Bot], mainBot: String?, browserBot: String?, missions: [String: Mission],
                         layout: PhoneLayout?, folds: [String: Bool], workspace: Workspace?,
                         helperLists: [String: HelperList], approvals: [Approvals.Pending],
                         vaultRequests: [VaultRequest] = [],
                         failedSendBots: Set<String>, localActivity: [String: LocalActivity] = [:],
                         avatarProvider: (Bot) -> Avatar,
                         now: Date = .now, calendar: Calendar = .current) -> Snapshot {
        let localLatestAtMs = localActivity.mapValues(\.atMs)
        let agentIndex = AgentIndex(workspace: workspace)
        let approvalAgents = Set(approvals.map(\.agent))
        let vaultRequestBots = Set(vaultRequests.map { $0.bot.lowercased() })

        var rowsByBot: [String: Row] = Dictionary(minimumCapacity: bots.count)
        var activitiesByBot: [String: BotActivity] = Dictionary(minimumCapacity: bots.count)
        var helperRowsByBot: [String: [HelperRow]] = [:]
        var commandsByBot: [String: [Agent.BackgroundCommand]] = [:]
        var latestAtMsByBot: [String: Int64] = [:]
        var hasUnread = false
        var asleep = Set<String>()

        for bot in bots {
            if bot.unread > 0 { hasUnread = true }
            let helperList = helperLists[bot.id]
            let activity = Self.activity(bot, agentIndex: agentIndex, helpers: helperList,
                                         approvalAgents: approvalAgents, vaultRequestBots: vaultRequestBots)
            activitiesByBot[bot.id] = activity
            if Self.isAsleep(bot, main: bot.main || bot.id == mainBot, activity: activity) { asleep.insert(bot.id) }
            if let helperList {
                let rows = Self.helperRows(helperList, now: now)
                if !rows.isEmpty { helperRowsByBot[bot.id] = rows }
            }
            if let commands = agentIndex.liveAgent(of: bot)?.backgroundCommands, !commands.isEmpty { commandsByBot[bot.id] = commands }
            let local = localActivity[bot.id]
            let serverAtMs = bot.last?.atMs ?? 0
            let useLocal = (local?.atMs ?? 0) > serverAtMs
            let effectiveAtMs = max(serverAtMs, local?.atMs ?? 0)
            if effectiveAtMs > 0 { latestAtMsByBot[bot.id] = effectiveAtMs }
            let preview = useLocal ? (local?.preview ?? Self.preview(bot.last)) : Self.preview(bot.last)
            let timeAtMs = useLocal ? local?.atMs : bot.last?.atMs
            rowsByBot[bot.id] = Row(
                bot: bot,
                main: bot.main || bot.id == mainBot,
                mission: missions[bot.id],
                avatar: avatarProvider(bot),
                activity: activity,
                browserBot: Self.isBrowserBot(bot, holder: browserBot),
                failedSend: failedSendBots.contains(bot.id),
                preview: preview,
                timeText: timeAtMs.map { Self.listTime($0, now: now, calendar: calendar) }
            )
        }

        return Snapshot(
            sections: Self.sections(bots, layout: layout, folds: folds, localLatestAtMs: localLatestAtMs, asleep: asleep),
            rowsByBot: rowsByBot,
            activitiesByBot: activitiesByBot,
            helperRowsByBot: helperRowsByBot,
            commandsByBot: commandsByBot,
            latestAtMsByBot: latestAtMsByBot,
            hasUnread: hasUnread
        )
    }

    /// From the same signals the Mac reads (`isWorking`, `hasActiveCodingAgent`): the agent's status on the server
    /// (working, or starting; blocked is waiting at a question), a tool action waiting for approval, helpers that are
    /// at work on their task, and the bot's code jobs that are working.
    static func activity(_ bot: Bot, workspace: Workspace?, helpers: HelperList?, approvals: [Approvals.Pending],
                         vaultRequests: [VaultRequest] = []) -> BotActivity {
        activity(bot, agentIndex: AgentIndex(workspace: workspace), helpers: helpers,
                 approvalAgents: Set(approvals.map(\.agent)),
                 vaultRequestBots: Set(vaultRequests.map { $0.bot.lowercased() }))
    }

    static func activity(_ bot: Bot, agentIndex: AgentIndex, helpers: HelperList?, approvalAgents: Set<String>,
                         vaultRequestBots: Set<String> = []) -> BotActivity {
        let agent = agentIndex.liveAgent(of: bot)
        if agent?.status?.state == "blocked" { return .waiting }
        if let agent, approvalAgents.contains(agent.name) { return .waiting }
        if vaultRequestBots.contains(bot.name.lowercased()) || vaultRequestBots.contains(bot.agentName.lowercased()) {
            return .waiting
        }
        if agent?.isInTurn == true || agent?.ready == false { return .working }
        if let helpers, helpers.helpers.contains(where: \.hasOpenTask)
            || helpers.threads.contains(where: { $0.state == "working" }) { return .working }
        if agentIndex.hasWorkingCodejob(for: bot.id) { return .working }
        return .idle
    }

    /// Running helpers and those that finished within `hideAfter` (the Mac sidebar's default five minutes), its
    /// programs' own sessions first, nested under their parent. O(T) via indexed children and memoized visibility.
    static func helperRows(_ list: HelperList, now: Date, hideAfter: TimeInterval = 300) -> [HelperRow] {
        let nowMs = now.timeIntervalSince1970 * 1000
        let hideWindowMs = hideAfter * 1000
        func shown(finished: Bool, at ms: Int64?) -> Bool {
            guard finished else { return true }
            guard let ms, ms > 0 else { return false }
            return nowMs < Double(ms) + hideWindowMs
        }
        var rows: [HelperRow] = []
        let threads = list.threads
        let ids = Set(threads.map(\.id))
        var childrenByParent: [String: [HelperList.Thread]] = [:]
        for thread in threads {
            childrenByParent[thread.parent, default: []].append(thread)
        }
        var visibilityCache: [String: Bool] = Dictionary(minimumCapacity: threads.count)
        var visiting = Set<String>()
        func visible(_ thread: HelperList.Thread) -> Bool {
            if let cached = visibilityCache[thread.id] { return cached }
            guard visiting.insert(thread.id).inserted else { return false }
            defer { visiting.remove(thread.id) }
            let finished = thread.state == "answered" || thread.state == "stopped" || thread.state == "finished"
            let selfShown = shown(finished: finished, at: thread.completedMs ?? thread.createdMs)
            let result = selfShown || (childrenByParent[thread.id] ?? []).contains(where: visible)
            visibilityCache[thread.id] = result
            return result
        }
        var emitted = Set<String>()
        func add(_ thread: HelperList.Thread, depth: Int) {
            guard emitted.insert(thread.id).inserted else { return }
            let children = childrenByParent[thread.id] ?? []
            if visible(thread) {
                rows.append(HelperRow(id: "thread/\(thread.id)", name: thread.taskName ?? thread.name, state: threadLabel(thread.state),
                                      model: thread.model ?? "", mark: .thread(state: thread.state), depth: depth, transcript: nil))
            }
            for child in children { add(child, depth: depth + 1) }
        }
        for root in threads where !ids.contains(root.parent) { add(root, depth: 0) }
        for helper in list.sessions {
            let finished = helper.showingAnswer || helper.state == "finished" || helper.state == "gone"
            guard shown(finished: finished, at: helper.reply?.atMs ?? helper.createdMs) else { continue }
            rows.append(HelperRow(id: "helper/\(helper.address)/\(helper.createdMs)", name: helper.name, state: helper.statusLine,
                                  model: helper.modelLabel ?? helper.model ?? "",
                                  mark: .helper(isLive: helper.isLive, status: helper.status?.state, answered: helper.answered == true), depth: 0,
                                  transcript: SessionRef(core: list.core, address: helper.address, createdMs: helper.createdMs)))
        }
        return rows
    }

    static func threadLabel(_ state: String) -> String {
        switch state {
        case "working": "Working"
        case "answered": "Answered"
        case "error": "Reported an error"
        case "stopped": "Stopped"
        case "finished": "Finished"
        default: "Status unavailable"
        }
    }

    // MARK: Text

    /// The newest line as the chat would show it, on one line; the person's own lines start with "You:". Only kinds
    /// the chat shows (its agent's tasks and replies, the workspace's notices); anything else has no preview.
    static func preview(_ last: Bot.Last?) -> String? {
        guard let last else { return nil }
        let line: ChatLine?
        switch last.kind {
        case "task", "reply":
            let parsed = Transcript.lines(from: HistoryPage.Item(id: 0, kind: last.kind, state: last.state, text: last.text, atMs: last.atMs))
            line = parsed.first(where: { $0.role == .person }) ?? parsed.last
        default:
            line = Transcript.line(BotHistory.Entry(id: 0, kind: last.kind, text: last.text, atMs: last.atMs, unread: false))
        }
        guard let line else { return nil }
        return preview(line)
    }

    static func preview(_ line: ChatLine) -> String? {
        if let exchange = line.exchange {
            let route = exchange.routeTitle
            let summary = exchange.summary
            let combined = [route, summary].filter { !$0.isEmpty }.joined(separator: ": ")
            if !combined.isEmpty { return combined }
        }
        var text = line.text.isEmpty ? (line.choices?.prompt ?? "") : line.text
        let mine = line.role == .person
        if !mine && text.contains("|") {
            let blocks = Transcript.blocks(text)
            if blocks.contains(where: { if case .table = $0 { return true }; return false }) {
                text = blocks.compactMap { block -> String? in
                    switch block {
                    case .heading(let s): return s
                    case .item(let s): return s
                    case .text(let s): return s
                    case .code(let s): return s
                    case .draft(let d):
                        let subject = d.subject?.trimmingCharacters(in: .whitespacesAndNewlines)
                        return (subject?.isEmpty == false) ? subject : d.body
                    case .table(let t): return t.previewText
                    }
                }.joined(separator: " ")
            }
        }
        text = text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        guard !text.isEmpty else { return nil }
        return mine ? "You: " + text : text
    }

    /// Today the clock ("14:05"), then "Yesterday" in the phone's language, the weekday within a week, the day and
    /// month this year, and the full date before that. A time a little ahead of the phone's clock (the server's
    /// clock runs ahead, up to a day) shows the clock too, never a date.
    static func listTime(_ ms: Int64, now: Date = .now, calendar: Calendar = .current) -> String {
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        if calendar.isDate(date, inSameDayAs: now) || (date > now && date.timeIntervalSince(now) < 86_400) {
            return DateFormats.formatter("jjmm", calendar: calendar).string(from: date)
        }
        if let yesterday = calendar.date(byAdding: .day, value: -1, to: now), calendar.isDate(date, inSameDayAs: yesterday) {
            return DateFormats.relativeDay(-1, calendar: calendar)
        }
        if let days = calendar.dateComponents([.day], from: calendar.startOfDay(for: date), to: calendar.startOfDay(for: now)).day, days < 7, days > 0 {
            return DateFormats.formatter("EEE", calendar: calendar).string(from: date)
        }
        if calendar.component(.year, from: date) == calendar.component(.year, from: now) {
            return DateFormats.formatter("dMMM", calendar: calendar).string(from: date)
        }
        return DateFormats.formatter("short", calendar: calendar).string(from: date)
    }

    // MARK: Avatars

    /// What a bot's avatar is on the phone: exactly the Mac's (`AvatarLook.stored`, shared with the Mac and tested
    /// against `Bot.avatarLook` there), with the seed its motion starts from and a classic avatar's accent.
    struct Avatar: Equatable, Sendable {
        let look: AvatarLook
        let seed: String
        let accent: String?
    }

    /// The bot that holds its server's Browser Box wears the globe (`BrowserBotBadge`), as on the Mac.
    static func isBrowserBot(_ bot: Bot, holder: String?) -> Bool { holder != nil && bot.id == holder }

    /// The Mac's look from the stored layout; with none (an older workspace, or a Mac that has not written one yet),
    /// the mark the Mac gave the bot when it was created, derived from its id.
    static func avatar(_ look: PhoneLayout.Look?, botID: String) -> Avatar {
        let seed = AvatarLook.seed(stored: look?.avatarSeed, botID: botID)
        return Avatar(look: AvatarLook.stored(avatarName: look?.avatarName, mark: look?.avatarMark, seed: seed), seed: seed, accent: look?.colour)
    }
}

/// A chat's lines with their times, and a day line wherever the date changes.
struct ChatTimeline {
    struct Entry: Identifiable, Equatable {
        let id: String
        var line: ChatLine? = nil
        var dayTitle: String? = nil
        var time: String = ""
    }

    static func entries(_ lines: [ChatLine], now: Date = .now, calendar: Calendar = .current) -> [Entry] {
        let clock = DateFormats.formatter("jjmm", calendar: calendar)
        var entries: [Entry] = []
        var day: DateComponents?
        for line in lines {
            let date = Date(timeIntervalSince1970: Double(line.atMs) / 1000)
            let parts = calendar.dateComponents([.year, .month, .day], from: date)
            if parts != day {
                day = parts
                let key = String(format: "day-%04d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
                entries.append(Entry(id: key, dayTitle: dayTitle(date, now: now, calendar: calendar)))
            }
            entries.append(Entry(id: line.displayID, line: line, time: clock.string(from: date)))
        }
        return entries
    }

    static func dayTitle(_ date: Date, now: Date, calendar: Calendar) -> String {
        if calendar.isDate(date, inSameDayAs: now) { return DateFormats.relativeDay(0, calendar: calendar) }
        if let yesterday = calendar.date(byAdding: .day, value: -1, to: now), calendar.isDate(date, inSameDayAs: yesterday) {
            return DateFormats.relativeDay(-1, calendar: calendar)
        }
        let template = calendar.component(.year, from: date) == calendar.component(.year, from: now) ? "EEEEdMMMM" : "EEEEdMMMMy"
        return DateFormats.formatter(template, calendar: calendar).string(from: date)
    }
}

/// Whether to say the server is slow or can't be reached: an in-flight refresh with zero failures
/// shows `.slow` after ten seconds instead of blaming Tailscale; `.unreachable` is reserved for
/// two failed refreshes in a row or a failure that persists for ten seconds without recovery.
struct ConnectionHealth: Equatable {
    enum Banner: Equatable {
        case slow(updated: Date?)
        case unreachable(updated: Date?)
    }

    private(set) var lastSuccess: Date?
    private(set) var failuresInARow = 0
    /// The start of the first refresh since the last success that has not succeeded.
    private(set) var troubleSince: Date?
    private(set) var pending = false

    mutating func began(at date: Date) {
        pending = true
        if troubleSince == nil { troubleSince = date }
    }

    mutating func succeeded(at date: Date) {
        lastSuccess = date; failuresInARow = 0; troubleSince = nil; pending = false
    }

    mutating func failed(at date: Date) {
        failuresInARow += 1; pending = false
        if troubleSince == nil { troubleSince = date }
    }

    mutating func cancelled() {
        pending = false
        if failuresInARow == 0 { troubleSince = nil }
    }

    func banner(at now: Date) -> Banner? {
        guard failuresInARow > 0 || pending, let troubleSince else { return nil }
        if failuresInARow >= 2 { return .unreachable(updated: lastSuccess) }
        if now.timeIntervalSince(troubleSince) >= 10 {
            if pending && failuresInARow == 0 {
                return .slow(updated: lastSuccess)
            }
            return .unreachable(updated: lastSuccess)
        }
        return nil
    }

    static func updatedText(_ date: Date, calendar: Calendar = .current) -> String {
        "Updated " + DateFormats.formatter("jjmm", calendar: calendar).string(from: date)
    }
}

/// Date formatters made once per format, language, calendar and time zone: making one is slow, and the list and the
/// chat format a time for every row on every render.
enum DateFormats {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var made: [String: DateFormatter] = [:]

    /// `template` is a `setLocalizedDateFormatFromTemplate` template, or "relative" for "Today" and "Yesterday".
    static func formatter(_ template: String, calendar: Calendar) -> DateFormatter {
        let locale = calendar.locale ?? .current
        let key = [template, locale.identifier, calendar.timeZone.identifier, "\(calendar.identifier)"].joined(separator: "|")
        return lock.withLock {
            if let formatter = made[key] { return formatter }
            let formatter = DateFormatter()
            formatter.calendar = calendar; formatter.locale = locale; formatter.timeZone = calendar.timeZone
            switch template {
            case "relative": formatter.dateStyle = .medium; formatter.timeStyle = .none; formatter.doesRelativeDateFormatting = true
            case "short": formatter.dateStyle = .short; formatter.timeStyle = .none
            default: formatter.setLocalizedDateFormatFromTemplate(template)
            }
            made[key] = formatter
            return formatter
        }
    }

    /// "Today" (0) or "Yesterday" (-1) in the calendar's language ("Dzisiaj", "Wczoraj"). The system words are
    /// relative to the real clock, so they are read off a day that far from it; the caller has already decided
    /// which day the date is relative to its own `now`.
    static func relativeDay(_ offset: Int, calendar: Calendar) -> String {
        let day = calendar.date(byAdding: .day, value: offset, to: Date()) ?? Date()
        return formatter("relative", calendar: calendar).string(from: day)
    }
}

import Foundation
import SwarmHubCore

/// The five places in the list. Where a chat stands says what it needs, does or has finished, or that it sleeps.
enum ListPlace: Int, CaseIterable, Sendable {
    case needsYou, working, finished, resting, sleeping

    var title: String {
        switch self {
        case .needsYou: L10n.tr("Needs you")
        case .working: L10n.tr("Working")
        case .finished: L10n.tr("Finished")
        case .resting: L10n.tr("Resting")
        case .sleeping: L10n.tr("Sleeping")
        }
    }
}

/// Everything the list has to know about one chat, read from the store in one place (`AppStore.facts(for:)`).
struct ChatFacts {
    /// Why a chat needs the person. The first one that holds is the one the list names.
    enum Need {
        /// The bot's program has stopped at a question in its terminal.
        case prompt(HerdrPrompt)
        /// A question, a draft message or a page draft waits in the chat.
        case card(OpenCard.Kind, title: String, since: Date)
        /// The bot asks to put these bots to sleep.
        case sleep(names: String)
        /// A message was not sent, or a reply stopped halfway.
        case unfinished(detail: String, since: Date?)
    }

    var need: Need?
    var works = false
    var unread = false
    var sleeping = false
    /// What the running reply does now, and since when it runs.
    var workingLine: String?
    var workingSince: Date?
    /// The running line says more than ordinary work: it is being sent, reconnects or fails. That comes before the plan's sentence.
    var workingLineMatters = false
    var draft = ""
    /// The newest line of the chat, or what stands there instead (a limit, a fallback).
    var lastLine = ""
    var lastDate: Date?
}

/// Where a chat stands, the one sentence under its name, and the time beside it.
struct ChatStanding: Equatable {
    /// What the card's button says. Both only open the chat; nothing is approved from the list.
    enum Action: Equatable {
        case answer, lookFirst
        var title: String { self == .answer ? L10n.tr("Answer") : L10n.tr("Look first") }
    }

    var place: ListPlace
    var sentence: String
    var since: Date?
    var action: Action?
    /// It stands at Needs you only for a message that was not sent or a reply that stopped halfway: the bot asked nothing.
    private(set) var isUnfinished = false

    /// "Working… · Reading a file · notes.md" is "Reading a file · notes.md": the place and the pose already say that it works.
    static func withoutPhase(_ line: String) -> String {
        let phase = ChatActivityPhase.working.label + " · "
        return line.hasPrefix(phase) ? String(line.dropFirst(phase.count)) : line
    }

    /// Only the place, for sorting: it needs none of the words. A sleeping bot that asks, works or has news stands where
    /// that is seen; it goes to the sleeping ones when nothing is left to look at.
    static func place(need: Bool, works: Bool, unread: Bool, sleeping: Bool = false) -> ListPlace {
        if need { return .needsYou }
        if works { return .working }
        if unread { return .finished }
        return sleeping ? .sleeping : .resting
    }

    init(_ facts: ChatFacts) {
        place = Self.place(need: facts.need != nil, works: facts.works, unread: facts.unread, sleeping: facts.sleeping)
        action = nil
        switch place {
        case .needsYou:
            switch facts.need {
            case .prompt(let prompt):
                (sentence, since) = (PromptSentence.of(prompt), prompt.since)
                action = prompt.needsSignIn ? .answer : .lookFirst
            case .card(let kind, let title, let date):
                let plain = SidebarFragment.plain(title)
                (sentence, since) = (plain.isEmpty ? L10n.tr("Is asking you something") : plain, date)
                action = kind.isChoice ? .answer : .lookFirst
            case .sleep(let names):
                (sentence, since) = (L10n.tr("Asks to put %@ to sleep", names), facts.lastDate)
                action = .lookFirst
            case .unfinished(let detail, let date):
                (sentence, since) = (detail, date ?? facts.lastDate)
                action = .lookFirst
                isUnfinished = true
            case nil:
                (sentence, since) = (facts.lastLine, facts.lastDate)
            }
        case .working:
            sentence = facts.workingLine.map(Self.withoutPhase).flatMap { $0.isEmpty ? nil : $0 } ?? L10n.tr("Working")
            since = facts.workingSince ?? facts.lastDate
        case .finished, .resting, .sleeping:
            let draft = SidebarFragment.plain(facts.draft)
            sentence = draft.isEmpty ? facts.lastLine : L10n.tr("Draft: %@", draft)
            since = facts.lastDate
        }
    }
}

extension ChatStanding {
    /// Safety bound so a delivered task that never enters `working` or replies never stays stuck on "Waking up…".
    static let wakingTimeout: TimeInterval = 120

    /// What the bot on the message box says: the one place in its chat that tells what it does now. The sentence of its
    /// plan comes before the single step it is at; a trouble comes before both. `queued`: the person's newest message has
    /// not reached the bot, so it is not "ready" (`AppStore.isDeliveryPending`). `atMessage`: the bot has it and works on
    /// it, though Core does not show that (`AppStore.isAtNewestMessage`).
    func status(of name: String, sleeping: Bool, plan: TurnPlan? = nil, lineMatters: Bool = false, waking: Bool = false, queued: Bool = false,
                atMessage: Bool = false) -> String {
        if place != .needsYou, let plan, plan.isShownLive, !(place == .working && lineMatters) {
            if plan.isWaiting { return plan.waitingLabel(locale: L10n.renderLocale) }
            if place == .working, let intro = plan.intro { return intro }
        }
        return switch place {
        case .needsYou: isUnfinished && !sentence.isEmpty ? sentence : L10n.tr("%@ waits for you", name)
        case .working: sentence
        case .finished, .resting, .sleeping:
            if waking {
                L10n.tr("Waking up…")
            } else if queued {
                L10n.tr("Message queued…")
            } else if atMessage {
                L10n.tr("Working")
            } else {
                sleeping ? L10n.tr("%@ is asleep and wakes when you write", name) : L10n.tr("%@ is ready", name)
            }
        }
    }
}

/// One plain sentence for a question a bot's program asks in its terminal.
enum PromptSentence {
    /// Questions that say nothing without the lines above them; the list says what kind of question it is instead.
    private static let bare = ["do you want to proceed", "proceed?", "continue?", "are you sure", "do you want to allow", "allow this command",
                               "would you like to run the following command", "do you want to make this edit", "do you trust"]
    static let limit = 160

    static func of(_ prompt: HerdrPrompt) -> String {
        if prompt.needsSignIn { return L10n.tr("Needs you to sign in") }
        let text = prompt.question.lowercased()
        if text.contains("trust") && text.contains("folder") || text.contains("do you trust") { return L10n.tr("Asks if it may work in this folder") }
        if text.contains("make this edit") { return L10n.tr("Asks before it changes a file") }
        let asked = prompt.question.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
            .last { line in
                line.hasSuffix("?") && line.count <= limit && line.contains(" ") && !bare.contains(where: line.lowercased().contains)
            }
        if let asked { return asked }
        if text.contains("command") || text.contains("proceed") { return L10n.tr("Asks before it runs a command") }
        return L10n.tr("Is asking you something")
    }
}

/// The order of the rows in each place. A chat that arrives in a place stands first there; nothing else ever changes
/// the order, so a row moves only when its state does.
struct ListOrder: Equatable {
    struct Entry: Equatable { let id: UUID, place: ListPlace }
    private(set) var rows: [ListPlace: [UUID]] = [:]

    func place(of id: UUID) -> ListPlace? { rows.first { $0.value.contains(id) }?.key }

    /// `now`: every chat with its place, newest message first. That order is used only between chats that arrive together.
    mutating func take(_ now: [Entry]) {
        var next: [ListPlace: [UUID]] = [:]
        for place in ListPlace.allCases {
            let here = now.filter { $0.place == place }.map(\.id), hereSet = Set(here)
            let stay = (rows[place] ?? []).filter(hereSet.contains), staySet = Set(stay)
            next[place] = here.filter { !staySet.contains($0) } + stay
        }
        rows = next
    }

    /// While rows may not move, only chats that no longer exist leave the list.
    mutating func drop(allBut ids: Set<UUID>) { rows = rows.mapValues { $0.filter(ids.contains) } }
}

/// What the list draws, top to bottom. Pins and folders are the person's own order inside the places: a pinned chat
/// stands first in its place, and a folder holds its chats while they rest. The main bot stands over all of them, and
/// the bots that sleep stand under the folders.
struct SidebarPlan: Equatable {
    struct Folder: Equatable, Identifiable {
        let id: UUID, name: String, isFolded: Bool
        /// The chats that rest in it now, and how many belong to it in all.
        let chats: [UUID], members: Int
    }
    /// The main bot, and the place its state would give it.
    struct Main: Equatable { let id: UUID, place: ListPlace }

    private(set) var chats: [ListPlace: [UUID]] = [:]
    private(set) var folders: [Folder] = []
    private(set) var folded: Set<ListPlace> = []
    private(set) var pinned: Set<UUID> = []
    private(set) var main: Main?

    /// `main`: the main bot. It is in none of the places under it; while it needs the person its card is the first one.
    init(order: ListOrder, organisation: SidebarOrganisation, main mainBot: UUID? = nil) {
        let all = Set(order.rows.values.joined())
        let lead = mainBot.flatMap { id in order.place(of: id).map { Main(id: id, place: $0) } }
        main = lead
        var folderOf: [UUID: UUID] = [:]
        for section in organisation.sections { for id in section.chats where folderOf[id] == nil { folderOf[id] = section.id } }
        pinned = Set(organisation.pinned).intersection(all)
        folded = Set(ListPlace.allCases.filter(organisation.isFolded))
        for place in ListPlace.allCases {
            let here = (order.rows[place] ?? []).filter { $0 != lead?.id }, hereSet = Set(here)
            let first = organisation.pinned.filter(hereSet.contains)
            chats[place] = first + here.filter { !pinned.contains($0) && (place != .resting || folderOf[$0] == nil) }
        }
        if let lead, lead.place == .needsYou { chats[.needsYou, default: []].insert(lead.id, at: 0) }
        let resting = (order.rows[.resting] ?? []).filter { !pinned.contains($0) && $0 != lead?.id }
        folders = organisation.sections.map { section in
            Folder(id: section.id, name: section.name, isFolded: section.collapsed,
                   chats: resting.filter { folderOf[$0] == section.id }, members: section.chats.filter(all.contains).count)
        }
    }

    subscript(place: ListPlace) -> [UUID] { chats[place] ?? [] }

    /// How many chats stand in a place, folded or not.
    func count(_ place: ListPlace) -> Int { self[place].count }

    /// The rows drawn under a place's title: none while it is folded.
    func shown(_ place: ListPlace) -> [UUID] { folded.contains(place) ? [] : self[place] }

    /// The folded place a chat is hidden in.
    func foldedPlace(of id: UUID) -> ListPlace? { folded.first { self[$0].contains(id) } }

    /// The main bot while it stands over the places. While it needs the person it is a card like the others.
    var top: Main? { main.flatMap { $0.place == .needsYou ? nil : $0 } }

    /// Every row that is drawn, top to bottom: ⌘1 to ⌘9 and the previous and next chat walk this.
    var visible: [UUID] {
        self[.needsYou] + (top.map { [$0.id] } ?? []) + shown(.working) + shown(.finished) + shown(.resting)
            + folders.flatMap { $0.isFolded ? [] : $0.chats } + shown(.sleeping)
    }
}

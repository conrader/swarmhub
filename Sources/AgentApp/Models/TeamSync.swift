import Foundation

/// How the app and a server agree on a bot's settings when both may change them (`ensureTeam`). Per bot the app
/// keeps the **synced copy**: the server's values as it last read them. A field the server changed since and the
/// person did not is adopted; only the fields the person changed are sent, with the revision they were changed from,
/// so a change made on the server (a bot's instructions edited there) is never overwritten by the app's older copy.
/// Both sides changing the same field keeps the person's edit and says so (`keptNotice`).
nonisolated enum TeamSync {
    typealias Member = HerdrClient.TeamMember

    /// The settings of a bot the person can change, each optional: what a partial registration carries.
    struct Fields: Codable, Equatable, Sendable {
        var name, template, model, instructions: String?
        var projects: [Int]?
        var main, takesMessages, takesInitiative, notifications: Bool?

        init(name: String? = nil, template: String? = nil, model: String? = nil, instructions: String? = nil, projects: [Int]? = nil,
             main: Bool? = nil, takesMessages: Bool? = nil, takesInitiative: Bool? = nil, notifications: Bool? = nil) {
            self.name = name; self.template = template; self.model = model; self.instructions = instructions; self.projects = projects
            self.main = main; self.takesMessages = takesMessages; self.takesInitiative = takesInitiative; self.notifications = notifications
        }
    }

    /// One field of a bot, by the name the person reads in the notice.
    enum Field: String, CaseIterable, Sendable {
        case name, template, model, instructions, projects, main = "main bot", takesMessages = "takes messages"
        case takesInitiative = "takes initiative", notifications
    }

    /// What the app sends for one bot (`POST /api/bots`): the fields the person changed and, for a bot the server has,
    /// the revision and values they were changed from; every field for a bot the server has never seen.
    struct PartialMember: Encodable, Equatable, Sendable {
        let id: String
        var agentName: String? = nil
        var expectedToolReview: Bool? = nil
        var fields: Fields
        var baseRevision: Int64? = nil
        var base: Fields? = nil

        enum CodingKeys: String, CodingKey { case id, agentName, baseRevision, base, expectedToolReview }

        var main: Bool { fields.main == true }

        func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            try container.encode(id, forKey: .id)
            try container.encodeIfPresent(agentName, forKey: .agentName)
            try container.encodeIfPresent(expectedToolReview, forKey: .expectedToolReview)
            try fields.encode(to: encoder)
            try container.encodeIfPresent(baseRevision, forKey: .baseRevision)
            try container.encodeIfPresent(base, forKey: .base)
        }
    }

    /// The app's copy of a bot as the server last answered it. `modelFrom`: the person's choice ("recommended", or
    /// the program's default) that the app resolved to `member.model` when it sent it.
    struct Copy: Codable, Equatable, Sendable {
        var member: Member
        var modelFrom: String? = nil
        /// The server no longer lists the bot: it was removed there. The app does not register it again.
        var removed: Bool? = nil
        /// The notes part of the instructions (`notes(of:)`) this Mac last saw the server take from it; nil when not
        /// known (a copy from before it was kept).
        var notesSent: String? = nil
    }

    /// `local`: the bot as the app has it now; `synced`: the copy last read from the server (nil when never);
    /// `server`: the server's copy now (nil when the server does not have the bot); `notesSent`: the notes this Mac
    /// last saw the server take from it (`Copy.notesSent`). `adopt` is `local` with what the server changed and the
    /// person did not (nil when nothing); `send` is what the person changed (nil when nothing); `notesSent` is what to
    /// keep in the copy.
    ///
    /// The notes after the bot's own instructions are each Mac's own (About you, the helper note, choice cards). When
    /// this Mac's notes changed since it last sent them, it sends them under the server's persona, on the server's
    /// copy: that rewrites only its own part and never a persona edited on the server. A Mac sends only when its own
    /// notes change, so two Macs with different notes do not answer each other: the last one written stands.
    static func plan(local: Member, synced: Member?, server: Member?, notesSent: String? = nil)
        -> (adopt: Member?, send: PartialMember?, notesSent: String?) {
        guard let server else { return (nil, whole(local), notesSent) }
        // Never read before (an app from before revisions): the person changed nothing the app knows of, so the
        // server's copy stands.
        let synced = synced ?? local
        var adopt = local, sent = Fields(), base = Fields()
        func field<T: Equatable>(_ member: WritableKeyPath<Member, T>, _ wire: WritableKeyPath<Fields, T?>) {
            let mine = local[keyPath: member], last = synced[keyPath: member], theirs = server[keyPath: member]
            if mine == last {
                if theirs != last { adopt[keyPath: member] = theirs }
            } else if mine != theirs {
                sent[keyPath: wire] = mine
                base[keyPath: wire] = theirs
            }
        }
        field(\.name, \.name); field(\.template, \.template); field(\.model, \.model)
        // Instructions differ only by the person's part: the notes after it are each Mac's own.
        let mine = persona(of: local.instructions), last = persona(of: synced.instructions), theirs = persona(of: server.instructions)
        if mine == last {
            if theirs != last { adopt.instructions = server.instructions }
        } else if mine != theirs {
            sent.instructions = local.instructions
            base.instructions = server.instructions
        }
        // What this Mac's notes under the server's persona come to, cut to the server's limit as `teamMembers` cuts
        // its own: the server holds them when it holds that text, so a cut never makes the Mac send again.
        let ours = notes(of: local.instructions)
        let rewritten = HerdrClient.plain(instructions(persona: theirs, notes: ours), bytes: instructionsLimit)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let held = ours == notes(of: server.instructions) || rewritten == server.instructions
        if sent.instructions == nil, !held, ours != notesSent {
            sent.instructions = rewritten
            base.instructions = server.instructions
        }
        field(\.projects, \.projects); field(\.main, \.main)
        field(\.takesMessages, \.takesMessages); field(\.takesInitiative, \.takesInitiative)
        field(\.notifications, \.notifications)
        let send = sent == Fields() ? nil : PartialMember(id: local.id, expectedToolReview: local.expectedToolReview, fields: sent, baseRevision: server.revision, base: base)
        return (adopt == local ? nil : adopt, send, held ? ours : notesSent)
    }

    /// The fields both the person and the server changed, each to something else: the person's edit is kept.
    static func conflicts(local: Member, synced: Member?, server: Member?) -> [Field] {
        guard let synced, let server else { return [] }
        func clash<T: Equatable>(_ field: KeyPath<Member, T>, _ part: (T) -> T = { $0 }) -> Bool {
            let mine = part(local[keyPath: field]), last = part(synced[keyPath: field]), theirs = part(server[keyPath: field])
            return mine != last && theirs != last && mine != theirs
        }
        let checks: [(Field, Bool)] = [
            (.name, clash(\.name)), (.template, clash(\.template)), (.model, clash(\.model)),
            (.instructions, clash(\.instructions, persona(of:))), (.projects, clash(\.projects)), (.main, clash(\.main)),
            (.takesMessages, clash(\.takesMessages)), (.takesInitiative, clash(\.takesInitiative)),
            (.notifications, clash(\.notifications)),
        ]
        return checks.filter(\.1).map(\.0)
    }

    // MARK: The bot's own instructions and the notes each Mac adds after them

    /// The most a server takes as a bot's instructions, in bytes.
    static let instructionsLimit = 12 * 1024

    /// The line between the bot's own instructions and the notes the app adds (`instructions(persona:notes:)`).
    static let notesMarker = "[SwarmHub notes from the app: the bot's own instructions end above this line]"

    /// The opening words of the notes an app from before `notesMarker` put right after the bot's instructions.
    static let noteLeads = [
        HerdrBackend.operationalMarker, "For a model change", "Offer sleep", HerdrBackend.choiceMarker,
        HerdrBackend.draftMarker, HerdrBackend.publishMarker, HerdrHelperNote.marker, "Delegate a self-contained task",
        "To message another bot", "SwarmHub team commands", HerdrBotMessage.rosterLead, HerdrAboutYou.lead,
        "SwarmHub keeps a short text",
    ]

    /// What the app registers as a bot's instructions: its own, then the marker and this Mac's notes.
    static func instructions(persona: String, notes: String) -> String {
        let persona = persona.trimmingCharacters(in: .whitespacesAndNewlines)
        let notes = notes.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !notes.isEmpty else { return persona }
        return persona.isEmpty ? notesMarker + "\n" + notes : persona + "\n\n" + notesMarker + "\n" + notes
    }

    /// The bot's own instructions in registered instructions: what comes before the notes marker, or (written by an
    /// app from before the marker, whose notes include the choice cards note) before the first paragraph that opens
    /// like one of the notes; else all of it.
    static func persona(of instructions: String) -> String {
        var cut = instructions.endIndex
        if instructions.hasPrefix(notesMarker) { cut = instructions.startIndex }
        else if let marker = instructions.range(of: "\n" + notesMarker) { cut = marker.lowerBound }
        // An older app's notes block always holds the choice cards note: without it there is none, and the text is
        // all the bot's own, even a paragraph that opens like a note.
        else if let choices = start(of: HerdrBackend.choiceMarker, in: instructions) {
            cut = noteLeads.compactMap { start(of: $0, in: instructions) }.filter { $0 <= choices }.min() ?? choices
        }
        return String(instructions[..<cut]).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// This Mac's notes in registered instructions: what comes after the notes marker; empty without one.
    static func notes(of instructions: String) -> String {
        let marker: Range<String.Index>?
        if instructions.hasPrefix(notesMarker) { marker = instructions.range(of: notesMarker) }
        else { marker = instructions.range(of: "\n" + notesMarker) }
        guard let marker else { return "" }
        return String(instructions[marker.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Where the first paragraph opening with `lead` starts, at the start or after a blank line.
    private static func start(of lead: String, in text: String) -> String.Index? {
        text.hasPrefix(lead) ? text.startIndex : text.range(of: "\n\n" + lead)?.lowerBound
    }

    /// What the bot's settings say after a conflict.
    static func keptNotice(_ fields: [Field]) -> String {
        "Changed on the server too — kept yours (\(fields.map(\.rawValue).joined(separator: ", ")))."
    }

    /// Every field: a bot the server has never seen.
    static func whole(_ member: Member) -> PartialMember {
        PartialMember(id: member.id, agentName: member.agentName, expectedToolReview: member.expectedToolReview, fields: Fields(
            name: member.name, template: member.template, model: member.model, instructions: member.instructions,
            projects: member.projects, main: member.main, takesMessages: member.takesMessages,
            takesInitiative: member.takesInitiative, notifications: member.notifications))
    }

    /// The model the app compares for a bot: the person's choice, or the model it was resolved to when sent.
    static func localModel(_ chosen: String, copy: Copy?) -> String {
        guard let copy, copy.modelFrom == chosen else { return chosen }
        return copy.member.model
    }

    // MARK: Kept with the app's settings, so a restart does not make every bot look edited

    private static func key(_ server: String) -> String { "herdrTeamSyncedCopies.\(server)" }

    static func copies(in defaults: UserDefaults, server: String) -> [String: Copy] {
        guard let data = defaults.data(forKey: key(server)) else { return [:] }
        return (try? JSONDecoder().decode([String: Copy].self, from: data)) ?? [:]
    }

    static func save(_ copies: [String: Copy], in defaults: UserDefaults, server: String) {
        if copies.isEmpty { defaults.removeObject(forKey: key(server)) }
        else if let data = try? JSONEncoder().encode(copies) { defaults.set(data, forKey: key(server)) }
    }
}

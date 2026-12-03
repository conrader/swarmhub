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
        var fields: Fields
        var baseRevision: Int64? = nil
        var base: Fields? = nil

        enum CodingKeys: String, CodingKey { case id, agentName, baseRevision, base }

        var main: Bool { fields.main == true }

        func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            try container.encode(id, forKey: .id)
            try container.encodeIfPresent(agentName, forKey: .agentName)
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
    }

    /// `local`: the bot as the app has it now; `synced`: the copy last read from the server (nil when never);
    /// `server`: the server's copy now (nil when the server does not have the bot). `adopt` is `local` with what the
    /// server changed and the person did not (nil when nothing); `send` is what the person changed (nil when nothing).
    static func plan(local: Member, synced: Member?, server: Member?) -> (adopt: Member?, send: PartialMember?) {
        guard let server else { return (nil, whole(local)) }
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
        field(\.instructions, \.instructions); field(\.projects, \.projects); field(\.main, \.main)
        field(\.takesMessages, \.takesMessages); field(\.takesInitiative, \.takesInitiative)
        field(\.notifications, \.notifications)
        let send = sent == Fields() ? nil : PartialMember(id: local.id, fields: sent, baseRevision: server.revision, base: base)
        return (adopt == local ? nil : adopt, send)
    }

    /// The fields both the person and the server changed, each to something else: the person's edit is kept.
    static func conflicts(local: Member, synced: Member?, server: Member?) -> [Field] {
        guard let synced, let server else { return [] }
        func clash<T: Equatable>(_ field: KeyPath<Member, T>) -> Bool {
            local[keyPath: field] != synced[keyPath: field] && server[keyPath: field] != synced[keyPath: field]
                && local[keyPath: field] != server[keyPath: field]
        }
        let checks: [(Field, Bool)] = [
            (.name, clash(\.name)), (.template, clash(\.template)), (.model, clash(\.model)),
            (.instructions, clash(\.instructions)), (.projects, clash(\.projects)), (.main, clash(\.main)),
            (.takesMessages, clash(\.takesMessages)), (.takesInitiative, clash(\.takesInitiative)),
            (.notifications, clash(\.notifications)),
        ]
        return checks.filter(\.1).map(\.0)
    }

    /// What the bot's settings say after a conflict.
    static func keptNotice(_ fields: [Field]) -> String {
        "Changed on the server too — kept yours (\(fields.map(\.rawValue).joined(separator: ", ")))."
    }

    /// Every field: a bot the server has never seen.
    static func whole(_ member: Member) -> PartialMember {
        PartialMember(id: member.id, agentName: member.agentName, fields: Fields(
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

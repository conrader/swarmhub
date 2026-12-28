import Foundation
import SwarmHubCore

/// The phone's one change to the Mac's arrangement: a bot's avatar. The stored JSON is changed in place, so pins,
/// sections and every field this app does not know go back as they came.
enum PhoneLayoutEdit {
    /// How often a write refused for a newer copy (409) is made again on that copy.
    static let attempts = 4

    /// The body of `PUT /api/app/layout`, from the answer of the `GET` it is based on.
    static func body(from answer: Data, bot: String, mark: AvatarMark) throws -> Data {
        guard let stored = try? JSONSerialization.jsonObject(with: answer) as? [String: Any],
              let revision = stored["revision"] as? Int else { throw WorkspaceAPI.Failure.undecodable }
        var layout = try object(stored["layout"])
        var bots = try object(layout["bots"])
        let id = bots.keys.first { $0.caseInsensitiveCompare(bot) == .orderedSame } ?? bot.lowercased()
        var look = try object(bots[id])
        var words = (look["avatar_mark"] as? [String: Any]) ?? [:]
        words["shape"] = mark.shape
        words["colour"] = mark.colour
        look["avatar_mark"] = words
        bots[id] = look
        layout["bots"] = bots
        return try JSONSerialization.data(withJSONObject: ["base_revision": revision, "layout": layout], options: [.sortedKeys])
    }

    /// Nothing stored is an empty object; anything else that is not one is left alone rather than written over.
    private static func object(_ value: Any?) throws -> [String: Any] {
        guard let value, !(value is NSNull) else { return [:] }
        guard let object = value as? [String: Any] else { throw WorkspaceAPI.Failure.undecodable }
        return object
    }
}

extension WorkspaceAPI {
    /// A bot's name as the server has it after a change, and the revision the next change is based on.
    struct NamedBot: Decodable, Sendable, Equatable {
        let id: String
        let name: String
        var revision: Int64? = nil
    }

    /// The name was changed on the server since the phone read it, or the bot was removed there: nothing was saved.
    struct BotConflict: LocalizedError, Decodable, Sendable, Equatable {
        let bot: NamedBot?
        var removed: Bool? = nil

        private enum CodingKeys: String, CodingKey { case bot, removed }

        init(bot: NamedBot?, removed: Bool? = nil) {
            self.bot = bot
            self.removed = removed
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            let bot = try c.decodeIfPresent(NamedBot.self, forKey: .bot)
            let removed = try c.decodeIfPresent(Bool.self, forKey: .removed)
            guard removed == true || bot != nil else {
                throw DecodingError.dataCorrupted(
                    .init(codingPath: c.codingPath, debugDescription: "BotConflict requires removed == true or bot")
                )
            }
            self.bot = bot
            self.removed = removed
        }

        var errorDescription: String? {
            if removed == true {
                return L10n.tr("This bot was removed on the server.")
            }
            if let name = bot?.name {
                return L10n.tr("This bot is now called “%@” on the server. Save again to use your name.", name)
            }
            return L10n.tr("This bot was removed on the server.")
        }
    }

    /// Only the name, with the revision and the name it was changed from: a client that has the old name (the Mac)
    /// takes the new one, and a name changed on the server meanwhile is not overwritten. An older server knows no
    /// revisions and gets none.
    static func renameBody(_ bot: Bot, to name: String) -> [String: Any] {
        var body: [String: Any] = ["name": name]
        if let revision = bot.revision {
            body["base_revision"] = revision
            body["base"] = ["name": bot.name]
        }
        return body
    }

    /// Renames a bot (`POST /api/bots/{id}`). Throws `BotConflict` when the server's copy stands.
    func renameBot(_ bot: Bot, to name: String) async throws -> NamedBot {
        struct Answer: Decodable { let bot: NamedBot }
        let body = try JSONSerialization.data(withJSONObject: Self.renameBody(bot, to: name))
        let (data, http) = try await rawData(for: request("/api/bots/\(Self.segment(bot.id))", method: "POST", body: body))
        if http.statusCode == 409, let conflict = try? Self.decoder.decode(BotConflict.self, from: data) { throw conflict }
        let answer = try accepted(data, status: http.statusCode)
        guard let saved = try? Self.decoder.decode(Answer.self, from: answer) else { throw Failure.undecodable }
        return saved.bot
    }

    /// One bot to add. NEVER send `replace`: with it the list stands for all the bots there are, and the server removes
    /// every other one. The id is made on this phone, so sending the same bot again after a lost answer adds nothing.
    static func createBody(id: String, name: String) -> [String: Any] {
        ["bots": [["id": id, "name": name]]]
    }

    /// Registers a new bot (`POST /api/bots`) and answers the directory. What it runs on is the server's choice until
    /// the person picks a model.
    func createBot(id: String, name: String) async throws -> Directory {
        try await post("/api/bots", json: Self.createBody(id: id, name: name))
    }

    /// Stores a bot's avatar in the shared layout (`PUT /api/app/layout`), where the Mac takes it from. Refused because
    /// another app wrote first (409), it reads the newer copy and changes that one.
    func setAvatar(_ mark: AvatarMark, bot: String) async throws -> PhoneLayout? {
        let path = "/api/app/layout"
        for _ in 0..<PhoneLayoutEdit.attempts {
            let (data, read) = try await rawData(for: request(path))
            if read.statusCode == 404 {
                throw Failure.http(404, L10n.tr("This server is too old to keep avatars. Update SwarmHub on the server."))
            }
            let body = try PhoneLayoutEdit.body(from: accepted(data, status: read.statusCode), bot: bot, mark: mark)
            let (answer, written) = try await rawData(for: request(path, method: "PUT", body: body))
            if written.statusCode == 409 { continue }
            return try PhoneLayout.decodeAnswer(accepted(answer, status: written.statusCode))
        }
        throw Failure.http(409, L10n.tr("The avatar wasn’t saved: the bot list kept changing on another device. Try again."))
    }
}

/// What the editor holds until Save: a bot's name and avatar, beside what the server has of them.
struct BotEditorDraft: Identifiable, Equatable, Sendable {
    /// The most a name may have, in characters as the server counts them.
    static let nameLimit = 40

    let id: String
    /// The bot as the server last answered it; nil until a new one is registered.
    private(set) var bot: Bot?
    let seed: String
    let accent: String?
    var name: String
    private(set) var look: AvatarLook
    /// The avatar the bot shows without this change; nil for a new bot, whose avatar is not stored yet.
    private var savedLook: AvatarLook?

    init(editing bot: Bot, avatar: BotListModel.Avatar) {
        id = bot.id; self.bot = bot; name = bot.name
        seed = avatar.seed; accent = avatar.accent; look = avatar.look; savedLook = avatar.look
    }

    /// A new bot, with an avatar no other bot has while there is one.
    init(newBot id: String, besides looks: [AvatarLook]) {
        self.id = id; bot = nil; name = ""; accent = nil
        seed = AvatarLook.seed(stored: nil, botID: id)
        let mark = UnusedAvatar.mark(besides: looks, seed: seed)
        look = AvatarLook.resolve(mark: mark, classic: .faceCoral, seed: seed)
        savedLook = nil
    }

    var avatar: BotListModel.Avatar { .init(look: look, seed: seed, accent: accent) }
    /// The mark to store; nil for a classic avatar, which only a Mac can choose.
    var mark: AvatarMark? {
        guard case .mark(let shape, let colour) = look else { return nil }
        return AvatarMark(shape: shape, colour: colour.rawValue)
    }
    /// The mark the tiles start from: the bot's own, or for a classic avatar the one its id gives.
    private var shownMark: AvatarMark { mark ?? GrokDefaultLook.mark(for: seed) }
    var colour: AvatarColour { AvatarColour(rawValue: shownMark.colour) ?? .gray }

    mutating func choose(shape: String) { look = .mark(shape: shape, colour: colour) }
    mutating func choose(colour: AvatarColour) { look = .mark(shape: shownMark.shape, colour: colour) }

    /// The name as it is sent: on one line, without spaces around it.
    var cleanName: String {
        let plain = name.unicodeScalars.map { scalar -> Unicode.Scalar in scalar.properties.generalCategory == .control ? " " : scalar }
        return String(String.UnicodeScalarView(plain)).trimmingCharacters(in: .whitespacesAndNewlines)
    }
    var renames: Bool { bot.map { $0.name != cleanName } ?? true }
    var changesAvatar: Bool { mark != nil && look != savedLook }

    /// Why the name cannot be saved; nil when it can, and while there is none.
    func nameProblem(among bots: [Bot]) -> String? {
        let name = cleanName
        guard renames, !name.isEmpty else { return nil }
        if name.unicodeScalars.count > Self.nameLimit { return L10n.tr("Use a name of up to %lld characters.", Int64(Self.nameLimit)) }
        // Bots write to each other by name.
        let taken = bots.contains { $0.id.caseInsensitiveCompare(id) != .orderedSame && $0.name.caseInsensitiveCompare(name) == .orderedSame }
        return taken ? L10n.tr("Another bot already has this name.") : nil
    }

    func canSave(among bots: [Bot]) -> Bool {
        !cleanName.isEmpty && nameProblem(among: bots) == nil && (renames || changesAvatar)
    }

    mutating func registered(_ bot: Bot) { self.bot = bot }
    /// The name and revision the server answered: what the next save is based on.
    mutating func answered(_ saved: WorkspaceAPI.NamedBot) {
        bot?.name = saved.name
        if let revision = saved.revision { bot?.revision = revision }
    }
    mutating func avatarStored() { savedLook = look }
}

extension MobileStore {
    /// The editor for a new bot, starting with an avatar that no bot on this server has.
    func newBotDraft(id: String = UUID().uuidString.lowercased()) -> BotEditorDraft {
        BotEditorDraft(newBot: id, besides: bots.map { avatar(of: $0).look })
    }

    /// Saves what the person changed, one step at a time: the bot or its name, then its avatar. `step` gets the draft
    /// after each, so when a later step fails, saving again does not repeat what the server already took.
    func save(_ draft: BotEditorDraft, in connection: UUID, step: (BotEditorDraft) -> Void) async throws {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable(L10n.tr("Not connected to server."))
        }
        var draft = draft
        if let bot = draft.bot {
            if draft.renames {
                do {
                    let saved = try await api.renameBot(bot, to: draft.cleanName)
                    if connection == connectionID { applyBotName(botID: saved.id, name: saved.name, revision: saved.revision) }
                    draft.answered(saved)
                } catch let conflict as WorkspaceAPI.BotConflict {
                    // The person sees the server's name and decides: the next save is based on it.
                    if conflict.removed != true, let serverBot = conflict.bot {
                        if connection == connectionID {
                            applyBotName(botID: serverBot.id, name: serverBot.name, revision: serverBot.revision)
                        }
                        draft.answered(serverBot)
                        step(draft)
                    }
                    throw conflict
                }
                step(draft)
            }
        } else {
            let directory = try await api.createBot(id: draft.id, name: draft.cleanName)
            guard let bot = directory.bots.first(where: { $0.id.caseInsensitiveCompare(draft.id) == .orderedSame }) else {
                throw WorkspaceAPI.Failure.undecodable
            }
            if connection == connectionID { applyDirectory(directory) }
            draft.registered(bot)
            step(draft)
        }
        if draft.changesAvatar, let mark = draft.mark {
            let layout = try await api.setAvatar(mark, bot: draft.id)
            if connection == connectionID { applyLayout(layout) }
            draft.avatarStored()
            step(draft)
        }
    }
}

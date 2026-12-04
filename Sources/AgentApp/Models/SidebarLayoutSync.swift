import Foundation

/// The sidebar arrangement as a workspace keeps it (`GET/PUT /api/app/layout`) for SwarmHub for iPhone: pins,
/// sections and each bot's look, keyed by the server's bot ids. Only the bots registered on that server appear;
/// groups and other servers' bots stay on this Mac.
struct ServerSidebarLayout: Codable, Equatable, Sendable {
    struct Section: Codable, Equatable, Sendable {
        var id: String
        var name: String
        var collapsed: Bool
        var bots: [String]

        init(id: String, name: String, collapsed: Bool, bots: [String]) {
            self.id = id; self.name = name; self.collapsed = collapsed; self.bots = bots
        }

        enum CodingKeys: String, CodingKey { case id, name, collapsed, bots }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(String.self, forKey: .id)
            name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
            collapsed = try c.decodeIfPresent(Bool.self, forKey: .collapsed) ?? false
            bots = try c.decodeIfPresent([String].self, forKey: .bots) ?? []
        }
    }

    /// A bot's look as `Bot` holds it: the classic avatar, the mark words (nil for the classic avatar), the accent colour
    /// and, for a Grok import, the id its look derives from (`Bot.avatarSeed`; absent when it is the bot's own id).
    struct Look: Codable, Equatable, Sendable {
        var avatarName: String?
        var avatarMark: AvatarMark?
        var colour: String?
        var avatarSeed: String?

        init(avatarName: String?, avatarMark: AvatarMark?, colour: String?, avatarSeed: String? = nil) {
            self.avatarName = avatarName; self.avatarMark = avatarMark; self.colour = colour; self.avatarSeed = avatarSeed
        }

        init(bot: Bot) {
            self.init(avatarName: bot.avatarName.rawValue, avatarMark: bot.avatarMark, colour: bot.accentColor, avatarSeed: bot.grokSourceID)
        }

        enum CodingKeys: String, CodingKey { case avatarName = "avatar_name", avatarMark = "avatar_mark", colour, avatarSeed = "avatar_seed" }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            avatarName = try c.decodeIfPresent(String.self, forKey: .avatarName)
            avatarMark = try? c.decodeIfPresent(AvatarMark.self, forKey: .avatarMark)
            colour = try c.decodeIfPresent(String.self, forKey: .colour)
            avatarSeed = try? c.decodeIfPresent(String.self, forKey: .avatarSeed)
        }
        func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: CodingKeys.self)
            try c.encode(avatarName, forKey: .avatarName)
            try c.encode(avatarMark, forKey: .avatarMark)
            try c.encode(colour, forKey: .colour)
            try c.encodeIfPresent(avatarSeed, forKey: .avatarSeed)
        }
    }

    var pinned: [String] = []
    var sections: [Section] = []
    var unsectionedCollapsed = false
    var bots: [String: Look] = [:]

    init(pinned: [String] = [], sections: [Section] = [], unsectionedCollapsed: Bool = false, bots: [String: Look] = [:]) {
        self.pinned = pinned; self.sections = sections; self.unsectionedCollapsed = unsectionedCollapsed; self.bots = bots
    }

    enum CodingKeys: String, CodingKey { case pinned, sections, unsectionedCollapsed = "unsectioned_collapsed", bots }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        pinned = try c.decodeIfPresent([String].self, forKey: .pinned) ?? []
        sections = try c.decodeIfPresent([Section].self, forKey: .sections) ?? []
        unsectionedCollapsed = try c.decodeIfPresent(Bool.self, forKey: .unsectionedCollapsed) ?? false
        bots = try c.decodeIfPresent([String: Look].self, forKey: .bots) ?? [:]
    }
}

/// The rules for keeping a Mac's sidebar and a workspace's copy together, free of the store so they can be tested.
/// Every write names the revision it was based on; the workspace refuses one based on an older copy, and the Mac
/// then applies its own change again on the newer copy (`rebase`) instead of overwriting it.
enum SidebarLayoutSync {
    /// What the workspace answered: its revision and layout (nil while it has none).
    struct Stored: Equatable, Sendable {
        var revision: Int
        var layout: ServerSidebarLayout?
    }

    /// The copy this Mac last wrote or took, and its revision: the base of the next write.
    struct Synced: Codable, Equatable, Sendable {
        var revision: Int
        var layout: ServerSidebarLayout
    }

    enum Step: Equatable {
        case none
        /// Take the server's layout into the sidebar.
        case adopt(ServerSidebarLayout, revision: Int)
        /// Write this Mac's layout on `base`.
        case push(ServerSidebarLayout, base: Int)
        /// This Mac's change applied to a newer server copy: take it into the sidebar, then write it on `base`.
        case rebase(ServerSidebarLayout, base: Int)
    }

    static func key(_ id: UUID) -> String { id.uuidString.lowercased() }

    /// The layout for one server. `server` is this Mac's bots on it; entries for bots only another Mac knows are
    /// carried over from `foreign` (the server's copy) so writing never drops them. The server's order is kept: this
    /// Mac's bots fill the places the server gives them, in this Mac's order, and only bots new to the server go at the
    /// end, so two Macs exporting the same copy write the same thing and neither rewrites the other's order.
    static func export(_ org: SidebarOrganisation, server: Set<UUID>, looks: [UUID: ServerSidebarLayout.Look],
                       foreign: ServerSidebarLayout? = nil) -> ServerSidebarLayout {
        let known = Set(server.map(key))
        let isMine = { (id: String) in known.contains(id.lowercased()) }
        var pinned = merge(org.pinned.filter(server.contains).map(key), into: foreign?.pinned, isMine: isMine)
        // Over the cap: a pin the server already has is never dropped (it may be another Mac's). This Mac's pins
        // the server doesn't have yet stay pinned here only (`adopt` keeps them while the server's pins are full).
        let held = Set((foreign?.pinned ?? []).map { $0.lowercased() })
        while pinned.count > SidebarOrganisation.maxPinned, let last = pinned.lastIndex(where: { !held.contains($0.lowercased()) }) {
            pinned.remove(at: last)
        }
        pinned = Array(pinned.prefix(SidebarOrganisation.maxPinned))
        let sections = org.sections.map { section in
            let theirs = foreign?.sections.first { $0.id.caseInsensitiveCompare(section.id.uuidString) == .orderedSame }
            let bots = merge(section.chats.filter(server.contains).map(key), into: theirs?.bots ?? [], isMine: isMine)
            return ServerSidebarLayout.Section(id: section.id.uuidString, name: section.name, collapsed: section.collapsed, bots: bots)
        }
        var styles = Dictionary(uniqueKeysWithValues: looks.filter { server.contains($0.key) }.map { (key($0.key), $0.value) })
        for (id, look) in foreign?.bots ?? [:] where !isMine(id) { styles[id] = look }
        return ServerSidebarLayout(pinned: pinned, sections: sections, unsectionedCollapsed: org.unsectionedCollapsed, bots: styles)
    }

    /// `theirs` with this Mac's entries replaced by `mine`: another Mac's ids stay where they are, the places this
    /// Mac's ids held go to those it still lists (in its order), and the rest of `mine` follows at the end.
    static func merge(_ mine: [String], into theirs: [String]?, isMine: (String) -> Bool) -> [String] {
        guard let given = theirs else { return mine }
        let wanted = Set(mine.map { $0.lowercased() })
        var seen = Set<String>()
        let theirs = given.filter { seen.insert($0.lowercased()).inserted }
        let held = Set(theirs.map { $0.lowercased() })
        var slots = mine.filter { held.contains($0.lowercased()) }[...]
        var result: [String] = []
        for id in theirs {
            if !isMine(id) { result.append(id) }
            else if wanted.contains(id.lowercased()), let next = slots.popFirst() { result.append(next) }
        }
        return result + mine.filter { !held.contains($0.lowercased()) }
    }

    /// The server's arrangement taken into the sidebar. `ids` maps the server's bot ids to this Mac's bots on it;
    /// everything else (groups, other servers' bots) keeps its pin slot and its section, and so does a bot of this
    /// Mac the server copy never mentions (a second Mac's first sync, or two Macs racing): the next write adds it.
    /// A section of this Mac that the server has under another id but the same name is that section.
    static func adopt(_ layout: ServerSidebarLayout, into org: SidebarOrganisation, ids: [String: UUID]) -> SidebarOrganisation {
        let server = Set(ids.values)
        let mentioned = Set((layout.pinned + layout.sections.flatMap(\.bots) + Array(layout.bots.keys)).map { $0.lowercased() })
        let unheard = Set(ids.filter { !mentioned.contains($0.key.lowercased()) }.map(\.value))
        let kept = { (chat: UUID) in !server.contains(chat) || unheard.contains(chat) }
        var result = org
        // Pins: the server's, in its order, in the slots this Mac's pins of that server's bots held.
        var incoming = layout.pinned.compactMap { ids[$0.lowercased()] }.reduce(into: [UUID]()) { if !$0.contains($1) { $0.append($1) } }
        // While the server's pins are full, a pin of this Mac's it doesn't have did not fit there; it stays here.
        let full = layout.pinned.count >= SidebarOrganisation.maxPinned
        var pinned: [UUID] = []
        for chat in org.pinned {
            if kept(chat) || (full && !incoming.contains(chat) && !layout.pinned.contains { $0.lowercased() == key(chat) }) { pinned.append(chat) }
            else if !incoming.isEmpty { pinned.append(incoming.removeFirst()) }
        }
        pinned += incoming
        result.pinned = Array(pinned.prefix(SidebarOrganisation.maxPinned))
        // Sections: the server's, in its order, each keeping this Mac's own members; then a local section that
        // still holds something only this Mac has.
        let remoteIDs = Set(layout.sections.compactMap { UUID(uuidString: $0.id) })
        var claimed = Set<UUID>()
        var placed = Set<UUID>()
        var sections: [SidebarSection] = []
        for remote in layout.sections {
            guard let id = UUID(uuidString: remote.id), !sections.contains(where: { $0.id == id }) else { continue }
            let local = org.section(id) ?? org.sections.first {
                !remoteIDs.contains($0.id) && !claimed.contains($0.id) && $0.name.caseInsensitiveCompare(remote.name) == .orderedSame
            }
            if let local { claimed.insert(local.id) }
            let own = local?.chats.filter(kept) ?? []
            let bots = remote.bots.compactMap { ids[$0.lowercased()] }.filter { placed.insert($0).inserted }
            sections.append(SidebarSection(id: id, name: remote.name, collapsed: remote.collapsed, chats: own + bots))
        }
        for local in org.sections where !claimed.contains(local.id) && !sections.contains(where: { $0.id == local.id }) {
            let own = local.chats.filter(kept)
            if !own.isEmpty { sections.append(SidebarSection(id: local.id, name: local.name, collapsed: local.collapsed, chats: own)) }
        }
        result.sections = sections
        result.unsectionedCollapsed = layout.unsectionedCollapsed
        return result
    }

    /// This Mac's change (`mine` against `base`, the copy it was made on) applied to a newer server copy: whatever
    /// this Mac changed wins, everything else is the server's.
    static func rebase(mine: ServerSidebarLayout, base: ServerSidebarLayout, theirs: ServerSidebarLayout) -> ServerSidebarLayout {
        func pick<T: Equatable>(_ mine: T, _ base: T, _ theirs: T) -> T { mine != base ? mine : theirs }
        var result = theirs
        result.pinned = mergePins(mine: mine.pinned, base: base.pinned, theirs: theirs.pinned)
        result.unsectionedCollapsed = pick(mine.unsectionedCollapsed, base.unsectionedCollapsed, theirs.unsectionedCollapsed)

        // Which sections, in which order.
        let baseIDs = base.sections.map(\.id), mineIDs = mine.sections.map(\.id), theirIDs = theirs.sections.map(\.id)
        var order: [String]
        if mineIDs != baseIDs {
            let deletedThere = Set(baseIDs).subtracting(theirIDs)
            order = mineIDs.filter { !deletedThere.contains($0) || !baseIDs.contains($0) }
            order += theirIDs.filter { !order.contains($0) && !baseIDs.contains($0) }
        } else {
            order = theirIDs
        }
        func section(_ id: String, in layout: ServerSidebarLayout) -> ServerSidebarLayout.Section? { layout.sections.first { $0.id == id } }
        var sections: [ServerSidebarLayout.Section] = order.compactMap { id in
            let m = section(id, in: mine), b = section(id, in: base), t = section(id, in: theirs)
            guard var out = t ?? m else { return nil }
            if let m, let b, let t {
                out.name = pick(m.name, b.name, t.name)
                out.collapsed = pick(m.collapsed, b.collapsed, t.collapsed)
            } else if let m, t != nil {
                out.name = m.name; out.collapsed = m.collapsed
            }
            out.bots = []
            return out
        }
        // Which section each bot is in: where this Mac put it if it moved it, else where the server has it.
        func home(_ layout: ServerSidebarLayout) -> [String: String] {
            var homes: [String: String] = [:]
            for section in layout.sections { for bot in section.bots where homes[bot] == nil { homes[bot] = section.id } }
            return homes
        }
        let mineHome = home(mine), baseHome = home(base), theirHome = home(theirs)
        var everyone: [String] = []
        for layout in [theirs, mine] { for s in layout.sections { for bot in s.bots where !everyone.contains(bot) { everyone.append(bot) } } }
        for bot in everyone {
            let target = mineHome[bot] != baseHome[bot] ? mineHome[bot] : theirHome[bot]
            if let target, let index = sections.firstIndex(where: { $0.id == target }) { sections[index].bots.append(bot) }
        }
        result.sections = sections

        var looks = theirs.bots
        for id in Set(mine.bots.keys).union(base.bots.keys) where mine.bots[id] != base.bots[id] { looks[id] = mine.bots[id] }
        result.bots = looks
        return result
    }

    /// Pins merged bot by bot against the copy both were made on: pinned on either side is in, unpinned on either
    /// side is out. The server's order, with this Mac's new pins after the pin it put them after. Over the cap, this
    /// Mac's new pins give way.
    static func mergePins(mine: [String], base: [String], theirs: [String]) -> [String] {
        let baseSet = Set(base), mineSet = Set(mine)
        let removedHere = baseSet.subtracting(mineSet)
        var result = theirs.filter { !removedHere.contains($0) }
        var added: [String] = []
        for (index, id) in mine.enumerated() where !baseSet.contains(id) && !result.contains(id) {
            let after = mine[..<index].last { result.contains($0) }
            let at = after.flatMap { result.firstIndex(of: $0) }.map { $0 + 1 } ?? 0
            result.insert(id, at: at)
            added.append(id)
        }
        while result.count > SidebarOrganisation.maxPinned, let last = added.popLast() { result.removeAll { $0 == last } }
        return Array(result.prefix(SidebarOrganisation.maxPinned))
    }

    /// One sync round: what to do with the server's answer, given this Mac's layout now and the copy it last synced.
    static func decide(local: ServerSidebarLayout, synced: Synced?, server: Stored) -> Step {
        guard let synced else {
            if let layout = server.layout, server.revision > 0 { return .adopt(layout, revision: server.revision) }
            return local == ServerSidebarLayout() ? .none : .push(local, base: server.revision)
        }
        if server.revision == synced.revision {
            return local == synced.layout ? .none : .push(local, base: server.revision)
        }
        guard server.revision > synced.revision, let theirs = server.layout else {
            // The server lost what it had (a restored or new journal): it gets this Mac's copy.
            return .push(local, base: server.revision)
        }
        if local == synced.layout { return .adopt(theirs, revision: server.revision) }
        return .rebase(rebase(mine: local, base: synced.layout, theirs: theirs), base: server.revision)
    }

    /// The request body for a write: the known fields over the stored copy's JSON, so fields a later app added stay.
    static func body(_ layout: ServerSidebarLayout, keeping raw: Data?) throws -> Data {
        var object = raw.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        let known = try JSONSerialization.jsonObject(with: JSONEncoder().encode(layout)) as? [String: Any] ?? [:]
        for (key, value) in known { object[key] = value }
        if var sections = object["sections"] as? [[String: Any]], let old = (raw.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] })?["sections"] as? [[String: Any]] {
            // A section keeps the fields a later app gave it.
            for index in sections.indices {
                guard let id = sections[index]["id"] as? String, let before = old.first(where: { ($0["id"] as? String) == id }) else { continue }
                sections[index] = before.merging(sections[index]) { $1 }
            }
            object["sections"] = sections
        }
        return try JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])
    }
}

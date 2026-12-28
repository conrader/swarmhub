import Foundation

/// Keeps each workspace's copy of the sidebar layout (`GET/PUT /api/app/layout`) in step with this Mac, so SwarmHub
/// for iPhone shows the same pins, sections and avatars. The rules are in `SidebarLayoutSync`; this reads, writes
/// and takes in. A workspace without the route keeps today's behaviour: the layout stays on this Mac, no error.
extension AppStore {
    private struct StoredAnswer: Decodable {
        let revision: Int
    }

    private func sidebarLayoutSyncedKey(_ server: HerdrServer) -> String { "sidebarLayoutSynced.\(server.id)" }

    func sidebarLayoutSynced(on server: HerdrServer) -> SidebarLayoutSync.Synced? {
        defaults.data(forKey: sidebarLayoutSyncedKey(server)).flatMap { try? JSONDecoder().decode(SidebarLayoutSync.Synced.self, from: $0) }
    }

    private func setSidebarLayoutSynced(_ synced: SidebarLayoutSync.Synced, on server: HerdrServer) {
        if let data = try? JSONEncoder().encode(synced) { defaults.set(data, forKey: sidebarLayoutSyncedKey(server)) }
    }

    /// This Mac's bots on the server whose arrangement is shared: not samples, not read-only archives.
    private func layoutBots(on server: HerdrServer) -> [Bot] {
        herdrBots(on: server).filter { !$0.isDemo && !$0.isReadOnlyArchive && $0.sampleProfile == nil }
    }

    func localSidebarLayout(on server: HerdrServer, foreign: ServerSidebarLayout?) -> ServerSidebarLayout {
        let bots = layoutBots(on: server)
        let looks = Dictionary(uniqueKeysWithValues: bots.map { ($0.id, ServerSidebarLayout.Look(bot: $0)) })
        return SidebarLayoutSync.export(sidebar, server: Set(bots.map(\.id)), looks: looks, foreign: foreign)
    }

    /// The server's arrangement and looks taken into the sidebar and the bots.
    func applyServerSidebarLayout(_ layout: ServerSidebarLayout, from server: HerdrServer) {
        let bots = layoutBots(on: server)
        let ids = Dictionary(uniqueKeysWithValues: bots.map { (SidebarLayoutSync.key($0.id), $0.id) })
        var changed = false
        let next = SidebarLayoutSync.adopt(layout, into: sidebar, ids: ids)
        if next != sidebar { sidebar = next; changed = true }
        for bot in bots {
            if let look = layout.bots[SidebarLayoutSync.key(bot.id)], apply(look, to: bot) { changed = true }
        }
        if changed { save() }
    }

    /// Whether the look changed anything.
    private func apply(_ look: ServerSidebarLayout.Look, to bot: Bot) -> Bool {
        var changed = false
        let name = look.avatarName.flatMap(BotAvatarName.init(rawValue:)) ?? bot.avatarName
        if bot.avatarName != name { bot.avatarName = name; changed = true }
        if bot.avatarMark != look.avatarMark { bot.avatarMark = look.avatarMark; changed = true }
        if bot.accentColor != look.colour { bot.accentColor = look.colour; changed = true }
        return changed
    }

    /// A bot imported from the server gets an avatar here before the server's layout is read. When another Mac already
    /// gave it one, that one is taken, so this Mac's is not written over it as if the person had changed it.
    private func settleImportedAvatars(with layout: ServerSidebarLayout?, on server: HerdrServer) {
        guard !unsettledAvatars.isEmpty, let layout else { return }
        var changed = false
        for bot in layoutBots(on: server) where unsettledAvatars.contains(bot.id) {
            guard let look = layout.bots[SidebarLayoutSync.key(bot.id)] else { continue }
            unsettledAvatars.remove(bot.id)
            if apply(look, to: bot) { changed = true }
        }
        if changed { save() }
    }

    /// Soon after a pin, section or fold changes here: write it to every workspace.
    func sidebarLayoutChanged() {
        guard launchWorkEnabled else { return }
        Task { [weak self] in
            guard let servers = self?.herdrServers else { return }
            for server in servers { await self?.syncSidebarLayout(server) }
        }
    }

    /// One round: read the server's copy, then take it, write this Mac's, or apply this Mac's change on the newer
    /// copy and write that. A refused write (another Mac wrote first) starts the round again, at most three times.
    func syncSidebarLayout(_ server: HerdrServer) async {
        guard persistenceEnabled, storeRestoreOffer == nil, !showsSampleTeam else { return }
        if let until = sidebarLayoutUnsupported[server.id], now() < until { return }
        guard !layoutBots(on: server).isEmpty || sidebarLayoutSynced(on: server) != nil,
              sidebarLayoutSyncing.insert(server.id).inserted, let client = try? herdrClient(for: server) else { return }
        defer { sidebarLayoutSyncing.remove(server.id) }
        for _ in 0..<3 {
            guard let read = try? await client.raw(client.request("/api/app/layout", method: "GET", body: nil)) else { return }
            if read.status == 404 { sidebarLayoutUnsupported[server.id] = now().addingTimeInterval(600); return }
            guard read.status == 200, let object = try? JSONSerialization.jsonObject(with: read.data) as? [String: Any],
                  let revision = object["revision"] as? Int else { return }
            let raw = (object["layout"] as? [String: Any]).flatMap { try? JSONSerialization.data(withJSONObject: $0) }
            let stored = SidebarLayoutSync.Stored(revision: revision, layout: raw.flatMap { try? JSONDecoder().decode(ServerSidebarLayout.self, from: $0) })
            settleImportedAvatars(with: stored.layout, on: server)
            // This Mac's layout over the copy it last synced, so a difference is a change made here, never just
            // what another Mac wrote since.
            let synced = sidebarLayoutSynced(on: server)
            let local = localSidebarLayout(on: server, foreign: synced?.layout)
            let write: (ServerSidebarLayout, Int)
            switch SidebarLayoutSync.decide(local: local, synced: synced, server: stored) {
            case .none:
                return
            case .adopt(let layout, let revision):
                applyServerSidebarLayout(layout, from: server)
                setSidebarLayoutSynced(.init(revision: revision, layout: layout), on: server)
                // Exported again, the copy just taken comes back as it is unless this Mac adds something to it (its
                // own bots' looks, pins and sections the copy never mentioned): then that is written, once.
                let mine = localSidebarLayout(on: server, foreign: layout)
                if mine == layout { return }
                write = (mine, revision)
            case .push(let layout, let base):
                write = (layout, base)
            case .rebase(let layout, let base):
                applyServerSidebarLayout(layout, from: server)
                write = (localSidebarLayout(on: server, foreign: layout), base)
            }
            guard let body = try? SidebarLayoutSync.body(write.0, keeping: raw),
                  let wrapped = try? JSONSerialization.data(withJSONObject: ["base_revision": write.1, "layout": JSONSerialization.jsonObject(with: body)]),
                  let request = try? client.request("/api/app/layout", method: "PUT", body: wrapped),
                  let answer = try? await client.raw(request) else { return }
            switch answer.status {
            case 200:
                guard let saved = try? JSONDecoder().decode(StoredAnswer.self, from: answer.data) else { return }
                setSidebarLayoutSynced(.init(revision: saved.revision, layout: write.0), on: server)
                unsettledAvatars.subtract(layoutBots(on: server).map(\.id))
                return
            case 409:
                continue
            case 404:
                sidebarLayoutUnsupported[server.id] = now().addingTimeInterval(600)
                return
            default:
                return
            }
        }
    }
}

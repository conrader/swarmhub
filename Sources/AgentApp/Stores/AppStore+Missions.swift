import Foundation

/// The mission window that is open: whose mission, and the direction typed with `/mission`.
struct MissionEditorRequest: Identifiable, Equatable {
    let bot: UUID
    var draft: String = ""
    var id: UUID { bot }
}

/// Missions: a standing direction the workspace keeps a bot working on in cycles (`bots/missions.rs`). The
/// server runs them; the app shows them, lets the person set, change and clear them, and gives a new
/// bot the mission it was created with.
extension AppStore {
    static let pendingMissionsKey = "herdrPendingMissions"

    /// The bot's live (active) mission.
    func liveMission(for bot: Bot) -> HerdrClient.ServerMission? {
        herdrMissions[bot.id].flatMap { $0.isLive ? $0 : nil }
    }

    func sleepingWithActiveMission(_ bot: Bot) -> Bool {
        isSleeping(bot) && liveMission(for: bot)?.state == "active"
    }

    /// A bot of a workspace that keeps missions.
    func offersMissions(_ bot: Bot) -> Bool {
        bot.backend == .herdr && !bot.isReadOnlyArchive && !bot.isDemo && bot.sampleProfile == nil
            && missionServers.contains(herdrServer(for: bot).id)
    }

    /// Every bot's newest mission came with the feed the app already reads.
    func applyServerMissions(_ missions: [HerdrClient.ServerMission], server: HerdrServer) {
        if !missionServers.contains(server.id) { missionServers.insert(server.id) }
        let here = Set(bots.filter { $0.backend == .herdr && herdrServer(for: $0) == server }.map(\.id))
        var known = herdrMissions, seen = Set<UUID>()
        for item in missions {
            guard let id = UUID(uuidString: item.bot), here.contains(id) else { continue }
            known[id] = item
            seen.insert(id)
        }
        for id in here.subtracting(seen) { known[id] = nil }
        if known != herdrMissions { herdrMissions = known }
        deliverPendingMissions(on: server)
    }

    /// `/mission` in a bot's chat opens its mission window, with what was typed as the direction.
    func openMission(_ draft: String, in conversation: any Conversation) -> String? {
        guard let bot = conversation as? Bot else { return "A mission belongs to one bot. Open that bot’s own chat." }
        guard bot.backend == .herdr, !bot.isReadOnlyArchive, !bot.isDemo, bot.sampleProfile == nil else {
            return "Missions need a workspace bot."
        }
        guard missionServers.contains(herdrServer(for: bot).id) else {
            return "This server does not keep missions yet. Update the workspace server, then try again."
        }
        missionEditor = MissionEditorRequest(bot: bot.id, draft: draft)
        return nil
    }

    // MARK: A new bot's mission

    struct PendingMission: Codable {
        let objective: String
        var chief: UUID?
        var reason: String?

        var creationReason: String {
            reason ?? "The main bot included this mission when it created the bot and gave no separate reason."
        }
    }

    var pendingMissions: [String: PendingMission] {
        get {
            if let data = defaults.data(forKey: Self.pendingMissionsKey),
               let pending = try? PropertyListDecoder().decode([String: PendingMission].self, from: data) {
                return pending
            }
            let legacy = defaults.dictionary(forKey: Self.pendingMissionsKey) as? [String: String] ?? [:]
            return legacy.mapValues { PendingMission(objective: $0) }
        }
        set {
            if newValue.isEmpty { defaults.removeObject(forKey: Self.pendingMissionsKey) }
            else if let data = try? PropertyListEncoder().encode(newValue) { defaults.set(data, forKey: Self.pendingMissionsKey) }
        }
    }

    /// A new bot starts with its mission. It is set on the server once the bot is registered there.
    func plantMission(_ text: String?, for bot: Bot, chief: UUID? = nil, reason: String? = nil) {
        let mission = String((text ?? "").trimmingCharacters(in: .whitespacesAndNewlines).prefix(MissionCopy.objectiveLimit))
        guard !mission.isEmpty, bot.backend == .herdr else { return }
        pendingMissions[bot.id.uuidString.lowercased()] = PendingMission(objective: mission, chief: chief, reason: reason)
    }

    private func dropPendingMission(_ id: String) {
        pendingMissions[id] = nil
    }

    func deliverPendingMissions(on server: HerdrServer) {
        for (id, pending) in pendingMissions where !missionDeliveries.contains(id) {
            guard let uuid = UUID(uuidString: id), let bot = bots.first(where: { $0.id == uuid }) else {
                // The bot is gone, and so is the mission it would have had.
                dropPendingMission(id)
                continue
            }
            guard bot.backend == .herdr, herdrServer(for: bot) == server else { continue }
            missionDeliveries.insert(id)
            Task {
                defer { missionDeliveries.remove(id) }
                do {
                    _ = try await ensureTeam(server)
                    let client = try herdrClient(for: server)
                    // A bot that got a mission meanwhile keeps it.
                    if let chief = pending.chief {
                        herdrMissions[uuid] = try await client.plantChiefMission(pending.objective, chief: chief, reason: pending.creationReason, for: uuid)
                    } else if try await client.mission(for: uuid).mission?.isLive != true,
                       let set = try await client.setMission(pending.objective, intervalSeconds: nil, dailyBudgetUSD: nil, for: uuid) {
                        herdrMissions[uuid] = set
                    }
                    dropPendingMission(id)
                } catch HerdrClient.Failure.http(422, _) {
                    // The server will never take this text.
                    dropPendingMission(id)
                } catch {}
            }
        }
    }

    // MARK: What the person does

    /// Sets or changes the bot's mission. Returns what went wrong in words, or nil.
    func saveMission(in bot: Bot, form: MissionForm) async -> String? {
        let server = herdrServer(for: bot)
        do {
            _ = try await ensureTeam(server)
            let client = try herdrClient(for: server)
            let page = try await client.mission(for: bot.id)
            let latest = page.mission.flatMap { $0.isLive ? $0 : nil }
            guard !form.conflicts(with: latest) else {
                return "The mission changed while you were editing. Review your edits before saving again."
            }
            var verified = form
            verified.isMainBot = createsHerdrBots(bot)
            verified.baseline = latest
            let direction = verified.objective.trimmingCharacters(in: .whitespacesAndNewlines)
            if direction.isEmpty {
                guard latest != nil else { return "Check the mission direction and daily budget." }
                let cleared: HerdrClient.ServerMission?
                do {
                    cleared = try await client.setMission("", intervalSeconds: nil, dailyBudgetUSD: nil, for: bot.id)
                } catch HerdrClient.Failure.http(422, _) {
                    cleared = try await client.changeMission(.stop, for: bot.id)
                }
                herdrMissions[bot.id] = cleared
                return nil
            }
            guard direction.count <= MissionCopy.objectiveLimit,
                  let amount = MissionCopy.budget(verified.budget) else { return "Check the mission direction and daily budget." }
            let wakeMode = latest == nil ? verified.wakeMode : verified.editedWakeMode
            let set = try await client.setMission(direction, intervalSeconds: verified.editedRhythm,
                dailyBudgetUSD: verified.editedBudget == nil ? nil : amount,
                noBudget: verified.editedBudget != nil && amount == nil,
                wakeMode: wakeMode, for: bot.id)
            if let set { herdrMissions[bot.id] = set }
            return nil
        } catch { return Self.missionFailure(error) }
    }

    func heartbeat(of bot: Bot) -> HeartbeatSetting {
        HeartbeatSetting(mission: herdrMissions[bot.id], isMainBot: createsHerdrBots(bot),
                         isSleeping: isSleeping(bot), takesInitiative: takesInitiative(bot))
    }

    /// Changes only when the bot wakes itself. Returns what went wrong in words, or nil.
    func saveHeartbeat(on: Bool, intervalSeconds: Int, in bot: Bot) async -> String? {
        let server = herdrServer(for: bot)
        do {
            _ = try await ensureTeam(server)
            if let set = try await herdrClient(for: server).setHeartbeat(on: on, intervalSeconds: intervalSeconds, for: bot.id) {
                herdrMissions[bot.id] = set
            }
            return nil
        } catch { return Self.missionFailure(error) }
    }

    func changeMission(_ action: HerdrClient.MissionAction, in bot: Bot) async -> String? {
        do {
            let changed = try await herdrClient(for: herdrServer(for: bot)).changeMission(action, for: bot.id)
            if let changed { herdrMissions[bot.id] = changed }
            return nil
        } catch { return Self.missionFailure(error) }
    }

    /// The mission with the end of its journal, newest last.
    func loadMission(in bot: Bot) async -> HerdrClient.MissionPage? {
        guard let page = try? await herdrClient(for: herdrServer(for: bot)).mission(for: bot.id) else { return nil }
        if herdrMissions[bot.id] != page.mission { herdrMissions[bot.id] = page.mission }
        return page
    }

    func noteMission(_ text: String, in bot: Bot) async -> String? {
        do {
            try await herdrClient(for: herdrServer(for: bot)).noteMission(text, for: bot.id)
            return nil
        } catch { return Self.missionFailure(error) }
    }

    static func missionFailure(_ error: Error) -> String {
        if case HerdrClient.Failure.http(404, _) = error {
            return "This server does not keep missions yet. Update the workspace server, then try again."
        }
        if case HerdrClient.Failure.http(_, let reason) = error, !reason.isEmpty { return reason }
        return error.localizedDescription
    }
}

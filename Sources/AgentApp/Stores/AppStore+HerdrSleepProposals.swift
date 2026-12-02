import Foundation

extension AppStore {
    struct PendingHerdrSleep: Identifiable {
        let id: String
        let manager: Bot
        let server: HerdrServer
        let request: HerdrSleepRequest
        let targets: [Bot]
        var names: String { targets.map(\.name).joined(separator: ", ") }
    }

    struct HerdrSleepRecord: Codable, Identifiable {
        struct Change: Codable {
            let bot: UUID
            let name: String
            let wasSleeping: Bool
        }
        let id: String
        let manager: UUID
        let server: HerdrServer
        let sleeping: Bool
        let at: Date
        let fromInbox: Bool
        var expiresAt: Date { at.addingTimeInterval(600) }
        var changes: [Change]
        var error: String?
        var names: String { changes.map(\.name).joined(separator: ", ") }
    }

    private var sleepRecords: [HerdrSleepRecord] {
        get {
            let records = defaults.data(forKey: "herdrSleepRecords").flatMap { try? JSONDecoder().decode([HerdrSleepRecord].self, from: $0) }
            return (records ?? []).filter { $0.expiresAt > now() }
        }
        set {
            defaults.set(try? JSONEncoder().encode(Array(newValue.suffix(24))), forKey: "herdrSleepRecords")
            objectWillChange.send()
        }
    }

    func pruneExpiredSleepRecords() {
        // Reading drops expired confirmations. Writing removes them from disk and refreshes the cards.
        let current = sleepRecords
        sleepRecords = current
    }

    func herdrSleepRecords(for manager: Bot) -> [HerdrSleepRecord] {
        guard createsHerdrBots(manager), supportsSleep(manager) else { return [] }
        return sleepRecords.filter { $0.manager == manager.id && $0.server == herdrServer(for: manager) && applyingSleepOffers[$0.id] == nil }
    }

    func pendingHerdrSleepRequests(for manager: Bot) -> [PendingHerdrSleep] {
        guard createsHerdrBots(manager), supportsSleep(manager), isIdle(manager),
              let reply = manager.messages.last(where: { $0.role == .assistant && $0.presentation == .text }),
              !reply.isStreaming, reply.turnState == nil || reply.turnState == .finished else { return [] }
        let text = TurnReplyText.complete(reply, in: manager)
        guard text.contains(HerdrSleepRequest.op) else { return [] }
        let server = herdrServer(for: manager)
        let peers = herdrBots(on: server).filter { $0 !== manager && supportsSleep($0) }
        let handled = Set(defaults.stringArray(forKey: Self.herdrHandledRequestsKey) ?? [])
        return HerdrSleepRequest.requests(in: text).enumerated().compactMap { index, request in
            let id = "\(reply.id.uuidString.lowercased())#\(HerdrSleepRequest.op)#\(index)"
            if let applying = applyingSleepOffers[id] { return applying }
            guard !handled.contains(id) else { return nil }
            let targets = request.bots.compactMap { name -> Bot? in
                let matches = peers.filter { $0.name.caseInsensitiveCompare(name) == .orderedSame }
                guard name.caseInsensitiveCompare(manager.name) != .orderedSame, matches.count == 1, let bot = matches.first,
                      !sleepChanges.contains(bot.id), isSleeping(bot) != request.sleeping else { return nil }
                return bot
            }
            return targets.isEmpty ? nil : PendingHerdrSleep(id: id, manager: manager, server: server, request: request, targets: targets)
        }
    }

    func dismissHerdrSleep(_ pending: PendingHerdrSleep, inInbox: Bool = false) {
        guard applyingSleepOffers[pending.id] == nil,
              pendingHerdrSleepRequests(for: pending.manager).contains(where: { $0.id == pending.id }) else { return }
        if inInbox {
            recordInboxDecision(for: pending.manager, server: herdrServer(for: pending.manager), subject: pending.names,
                                outcome: pending.request.sleeping ? "Sleep suggestion dismissed" : "Wake suggestion dismissed")
        }
        markHerdrRequestHandled(pending.id)
    }

    /// Re-resolve the displayed IDs on click. Only confirmed writes belong in Undo.
    func acceptHerdrSleep(_ pending: PendingHerdrSleep, manager: Bot, inInbox: Bool = false) async -> String? {
        guard let current = pendingHerdrSleepRequests(for: manager).first(where: { $0.id == pending.id }),
              current.request == pending.request, current.server == pending.server, current.manager === pending.manager,
              applyingSleepOffers[pending.id] == nil else { return nil }
        applyingSleepOffers[pending.id] = current
        defer { applyingSleepOffers.removeValue(forKey: pending.id) }
        let server = herdrServer(for: manager)
        let sleeping = current.request.sleeping
        var record = HerdrSleepRecord(id: pending.id, manager: manager.id, server: server, sleeping: sleeping,
                                      at: now(), fromInbox: inInbox, changes: [])
        var failures: [String] = []
        for bot in current.targets where pending.targets.contains(bot) {
            guard createsHerdrBots(manager), supportsSleep(manager), herdrServer(for: manager) == server,
                  bots.contains(bot), herdrServer(for: bot) == server,
                  let change = startSleepChange(sleeping, for: bot) else { continue }
            do {
                try await change.value
                record.changes.append(.init(bot: bot.id, name: bot.name, wasSleeping: !sleeping))
                sleepRecords = sleepRecords.filter { $0.id != record.id } + [record]
                if record.changes.count == 1 { markHerdrRequestHandled(current.id) }
            } catch { failures.append("\(bot.name): \(error.localizedDescription)") }
        }
        let error = failures.isEmpty ? nil : failures.joined(separator: "\n")
        guard !record.changes.isEmpty else { return error }
        if let error {
            record.error = error
            sleepRecords = sleepRecords.filter { $0.id != record.id } + [record]
        }
        if inInbox {
            recordInboxDecision(for: manager, server: server, subject: record.names, outcome: sleeping ? "Put to sleep" : "Woken up")
        }
        return nil
    }

    func doneWithHerdrSleep(_ record: HerdrSleepRecord) {
        guard !herdrSettling.contains(record.id) else { return }
        sleepRecords.removeAll { $0.id == record.id }
    }

    func undoHerdrSleep(_ record: HerdrSleepRecord, inInbox: Bool = false) async {
        guard let manager = bots.first(where: { $0.id == record.manager }),
              var saved = herdrSleepRecords(for: manager).first(where: { $0.id == record.id }),
              herdrSettling.insert(record.id).inserted else { return }
        defer { herdrSettling.remove(record.id) }
        var remaining: [HerdrSleepRecord.Change] = [], restored: [String] = [], failures: [String] = []
        for previous in saved.changes {
            guard createsHerdrBots(manager), herdrServer(for: manager) == saved.server,
                  let bot = herdrBots(on: saved.server).first(where: { $0.id == previous.bot }),
                  bot !== manager, supportsSleep(bot) else { continue }
            if sleepChanges.contains(bot.id) {
                remaining.append(previous)
                failures.append("\(bot.name) is changing sleep state. Try Undo again.")
                continue
            }
            guard let change = startSleepChange(previous.wasSleeping, for: bot) else { continue }
            do {
                try await change.value
                restored.append(bot.name)
            } catch {
                remaining.append(previous)
                failures.append("\(bot.name): \(error.localizedDescription)")
            }
        }
        saved.changes = remaining
        saved.error = failures.isEmpty ? nil : failures.joined(separator: "\n")
        sleepRecords = sleepRecords.filter { $0.id != saved.id } + (remaining.isEmpty ? [] : [saved])
        if inInbox, !restored.isEmpty {
            recordInboxDecision(for: manager, server: saved.server, subject: restored.joined(separator: ", "), outcome: "Sleep change undone")
        }
    }
}

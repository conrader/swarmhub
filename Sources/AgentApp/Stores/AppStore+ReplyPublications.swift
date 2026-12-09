import Foundation

extension AppStore {
    /// A reply that reached the chat without following its turn (an answer to a message another bot passed on, read
    /// from the team history) carries no file cards: the history names the reply's journal row, not what its turn
    /// published. Reads the bot's session around that row and attaches the files the turn saved before it, so the
    /// reply shows them as previews and its `file://` links on the bot's machine open them.
    func attachJournalPublications(to row: ChatMessage, in bot: Bot) async {
        guard !checkedPublicationMessageIDs.contains(row.id),
              row.role == .assistant, bot.backend == .herdr, !bot.isDemo, row.publishedResults?.files.isEmpty != false,
              let receipt = HerdrJournalReceipt(row), herdrServer(for: bot).id == receipt.serverID,
              let backend = try? herdrBackend(for: bot) else { return }
        checkedPublicationMessageIDs.insert(row.id)
        let files: [HerdrPublishedResult]?
        do {
            files = try await Self.journalPublications(forReply: receipt.id, client: backend.client, agentName: backend.agentName)
        } catch is CancellationError {
            checkedPublicationMessageIDs.remove(row.id)
            return
        } catch {
            if Task.isCancelled { checkedPublicationMessageIDs.remove(row.id) }
            return
        }
        guard let files, !files.isEmpty else { return }
        // The row may have been removed, moved to another server or given its cards while the workspace answered.
        guard bots.contains(where: { $0 === bot }), bot.messages.contains(where: { $0 === row }),
              herdrServer(for: bot).id == receipt.serverID, row.publishedResults?.files.isEmpty != false,
              row.publishedResults.map({ $0.serverID == receipt.serverID }) != false else { return }
        var results = row.publishedResults ?? HerdrReplyResults(serverID: receipt.serverID, items: [])
        results.items.append(contentsOf: files.filter { file in !results.items.contains { $0.id == file.id } })
        row.publishedResults = results
        bot.objectWillChange.send()
        objectWillChange.send()
        save()
    }

    /// Looks in the bot's sessions on the workspace, newest first, for the one that saved the reply.
    nonisolated static func journalPublications(forReply id: Int, client: HerdrClient, agentName: String) async throws -> [HerdrPublishedResult]? {
        let workspace = try await client.workspace()
        guard let core = workspace.core else { return nil }
        let suffix = HerdrClient.suffix(of: agentName)
        let sessions = workspace.agents.filter { $0.parent == nil && ($0.name == agentName || HerdrClient.suffix(of: $0.name) == suffix) }
            .sorted { ($0.isLive ? 1 : 0, $0.createdMs) > ($1.isLive ? 1 : 0, $1.createdMs) }.prefix(3)
        for session in sessions {
            var items: [HerdrClient.Item] = []
            var before: Int?
            for _ in 0..<6 {
                try Task.checkCancellation()
                let page = try await client.historyPage(core: core, address: session.address, createdMs: session.createdMs, before: before)
                items.append(contentsOf: page.items)
                if let files = HerdrReplyResults.files(forReply: id, in: items, reachesStart: page.before == nil) { return files }
                // Rows older than the reply without the reply itself: another session saved it.
                if !items.contains(where: { $0.id == id }), items.contains(where: { $0.id < id }) { break }
                guard let next = page.before, before.map({ next < $0 }) ?? true else { break }
                before = next
            }
        }
        return nil
    }
}

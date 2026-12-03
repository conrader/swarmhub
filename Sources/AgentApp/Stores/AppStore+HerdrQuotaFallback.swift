import Foundation

/// The quota fallback as the Mac shows it: the server moves a bot whose provider is out of quota onto the fleet's
/// fallback model by itself, and the Mac only reads that from the bot directory, says it on the bot's row and in its
/// chat, and turns the fallback on or off per bot. The bot's own model stays as it is saved.
extension AppStore {
    /// Reads the server's bot directory. A server that cannot be read leaves the last reading in place.
    func refreshQuotaFallbacks(_ client: HerdrClient, server: HerdrServer) async {
        guard let directory = try? await client.teamDirectory() else { return }
        let unnamed = directory.bots.compactMap { $0.quotaFallback?.to }.filter { $0.model.isEmpty && herdrTemplateLabels[server.id]?[$0.template] == nil }
        if !unnamed.isEmpty, let templates = try? await client.workspace().templates {
            herdrTemplateLabels[server.id] = Dictionary(templates.map { ($0.name, $0.label) }, uniquingKeysWith: { first, _ in first })
        }
        applyTeamDirectory(directory, on: server)
    }

    func applyTeamDirectory(_ directory: HerdrTeamDirectory, on server: HerdrServer) {
        let members = Dictionary(directory.bots.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        var fallbacks = herdrQuotaFallbacks, flags = herdrFallbackFlags
        for bot in herdrBots(on: server) {
            let member = members[bot.id.uuidString.lowercased()]
            fallbacks[bot.id] = member?.quotaFallback
            flags[bot.id] = member?.fallback
        }
        if fallbacks != herdrQuotaFallbacks { herdrQuotaFallbacks = fallbacks }
        if flags != herdrFallbackFlags { herdrFallbackFlags = flags }
    }

    func herdrQuotaFallback(for bot: Bot) -> HerdrQuotaFallback? {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive, !bot.isDemo else { return nil }
        return herdrQuotaFallbacks[bot.id]
    }

    /// `On {model} until {provider}'s quota resets ({HH:mm})` while the bot works on a fallback model.
    func herdrFallbackLine(for bot: Bot, now: Date) -> String? {
        guard let fallback = herdrQuotaFallback(for: bot) else { return nil }
        let label = fallback.to.flatMap { herdrTemplateLabels[herdrServer(for: bot).id]?[$0.template] }
        return fallback.line(templateLabel: label, now: now)
    }

    /// Whether the bot uses the fallback; nil on a server without one.
    func usesQuotaFallback(_ bot: Bot) -> Bool? {
        guard bot.backend == .herdr, !bot.isReadOnlyArchive, !bot.isDemo else { return nil }
        return herdrFallbackFlags[bot.id]
    }

    func setQuotaFallback(_ enabled: Bool, for bot: Bot) async throws {
        let saved = try await herdrClient(for: herdrServer(for: bot)).setQuotaFallback(enabled, for: bot.id)
        guard saved == enabled else { throw BackendError.unavailable("The workspace did not confirm the fallback setting.") }
        herdrFallbackFlags[bot.id] = saved
    }

    /// The bot is in a quota fallback (on a fallback model, or waiting because every fallback is out too): read fresh
    /// from the server, else as last read. Its agent then runs on another program and model than the bot's own on
    /// purpose, which is not the bot's model changing.
    func herdrRunsQuotaFallback(_ bot: Bot, client: HerdrClient) async -> Bool {
        if let directory = try? await client.teamDirectory() {
            applyTeamDirectory(directory, on: herdrServer(for: bot))
        }
        return herdrQuotaFallback(for: bot) != nil
    }
}

import Foundation

/// The quota fallback as the Mac shows it: the server moves a bot whose provider is out of quota onto the fleet's
/// fallback model by itself, and the Mac only reads that from the history feed it polls, says it on the bot's row
/// and in its chat, and turns the fallback on or off per bot. The bot's own model stays as it is saved.
extension AppStore {
    /// The feed's reading for the server's bots. A template without a model is named by its program, read once.
    func applyQuotaFallbacks(_ entries: [HerdrQuotaFallbackEntry], on server: HerdrServer, client: HerdrClient?) async {
        let unnamed = entries.compactMap { $0.quotaFallback?.to }.filter { $0.model.isEmpty && herdrTemplateLabels[server.id]?[$0.template] == nil }
        if !unnamed.isEmpty, let templates = try? await client?.workspace().templates {
            herdrTemplateLabels[server.id] = Dictionary(templates.map { ($0.name, $0.label) }, uniquingKeysWith: { first, _ in first })
        }
        applyQuotaFallbacks(entries, on: server)
    }

    func applyQuotaFallbacks(_ entries: [HerdrQuotaFallbackEntry], on server: HerdrServer) {
        let byBot = Dictionary(entries.map { ($0.bot, $0) }, uniquingKeysWith: { first, _ in first })
        var fallbacks = herdrQuotaFallbacks, flags = herdrFallbackFlags
        for bot in herdrBots(on: server) {
            let entry = byBot[bot.id.uuidString.lowercased()]
            fallbacks[bot.id] = entry?.quotaFallback
            flags[bot.id] = entry?.fallback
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

    /// Settles a replacement the cached reading allows: a quota fallback may have begun since the last poll. Read
    /// fresh from the directory with a short limit; a server that does not answer in time leaves the cached reading.
    func herdrQuotaFallbackBegan(_ bot: Bot, client: HerdrClient) async -> Bool {
        if herdrQuotaFallback(for: bot) != nil { return true }
        if let directory = try? await client.teamDirectory(timeout: 3) {
            applyQuotaFallbacks(directory.entries, on: herdrServer(for: bot))
        }
        return herdrQuotaFallback(for: bot) != nil
    }
}

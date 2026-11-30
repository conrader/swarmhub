import Foundation

/// Opt-in, zero-PII daily anonymous usage counts for SwarmHub.
///
/// Off by default (`anonymousUsageStatsEnabled == false`). Never stores or sends any user ID,
/// device ID, IP address, bot name, file path, prompt, or cookie. At most one aggregate ping
/// per UTC calendar day is sent when explicitly enabled by the user in Settings → General.
@MainActor enum AnonymousUsageStats {
    static let enabledKey = "anonymousUsageStatsEnabled"
    static let lastSentDayKey = "anonymousUsageStatsLastSentDay"
    static let defaultEndpoint = URL(string: "https://stats.swarmhub.org/v1/usage-statistics")!

    struct Payload: Codable, Equatable, Sendable {
        let schema: Int
        let day: String
        let appVersion: String
        let appBuild: String
        let macos: String
        let arch: String
        let botCount: Int
        let providers: [String]
        let hasRemoteServer: Bool
        let usesGoals: Bool

        enum CodingKeys: String, CodingKey {
            case schema, day, macos, arch, providers
            case appVersion = "app_version"
            case appBuild = "app_build"
            case botCount = "bot_count"
            case hasRemoteServer = "has_remote_server"
            case usesGoals = "uses_goals"
        }
    }

    typealias Transport = @Sendable (URLRequest) async throws -> Int

    static func utcDay(_ date: Date = Date()) -> String {
        let calendar = Calendar(identifier: .gregorian)
        let components = calendar.dateComponents(in: TimeZone(secondsFromGMT: 0)!, from: date)
        return String(format: "%04d-%02d-%02d", components.year ?? 1970, components.month ?? 1, components.day ?? 1)
    }

    static func macosVersionString(_ version: OperatingSystemVersion = ProcessInfo.processInfo.operatingSystemVersion) -> String {
        "\(version.majorVersion).\(version.minorVersion)"
    }

    static var architecture: String {
        #if arch(arm64)
        return "arm64"
        #elseif arch(x86_64)
        return "x86_64"
        #else
        return "other"
        #endif
    }

    /// Maps raw server template names to coarse provider buckets only (never custom names/paths).
    static func normalizedProvider(_ raw: String) -> String? {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if value.contains("claude") { return "claude" }
        if value.contains("codex") { return "codex" }
        if value.contains("gemini") { return "gemini" }
        if value.contains("opencode") { return "opencode" }
        return value.isEmpty ? nil : "other"
    }

    static func buildPayload(
        from store: AppStore,
        date: Date = Date(),
        buildInfo: AppBuildInfo = AppBuildInfo.current()
    ) -> Payload {
        let realBots = store.bots.filter { !$0.isDemo && !$0.isReadOnlyArchive && $0.sampleProfile == nil }
        var providerSet = Set<String>()
        for bot in realBots where bot.backend == .herdr {
            if let bucket = normalizedProvider(store.herdrTemplate(for: bot) ?? "") {
                providerSet.insert(bucket)
            }
        }
        let hasRemote = store.herdrServers.contains { $0.kind != .local }
        let usesGoals = realBots.contains { $0.goal != nil }
        return Payload(
            schema: 1,
            day: utcDay(date),
            appVersion: buildInfo.version,
            appBuild: buildInfo.build ?? "",
            macos: macosVersionString(),
            arch: architecture,
            botCount: realBots.count,
            providers: providerSet.sorted(),
            hasRemoteServer: hasRemote,
            usesGoals: usesGoals
        )
    }

    static func previewJSON(from store: AppStore, date: Date = Date()) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        guard let data = try? encoder.encode(buildPayload(from: store, date: date)),
              let text = String(data: data, encoding: .utf8)
        else { return "{}" }
        return text
    }

    static func endpoint(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL {
        if let raw = environment["SWARMHUB_USAGE_STATS_URL"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           let url = URL(string: raw),
           let scheme = url.scheme?.lowercased(),
           scheme == "https" || (scheme == "http" && (url.host == "127.0.0.1" || url.host == "localhost")) {
            return url
        }
        return defaultEndpoint
    }

    static func sendIfEnabled(
        store: AppStore,
        now: Date = Date(),
        environment: [String: String] = ProcessInfo.processInfo.environment,
        arguments: [String] = CommandLine.arguments,
        transport: Transport? = nil
    ) {
        Task {
            _ = await sendIfNeeded(
                store: store,
                now: now,
                environment: environment,
                arguments: arguments,
                transport: transport
            )
        }
    }

    @discardableResult
    static func sendIfNeeded(
        store: AppStore,
        now: Date = Date(),
        environment: [String: String] = ProcessInfo.processInfo.environment,
        arguments: [String] = CommandLine.arguments,
        transport: Transport? = nil
    ) async -> Bool {
        guard store.defaults.bool(forKey: enabledKey) else { return false }
        if transport == nil {
            guard store.launchWorkEnabled else { return false }
            if UpdateConfiguration.isAutomated(environment: environment, arguments: arguments) {
                return false
            }
        }
        let today = utcDay(now)
        guard store.defaults.string(forKey: lastSentDayKey) != today else { return false }

        let payload = buildPayload(from: store, date: now)
        guard let body = try? JSONEncoder().encode(payload) else { return false }

        var request = URLRequest(url: endpoint(environment: environment))
        request.httpMethod = "POST"
        request.httpBody = body
        request.timeoutInterval = 8
        request.httpShouldHandleCookies = false
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")

        let send = transport ?? defaultTransport
        do {
            let status = try await send(request)
            guard (200..<300).contains(status) else { return false }
            store.defaults.set(today, forKey: lastSentDayKey)
            return true
        } catch {
            return false
        }
    }

    private static let defaultTransport: Transport = { request in
        let config = URLSessionConfiguration.ephemeral
        config.httpCookieAcceptPolicy = .never
        config.httpShouldSetCookies = false
        config.urlCache = nil
        config.timeoutIntervalForRequest = 8
        config.timeoutIntervalForResource = 10
        let session = URLSession(configuration: config)
        defer { session.finishTasksAndInvalidate() }
        let (_, response) = try await session.data(for: request)
        return (response as? HTTPURLResponse)?.statusCode ?? 0
    }
}

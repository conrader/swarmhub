import SwarmHubCore

// The usage limits, the server's load and the count of who works are shared with the phone (`Packages/SwarmHubCore`).
typealias AIQuota = SwarmHubCore.AIQuota
typealias ServerLoadSnapshot = SwarmHubCore.ServerLoadSnapshot
typealias ServerLoadDisplay = SwarmHubCore.ServerLoadDisplay
typealias WorkingAgentCounts = SwarmHubCore.WorkingAgentCounts

extension SwarmHubCore.AIQuota {
    /// The rows of one of this Mac's servers, with its own templates naming the managed accounts.
    static func rows(_ readings: [AIQuota], server: HerdrServer, core: String?, templates: [HerdrClient.Template] = []) -> [Row] {
        rows(readings, serverID: server.id, serverName: server.name, core: core, templates: templates.map {
            TemplateAccount(name: $0.name, displayName: $0.runtime?.displayName, managedAccountId: $0.runtime?.managedAccountId)
        })
    }
}

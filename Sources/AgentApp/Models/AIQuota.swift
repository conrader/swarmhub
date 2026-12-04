import Foundation

/// How much of an AI account's usage limit is used, as its agent program last reported it to a workspace server
/// (`ai_quota` in the workspace feed). Codex, Claude Code (its subscription windows) and Antigravity (one reading
/// per quota group, "Antigravity Gemini") report theirs; OpenCode does not.
struct AIQuota: Decodable, Sendable, Equatable {
    struct Window: Decodable, Sendable, Equatable {
        let usedPercent: Int
        var windowMins: Int? = nil
        /// Unix seconds.
        var resetsAt: Int64? = nil

        var resetDate: Date? { resetsAt.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
    }

    let provider: String
    var accountId: String? = nil
    var plan: String? = nil
    /// The shorter rolling window and the longer one, as the program names them.
    var primary: Window? = nil
    var secondary: Window? = nil
    let updatedMs: Int64

    static let week = 7 * 24 * 60

    /// Under the list: which AIs are shown, and which report no limit.
    static let footnote = "Shown for AIs whose agents report limits to their server once they have run: Codex, and on up-to-date servers also Claude (subscription) and Antigravity. OpenCode reports none."

    var updated: Date { Date(timeIntervalSince1970: TimeInterval(updatedMs) / 1000) }

    /// The weekly window: the one the program says lasts a week or more, else its longer window when it gives no
    /// lengths. nil when the account has no weekly limit.
    var weekly: Window? {
        let windows = [primary, secondary].compactMap { $0 }
        if let long = windows.filter({ ($0.windowMins ?? 0) >= Self.week }).max(by: { $0.windowMins! < $1.windowMins! }) { return long }
        guard let secondary, secondary.windowMins == nil else { return nil }
        return secondary
    }

    /// The other window, shown beside the weekly one ("5-hour: 12%").
    var shortWindow: Window? {
        guard let weekly else { return primary ?? secondary }
        return [primary, secondary].compactMap { $0 }.first { $0 != weekly }
    }

    /// The plan as people say it: "pro" is Pro, "prolite" Pro Lite.
    var planLabel: String? {
        guard let plan, !plan.isEmpty else { return nil }
        let known = ["prolite": "Pro Lite", "promax": "Pro Max", "edu_plus": "Edu Plus", "edu_pro": "Edu Pro", "sci_plus": "Sci Plus"]
        return known[plan] ?? plan.split(separator: "_").map { $0.prefix(1).uppercased() + $0.dropFirst() }.joined(separator: " ")
    }

    /// "5-hour", "Weekly", "30-day": the window's length in words.
    static func name(of window: Window) -> String {
        guard let mins = window.windowMins else { return "Limit" }
        if mins >= week && mins % week == 0 { return mins == week ? "Weekly" : "\(mins / week)-week" }
        if mins >= 24 * 60 && mins % (24 * 60) == 0 { return "\(mins / (24 * 60))-day" }
        if mins >= 60 && mins % 60 == 0 { return "\(mins / 60)-hour" }
        return "\(mins)-minute"
    }

    struct Row: Identifiable, Equatable, Sendable {
        struct ID: Hashable, Sendable {
            let server: String
            let core: String?
            let provider: String
            let account: String?
        }
        let id: ID
        let workspaceName: String
        let quota: AIQuota

        var sourceLabel: String {
            [workspaceName, id.account].compactMap { $0 }.joined(separator: " · ")
        }
    }

    /// The bridge has already merged sparse updates. Take each row intact, including readings
    /// from older servers that identify only the provider.
    static func rows(_ readings: [AIQuota], server: HerdrServer, core: String?) -> [Row] {
        var newest: [Row.ID: Row] = [:]
        for quota in readings {
            let id = Row.ID(server: server.id, core: core, provider: quota.provider, account: quota.accountId)
            if let prior = newest[id], prior.quota.updatedMs >= quota.updatedMs { continue }
            newest[id] = Row(id: id, workspaceName: server.name, quota: quota)
        }
        return newest.values.sorted {
            ($0.id.provider, $0.id.account ?? "") < ($1.id.provider, $1.id.account ?? "")
        }
    }

    enum Level: Equatable { case normal, high, critical }

    static func level(_ percent: Int) -> Level { percent >= 95 ? .critical : percent >= 80 ? .high : .normal }
}

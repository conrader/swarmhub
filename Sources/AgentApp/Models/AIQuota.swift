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
    var template: String? = nil
    var managedAccountId: String? = nil
    var accountLabel: String? = nil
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

    /// Formats a concise countdown ("in 2d 5h", "in 45m", "in <1m") for a future reset date, or nil if past.
    static func resetCountdown(to resetDate: Date, now: Date = Date()) -> String? {
        let remaining = Int(resetDate.timeIntervalSince(now))
        guard remaining > 0 else { return nil }
        let days = remaining / 86_400
        let hours = (remaining % 86_400) / 3_600
        let minutes = (remaining % 3_600) / 60
        if days > 0 {
            return hours > 0 ? "in \(days)d \(hours)h" : "in \(days)d"
        }
        if hours > 0 {
            return minutes > 0 ? "in \(hours)h \(minutes)m" : "in \(hours)h"
        }
        if minutes > 0 {
            return "in \(minutes)m"
        }
        return "in <1m"
    }

    struct Row: Identifiable, Equatable, Sendable {
        struct ID: Hashable, Sendable {
            let server: String
            let core: String?
            let provider: String
            let account: String?
            var template: String? = nil
        }
        let id: ID
        let workspaceName: String
        let quota: AIQuota

        var accountDisplayLabel: String? {
            if let label = quota.accountLabel?.trimmingCharacters(in: .whitespacesAndNewlines), !label.isEmpty {
                return label
            }
            return quota.managedAccountId ?? id.account
        }

        var sourceLabel: String {
            [workspaceName, accountDisplayLabel].compactMap { $0 }.joined(separator: " · ")
        }

        func displaySourceLabel(hasMultipleAccountsForProvider: Bool) -> String {
            if accountDisplayLabel == nil && hasMultipleAccountsForProvider {
                return "\(workspaceName) · Default"
            }
            return sourceLabel
        }
    }

    struct DistinctAccountKey: Hashable, Sendable {
        let server: String
        let providerGroup: String
        let template: String?
        let accountID: String?
    }

    static func providerGroup(for provider: String) -> String {
        let lower = provider.lowercased()
        if lower == "antigravity" || lower.hasPrefix("antigravity ") {
            return "antigravity"
        }
        return lower
    }

    /// Counts distinct subscriptions/accounts represented across quota rows so providers with
    /// multiple quota groups (such as Antigravity Gemini + Antigravity Claude and GPT) count once per account.
    static func distinctAccountCount(in rows: [Row]) -> Int {
        Set(rows.map { entry in
            DistinctAccountKey(
                server: entry.id.server,
                providerGroup: providerGroup(for: entry.quota.provider),
                template: entry.id.template,
                accountID: entry.quota.managedAccountId ?? entry.id.account
            )
        }).count
    }

    /// The bridge has already merged sparse updates. Take each row intact, including readings
    /// from older servers that identify only the provider.
    static func rows(_ readings: [AIQuota], server: HerdrServer, core: String?) -> [Row] {
        var newest: [Row.ID: Row] = [:]
        for quota in readings {
            let id = Row.ID(server: server.id, core: core, provider: quota.provider, account: quota.accountId, template: quota.template)
            if let prior = newest[id], prior.quota.updatedMs >= quota.updatedMs { continue }
            newest[id] = Row(id: id, workspaceName: server.name, quota: quota)
        }
        return newest.values.sorted {
            ($0.id.provider, $0.accountDisplayLabel ?? "", $0.id.template ?? "", $0.id.account ?? "")
                < ($1.id.provider, $1.accountDisplayLabel ?? "", $1.id.template ?? "", $1.id.account ?? "")
        }
    }

    struct Selected: Equatable, Sendable {
        let label: String
        let row: Row
    }

    /// The quota row for a bot's active server, agent program/runtime/template and model, if that provider reports limits.
    static func matching(
        in rows: [Row],
        serverID: String,
        program: String?,
        harness: String? = nil,
        template: String?,
        modelID: String?,
        modelLabel: String?
    ) -> Row? {
        guard !rows.isEmpty else { return nil }
        let prefixes = ["swarmhub-codex-", "swarmhub-claude-", "swarmhub-agy-",
                        "swarmhub-antigravity-", "swarmhub-gemini-", "swarmhub-opencode-"]
        var managed: String?
        if let template, let prefix = prefixes.first(where: { template.hasPrefix($0) }) {
            // A malformed managed name must never fall back to the server's default quota.
            let id = template.utf8.dropFirst(prefix.utf8.count)
            guard id.count == 12, id.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else { return nil }
            managed = template
        }
        let scoped = rows.filter { row in
            guard row.id.server == serverID, row.quota.template == managed else { return false }
            guard let id = row.quota.managedAccountId else { return true }
            return managed.map { String($0.suffix(12)) == id } ?? false
        }
        if managed?.hasPrefix("swarmhub-gemini-") == true { return nil }
        guard !scoped.isEmpty else { return nil }

        let prog = [program, harness].compactMap { $0 }.joined(separator: " ").lowercased()
        let tmpl = (template ?? "").lowercased()
        let model = [modelID, modelLabel].compactMap { $0 }.joined(separator: " ").lowercased()
        let modelWords = Set(model.split { !($0.isLetter || $0.isNumber) }.map(String.init))

        func pick(_ candidates: [Row]) -> Row? {
            // Prefer the most recently updated reading so switching off an exhausted account doesn't pin a stale 100% row.
            candidates.max { lhs, rhs in
                let lp = lhs.quota.weekly?.usedPercent ?? lhs.quota.shortWindow?.usedPercent ?? -1
                let rp = rhs.quota.weekly?.usedPercent ?? rhs.quota.shortWindow?.usedPercent ?? -1
                return (lhs.quota.updatedMs, lp) < (rhs.quota.updatedMs, rp)
            }
        }

        // OpenCode reports no usage limits; short-circuit before template-name checks (e.g. "opencode-claude").
        if prog.contains("opencode") || tmpl.contains("opencode") {
            return nil
        }

        // Antigravity CLI advertises display_name "Gemini" on up-to-date servers.
        let isAntigravity = prog.contains("antigravity") || prog.contains("gemini")
            || tmpl.hasPrefix("swarmhub-agy-") || tmpl.contains("antigravity") || tmpl.contains("gemini")
        if isAntigravity {
            let agRows = scoped.filter {
                let p = $0.id.provider.lowercased()
                return p == "antigravity" || p.hasPrefix("antigravity ")
            }
            guard !agRows.isEmpty else { return nil }
            let claudeOrGPTTokens: Set<String> = ["claude", "sonnet", "opus", "haiku", "gpt", "o1", "o3", "o4", "codex"]
            let geminiTokens: Set<String> = ["gemini", "neon", "flash", "veo", "imagen"]
            let isClaudeOrGPT = !modelWords.isDisjoint(with: claudeOrGPTTokens)
            let isGemini = !modelWords.isDisjoint(with: geminiTokens)
            if isClaudeOrGPT {
                if let matched = pick(agRows.filter {
                    let p = $0.id.provider.lowercased()
                    return p.contains("claude") || p.contains("gpt")
                }) { return matched }
            } else if isGemini || model.isEmpty {
                if let matched = pick(agRows.filter {
                    let p = $0.id.provider.lowercased()
                    return p.contains("gemini") || p.contains("neon")
                }) { return matched }
            }
            let stopWords: Set<String> = ["antigravity", "and", "or", "the", "models", "model"]
            if !isClaudeOrGPT && !isGemini {
                if let matched = pick(agRows.filter { row in
                    let tokens = row.id.provider.lowercased()
                        .split { !($0.isLetter || $0.isNumber) }
                        .map(String.init)
                        .filter { !stopWords.contains($0) }
                    return tokens.contains { modelWords.contains($0) }
                }) { return matched }
            }
            if agRows.count == 1,
               agRows[0].id.provider.caseInsensitiveCompare("Antigravity") == .orderedSame
                || (!isClaudeOrGPT && !isGemini) {
                return agRows[0]
            }
            return nil
        }

        if prog.contains("codex") || tmpl.contains("codex") {
            return pick(scoped.filter { $0.id.provider.caseInsensitiveCompare("Codex") == .orderedSame })
        }

        if prog.contains("claude") || tmpl.contains("claude") {
            return pick(scoped.filter { $0.id.provider.caseInsensitiveCompare("Claude") == .orderedSame })
        }

        // Before a server reading arrives, Neon / Gemini models map cleanly to Antigravity Gemini.
        if prog.isEmpty && tmpl.isEmpty && !modelWords.isDisjoint(with: ["neon", "gemini"]) {
            return pick(scoped.filter {
                let p = $0.id.provider.lowercased()
                return p.hasPrefix("antigravity ") && (p.contains("gemini") || p.contains("neon"))
            })
        }

        return nil
    }

    enum Level: Equatable { case normal, high, critical }

    static func level(_ percent: Int) -> Level { percent >= 95 ? .critical : percent >= 80 ? .high : .normal }
}

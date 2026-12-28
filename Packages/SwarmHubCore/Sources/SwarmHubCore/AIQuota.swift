import Foundation

/// How much of an AI account's usage limit is used, as its agent program last reported it to a workspace server
/// (`ai_quota` in the workspace feed). Codex, Claude Code (its subscription windows) and Antigravity (one reading
/// per quota group, "Antigravity Gemini") report theirs; OpenCode does not.
public struct AIQuota: Decodable, Sendable, Equatable {
    public struct Window: Decodable, Sendable, Equatable {
        public let usedPercent: Int
        public var windowMins: Int? = nil
        /// Unix seconds.
        public var resetsAt: Int64? = nil

        public init(usedPercent: Int, windowMins: Int? = nil, resetsAt: Int64? = nil) {
            self.usedPercent = usedPercent; self.windowMins = windowMins; self.resetsAt = resetsAt
        }

        public var resetDate: Date? { resetsAt.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
    }

    public let provider: String
    public var template: String? = nil
    public var managedAccountId: String? = nil
    public var accountLabel: String? = nil
    public var accountEmail: String? = nil
    public var accountId: String? = nil
    public var plan: String? = nil
    /// The shorter rolling window and the longer one, as the program names them.
    public var primary: Window? = nil
    public var secondary: Window? = nil
    public let updatedMs: Int64

    public init(provider: String, template: String? = nil, managedAccountId: String? = nil, accountLabel: String? = nil,
                accountEmail: String? = nil, accountId: String? = nil, plan: String? = nil, primary: Window? = nil,
                secondary: Window? = nil, updatedMs: Int64) {
        self.provider = provider; self.template = template; self.managedAccountId = managedAccountId
        self.accountLabel = accountLabel; self.accountEmail = accountEmail; self.accountId = accountId; self.plan = plan
        self.primary = primary; self.secondary = secondary; self.updatedMs = updatedMs
    }

    public static let week = 7 * 24 * 60

    /// Under the list: which AIs are shown, and which report no limit.
    public static let footnote = "Shown for AIs whose agents report limits to their server once they have run: Codex, and on up-to-date servers also Claude (subscription) and Antigravity. OpenCode reports none."

    public var updated: Date { Date(timeIntervalSince1970: TimeInterval(updatedMs) / 1000) }

    /// The weekly window: the one the program says lasts a week or more, else its longer window when it gives no
    /// lengths. nil when the account has no weekly limit.
    public var weekly: Window? {
        let windows = [primary, secondary].compactMap { $0 }
        if let long = windows.filter({ ($0.windowMins ?? 0) >= Self.week }).max(by: { $0.windowMins! < $1.windowMins! }) { return long }
        guard let secondary, secondary.windowMins == nil else { return nil }
        return secondary
    }

    /// The other window, shown beside the weekly one ("5-hour: 12%").
    public var shortWindow: Window? {
        guard let weekly else { return primary ?? secondary }
        return [primary, secondary].compactMap { $0 }.first { $0 != weekly }
    }

    /// The window shown where there is room for one: the weekly one, unless the short one is nearly used up and worse.
    public var leadingWindow: Window? {
        guard let weekly else { return shortWindow }
        guard let shortWindow, Self.level(shortWindow.usedPercent) == .critical, shortWindow.usedPercent > weekly.usedPercent else { return weekly }
        return shortWindow
    }

    /// The plan as people say it: "pro" is Pro, "prolite" Pro Lite.
    public var planLabel: String? {
        guard let plan, !plan.isEmpty else { return nil }
        let known = ["prolite": "Pro Lite", "promax": "Pro Max", "edu_plus": "Edu Plus", "edu_pro": "Edu Pro", "sci_plus": "Sci Plus"]
        return known[plan] ?? plan.split(separator: "_").map { $0.prefix(1).uppercased() + $0.dropFirst() }.joined(separator: " ")
    }

    /// "5-hour", "Weekly", "30-day": the window's length in words.
    public static func name(of window: Window) -> String {
        guard let mins = window.windowMins else { return "Limit" }
        if mins >= week && mins % week == 0 { return mins == week ? "Weekly" : "\(mins / week)-week" }
        if mins >= 24 * 60 && mins % (24 * 60) == 0 { return "\(mins / (24 * 60))-day" }
        if mins >= 60 && mins % 60 == 0 { return "\(mins / 60)-hour" }
        return "\(mins)-minute"
    }

    /// Formats a concise countdown ("in 2d 5h", "in 45m", "in <1m") for a future reset date, or nil if past.
    public static func resetCountdown(to resetDate: Date, now: Date = Date()) -> String? {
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

    public struct Row: Identifiable, Equatable, Sendable {
        public struct ID: Hashable, Sendable {
            public let server: String
            public let core: String?
            public let provider: String
            public let account: String?
            public var template: String? = nil

            public init(server: String, core: String?, provider: String, account: String?, template: String? = nil) {
                self.server = server; self.core = core; self.provider = provider; self.account = account; self.template = template
            }
        }
        public let id: ID
        public let workspaceName: String
        public let quota: AIQuota

        public init(id: ID, workspaceName: String, quota: AIQuota) {
            self.id = id; self.workspaceName = workspaceName; self.quota = quota
        }

        public var isManagedAccount: Bool {
            quota.template != nil || quota.managedAccountId != nil
        }

        private var trimmedLabel: String? {
            let value = quota.accountLabel?.trimmingCharacters(in: .whitespacesAndNewlines)
            return value?.isEmpty == false ? value : nil
        }

        private var trimmedEmail: String? {
            let value = quota.accountEmail?.trimmingCharacters(in: .whitespacesAndNewlines)
            return value?.isEmpty == false ? value : nil
        }

        public var accountDisplayLabel: String? {
            if let label = trimmedLabel, let email = trimmedEmail {
                if label.caseInsensitiveCompare(email) == .orderedSame {
                    return label
                }
                return "\(label) (\(email))"
            }
            if let label = trimmedLabel {
                return label
            }
            if let email = trimmedEmail {
                return email
            }
            if let managedID = quota.managedAccountId?.trimmingCharacters(in: .whitespacesAndNewlines), !managedID.isEmpty {
                return managedID
            }
            if let account = id.account?.trimmingCharacters(in: .whitespacesAndNewlines), !account.isEmpty {
                if AIQuota.isRawUUID(account) {
                    return "Account \(account.prefix(8))"
                }
                return account
            }
            return nil
        }

        public var sourceLabel: String {
            [workspaceName, accountDisplayLabel].compactMap { $0 }.joined(separator: " · ")
        }

        public func displaySourceLabel(
            hasMultipleAccountsForProvider: Bool,
            hasMultipleDefaultAccountsForProvider: Bool = false
        ) -> String {
            if !isManagedAccount {
                if let label = trimmedLabel, let email = trimmedEmail {
                    let combined = label.caseInsensitiveCompare(email) == .orderedSame
                        ? label
                        : "\(label) (\(email))"
                    return "\(workspaceName) · \(combined)"
                }
                if let label = trimmedLabel {
                    return "\(workspaceName) · \(label)"
                }
                if let email = trimmedEmail {
                    if hasMultipleAccountsForProvider {
                        return "\(workspaceName) · Default (\(email))"
                    }
                    return "\(workspaceName) · \(email)"
                }
                if let account = id.account?.trimmingCharacters(in: .whitespacesAndNewlines),
                   AIQuota.isRawUUID(account) {
                    if !hasMultipleDefaultAccountsForProvider {
                        return "\(workspaceName) · Default"
                    }
                    return "\(workspaceName) · Account \(account.prefix(8))"
                }
                if accountDisplayLabel == nil && hasMultipleAccountsForProvider {
                    return "\(workspaceName) · Default"
                }
            }
            return sourceLabel
        }
    }

    public struct DistinctAccountKey: Hashable, Sendable {
        public let server: String
        public let providerGroup: String
        public let template: String?
        public let accountID: String?
    }

    public static func distinctAccountKey(for entry: Row) -> DistinctAccountKey {
        DistinctAccountKey(
            server: entry.id.server,
            providerGroup: providerGroup(for: entry.quota.provider),
            template: entry.id.template,
            accountID: entry.quota.managedAccountId ?? entry.id.account
        )
    }

    public static func providerGroup(for provider: String) -> String {
        let lower = provider.lowercased()
        if lower == "antigravity" || lower.hasPrefix("antigravity ") {
            return "antigravity"
        }
        return lower
    }

    /// True for canonical 36-character UUID strings (e.g. raw Codex account IDs).
    public static func isRawUUID(_ value: String) -> Bool {
        let s = value.trimmingCharacters(in: .whitespacesAndNewlines)
        guard s.count == 36 else { return false }
        let parts = s.split(separator: "-", omittingEmptySubsequences: false)
        guard parts.count == 5,
              parts[0].count == 8, parts[1].count == 4, parts[2].count == 4,
              parts[3].count == 4, parts[4].count == 12 else { return false }
        return parts.allSatisfy { part in
            part.unicodeScalars.allSatisfy { scalar in
                (48...57).contains(scalar.value)
                    || (65...70).contains(scalar.value)
                    || (97...102).contains(scalar.value)
            }
        }
    }

    private static func managedHexID(fromTemplate template: String?) -> String? {
        guard let template, template.hasPrefix("swarmhub-"),
              let dash = template.lastIndex(of: "-") else { return nil }
        let suffix = String(template[template.index(after: dash)...])
        guard isManagedHexID(suffix) else { return nil }
        return suffix
    }

    private static func isManagedHexID(_ value: String) -> Bool {
        value.count == 12 && value.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    /// Extracts the human-readable account label from a managed template's `display_name`
    /// (e.g. `"Antigravity CLI (Work)"` -> `"Work"`).
    public static func accountLabel(fromTemplateDisplayName displayName: String?) -> String? {
        guard let raw = displayName?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        let prefixes = [
            "Antigravity CLI (",
            "Antigravity (",
            "Claude Code (",
            "Claude (",
            "Codex (",
            "Gemini CLI (",
            "OpenCode (",
        ]
        if raw.hasSuffix(")"), let prefix = prefixes.first(where: { raw.hasPrefix($0) }) {
            let inner = String(raw.dropFirst(prefix.count).dropLast()).trimmingCharacters(in: .whitespacesAndNewlines)
            if !inner.isEmpty { return inner }
        }
        return raw
    }

    /// Counts distinct subscriptions/accounts represented across quota rows so providers with
    /// multiple quota groups (such as Antigravity Gemini + Antigravity Claude and GPT) count once per account.
    public static func distinctAccountCount(in rows: [Row]) -> Int {
        Set(rows.map(distinctAccountKey(for:))).count
    }

    /// What names a managed account: a template of the server, as much of it as the rows need. Each app reads its own
    /// template type into this.
    public struct TemplateAccount: Sendable, Equatable {
        public let name: String
        public let displayName: String?
        public let managedAccountId: String?

        public init(name: String, displayName: String? = nil, managedAccountId: String? = nil) {
            self.name = name; self.displayName = displayName; self.managedAccountId = managedAccountId
        }
    }

    /// The bridge has already merged sparse updates. Take each row intact, including readings
    /// from older servers that identify only the provider. When talking to older servers that omit
    /// `account_label`, resolves managed account labels from `templates` so raw 12-hex IDs never leak.
    public static func rows(
        _ readings: [AIQuota],
        serverID: String,
        serverName: String,
        core: String?,
        templates: [TemplateAccount] = []
    ) -> [Row] {
        var labelByTemplate: [String: String] = [:]
        var labelByManagedID: [String: String] = [:]
        for template in templates {
            guard let label = accountLabel(fromTemplateDisplayName: template.displayName) else { continue }
            let managedID = template.managedAccountId ?? managedHexID(fromTemplate: template.name)
            if let managedID, !managedID.isEmpty {
                labelByTemplate[template.name] = label
                labelByManagedID[managedID] = label
            }
        }

        var newest: [Row.ID: Row] = [:]
        for var quota in readings {
            let existingLabel = quota.accountLabel?.trimmingCharacters(in: .whitespacesAndNewlines)
            if existingLabel == nil || existingLabel?.isEmpty == true {
                let resolved = quota.template.flatMap { labelByTemplate[$0] }
                    ?? quota.managedAccountId.flatMap { labelByManagedID[$0] }
                    ?? managedHexID(fromTemplate: quota.template).flatMap { labelByManagedID[$0] }
                    ?? quota.accountId.flatMap { isManagedHexID($0) ? labelByManagedID[$0] : nil }
                if let resolved {
                    quota.accountLabel = resolved
                }
            }
            let id = Row.ID(server: serverID, core: core, provider: quota.provider, account: quota.accountId, template: quota.template)
            if let prior = newest[id], prior.quota.updatedMs >= quota.updatedMs { continue }
            newest[id] = Row(id: id, workspaceName: serverName, quota: quota)
        }

        // Group deterministically by provider family, then default vs managed account, then account identity,
        // so all buckets of the same account (e.g. Antigravity Claude & GPT + Antigravity Gemini) stay adjacent.
        return newest.values.sorted { lhs, rhs in
            let lKey = (
                providerGroup(for: lhs.id.provider),
                lhs.isManagedAccount ? 1 : 0,
                (lhs.accountDisplayLabel ?? "").lowercased(),
                lhs.id.template ?? "",
                lhs.quota.managedAccountId ?? lhs.id.account ?? "",
                lhs.id.provider
            )
            let rKey = (
                providerGroup(for: rhs.id.provider),
                rhs.isManagedAccount ? 1 : 0,
                (rhs.accountDisplayLabel ?? "").lowercased(),
                rhs.id.template ?? "",
                rhs.quota.managedAccountId ?? rhs.id.account ?? "",
                rhs.id.provider
            )
            return lKey < rKey
        }
    }

    public struct Selected: Equatable, Sendable {
        public let label: String
        public let row: Row

        public init(label: String, row: Row) { self.label = label; self.row = row }
    }

    /// The quota row for a bot's active server, agent program/runtime/template and model, if that provider reports limits.
    public static func matching(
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

    public enum Level: Equatable, Sendable { case normal, high, critical }

    public static func level(_ percent: Int) -> Level { percent >= 95 ? .critical : percent >= 80 ? .high : .normal }
}

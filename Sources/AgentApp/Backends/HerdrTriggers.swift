import Foundation

/// Server triggers: zero-token watchers (web pages, mailboxes, webhooks, GitHub, health) that wake
/// their owning bot when something happens. The bridge's `/api/triggers` routes.
extension HerdrClient {
    struct Trigger: Decodable, Identifiable, Sendable, Equatable {
        let id: Int64
        let name: String
        let ownerBot: String
        let ownerName: String
        let sourceKind: String
        let config: JSONValue
        let remediationScope: String
        let enabled: Bool
        let pollIntervalSecs: Int64
        let cooldownSecs: Int64
        let maxConsecutiveFailures: Int64
        let dailyActionCap: Int64
        let consecutiveFailures: Int64
        let circuitOpen: Bool
        let circuitReason: String
        let lastCheckedMs: Int64?
        let lastFiredMs: Int64?
        let createdMs: Int64
        let updatedMs: Int64

        func ownedBy(_ bot: UUID) -> Bool { ownerBot.lowercased() == bot.uuidString.lowercased() }

        /// Polled sources check on an interval; the others wait to be told.
        var polls: Bool { ["page_watch", "email", "github", "health_probe"].contains(sourceKind) }
    }

    struct TriggerEvent: Decodable, Identifiable, Sendable {
        let id: Int64
        let severity: String
        let summary: String
        let state: String
        let outcomeSummary: String
        let createdMs: Int64
    }

    struct TriggerCreated: Decodable, Sendable {
        let trigger: Trigger
        let webhookSecret: String?
        let webhookPath: String?
    }

    struct NewTrigger: Sendable {
        var name: String
        var sourceKind: String
        var config: [String: JSONValue]
        var remediationScope: String
        var pollIntervalSecs: Int64?
        var webhookSecret: String?
    }

    func triggers() async throws -> [Trigger] {
        struct List: Decodable { let triggers: [Trigger] }
        let list: List = try await get("/api/triggers")
        return list.triggers
    }

    func triggerEvents(_ id: Int64) async throws -> [TriggerEvent] {
        struct List: Decodable { let events: [TriggerEvent] }
        let list: List = try await get("/api/triggers/\(id)/events")
        return list.events
    }

    func createTrigger(_ new: NewTrigger, owner: UUID) async throws -> TriggerCreated {
        let config = String(decoding: try JSONEncoder().encode(JSONValue.object(new.config)), as: UTF8.self)
        var body: [String: Any] = [
            "name": new.name,
            "owner_bot": owner.uuidString.lowercased(),
            "source_kind": new.sourceKind,
            "config_json": config,
            "remediation_scope": new.remediationScope,
        ]
        if let seconds = new.pollIntervalSecs { body["poll_interval_secs"] = seconds }
        if let secret = new.webhookSecret, !secret.isEmpty { body["webhook_secret"] = secret }
        return try await post("/api/triggers", body)
    }

    /// Saves the password or token in the Vault under the name the bridge requires, then creates
    /// the trigger. A trigger the bridge refuses takes its new Vault entry with it.
    func createTrigger(_ new: NewTrigger, secret: TriggerDraft.Secret?, owner: UUID) async throws -> TriggerCreated {
        if let secret { try await vaultAdd(name: secret.entry, value: secret.value) }
        do {
            return try await createTrigger(new, owner: owner)
        } catch {
            if let secret, let entry = try? await vaultListing().entries.first(where: { $0.name == secret.entry }) {
                try? await vaultRemove(entry)
            }
            throw error
        }
    }

    func setTriggerEnabled(_ id: Int64, _ enabled: Bool) async throws -> Trigger {
        struct One: Decodable { let trigger: Trigger }
        let one: One = try await post("/api/triggers/\(id)/enabled", ["enabled": enabled])
        return one.trigger
    }

    /// Clears a trigger stopped after failures (or a refused password or token) and starts it again.
    func resetTrigger(_ id: Int64) async throws -> Trigger {
        struct One: Decodable { let trigger: Trigger }
        let one: One = try await send(request("/api/triggers/\(id)/reset", method: "POST", body: nil))
        return one.trigger
    }

    func deleteTrigger(_ id: Int64) async throws {
        struct Deleted: Decodable { let deleted: Int64 }
        let _: Deleted = try await send(request("/api/triggers/\(id)/delete", method: "POST", body: nil))
    }

    static func triggerWebhookURL(serverAddress: String, path: String) -> URL? {
        guard let base = validatedBaseURL(serverAddress),
              var endpoint = URLComponents(url: base, resolvingAgainstBaseURL: false) else { return nil }
        endpoint.user = nil
        endpoint.password = nil
        endpoint.fragment = nil
        endpoint.path = path
        return endpoint.url
    }
}

/// How a trigger reads in the app.
enum TriggerText {
    static func kind(_ source: String) -> String {
        switch source {
        case "page_watch": "Web page"
        case "email": "Email"
        case "webhook": "Webhook"
        case "github": "GitHub"
        case "health_probe": "Health check"
        case "routine_escalation": "Routine finding"
        default: source
        }
    }

    static func symbol(_ source: String) -> String {
        switch source {
        case "page_watch": "eye"
        case "email": "envelope"
        case "webhook": "antenna.radiowaves.left.and.right"
        case "github": "chevron.left.forwardslash.chevron.right"
        case "health_probe": "heart.text.square"
        default: "bolt"
        }
    }

    /// One line on what is being watched.
    static func detail(_ trigger: HerdrClient.Trigger) -> String {
        let config = trigger.config
        func text(_ key: String) -> String? { config[key]?.stringValue.flatMap { $0.isEmpty ? nil : $0 } }
        switch trigger.sourceKind {
        case "page_watch":
            let what: String = switch text("watch") {
            case "text_appears": "“\(text("text") ?? "")” appears"
            case "json_value": "\(text("field") ?? "value") changes"
            case "new_items": "new items"
            case "feed": "new feed entries"
            default: "page changes"
            }
            let host = text("url").flatMap { URL(string: $0)?.host() } ?? text("url") ?? ""
            return "\(host): \(what)" + (text("auth_entry") != nil ? " · signed in" : "")
        case "email":
            let mailbox = text("mailbox") ?? "INBOX"
            return "\(text("username") ?? "") · \(mailbox) on \(text("host") ?? "")"
        case "github":
            let watch: String = switch text("watch") {
            case "ci_success": "CI passes"
            case "pr_review_comments": "review changes"
            case "merge_conflict": "merge conflicts"
            case "labeled_issues": "labeled issues"
            default: "CI fails"
            }
            return "\(text("repo") ?? ""): \(watch)"
        case "health_probe":
            return text("probe").map { "\($0) check" } ?? "Health check"
        case "webhook":
            if case .array(let filters)? = config["filters"], !filters.isEmpty {
                return "Signed deliveries · \(filters.count) filter\(filters.count == 1 ? "" : "s")"
            }
            return "Signed deliveries"
        default:
            return kind(trigger.sourceKind)
        }
    }

    static func state(_ trigger: HerdrClient.Trigger) -> String {
        if trigger.circuitOpen { return "Stopped" }
        if !trigger.enabled { return "Paused" }
        return trigger.polls ? "Watching" : "Listening"
    }

    static func scope(_ scope: String) -> String {
        switch scope {
        case "draft_pr_or_brief": "Draft a fix or brief"
        case "auto_remediate_with_review": "Fix it, with review"
        default: "Investigate only"
        }
    }

    static func eventState(_ state: String) -> String {
        switch state {
        case "dispatched": "Sent to the bot"
        case "remediated": "Handled"
        case "failed": "Failed"
        case "escalated": "Needs you"
        case "suppressed": "Skipped (duplicate or daily cap)"
        default: state
        }
    }

    /// A Vault label made from the trigger name: letters, digits, spaces, dots, dashes, underscores.
    static func vaultLabel(_ name: String) -> String {
        let allowed = name.unicodeScalars.map { scalar -> Character in
            let c = Character(scalar)
            return (c.isASCII && (c.isLetter || c.isNumber || " ._-".contains(c))) ? c : "-"
        }
        let base = String(allowed).trimmingCharacters(in: .whitespaces).prefix(20)
        let suffix = String(UUID().uuidString.prefix(4)).lowercased()
        return (base.isEmpty ? "trigger" : String(base)) + "-" + suffix
    }
}

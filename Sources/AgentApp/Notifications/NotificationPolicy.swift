import Foundation

/// How SwarmHub filters macOS notifications. Defaults to `.criticalOnly` so only
/// decisions, approvals, and failures wake the user.
enum NotificationLevel: String, CaseIterable, Identifiable, Sendable {
    case criticalOnly
    case all
    case off

    var id: String { rawValue }

    static let preferenceKey = "notificationLevel"
    static let legacyEnabledKey = "notifications"
    static let defaultLevel: NotificationLevel = .criticalOnly

    var shortTitle: String {
        switch self {
        case .criticalOnly: "Critical only"
        case .all: "All replies"
        case .off: "Off"
        }
    }

    var caption: String {
        switch self {
        case .criticalOnly:
            "Decisions, approvals, and failures while \(AppConstants.name) is in the background."
        case .all:
            "Critical alerts plus every bot reply while \(AppConstants.name) is in the background."
        case .off:
            "No macOS notifications."
        }
    }

    /// Reads the active level from `UserDefaults`, migrating the legacy boolean
    /// `"notifications"` preference seamlessly (`true` → `.criticalOnly`, `false` → `.off`).
    static func current(in defaults: UserDefaults = .standard) -> NotificationLevel {
        if let raw = defaults.string(forKey: preferenceKey), let level = NotificationLevel(rawValue: raw) {
            return level
        }
        if defaults.object(forKey: legacyEnabledKey) != nil {
            return defaults.bool(forKey: legacyEnabledKey) ? .criticalOnly : .off
        }
        return defaultLevel
    }

    /// Persists the chosen level and keeps the legacy `"notifications"` boolean in sync.
    static func save(_ level: NotificationLevel, to defaults: UserDefaults = .standard) {
        defaults.set(level.rawValue, forKey: preferenceKey)
        defaults.set(level != .off, forKey: legacyEnabledKey)
    }
}

/// Semantic category of an event that may produce a macOS notification.
enum NotificationKind: Equatable, Sendable {
    /// Tool, command, vault, email, outbound, or terminal approval waiting for the user.
    case approval
    /// Open `choices` decision card asking the user to pick an option.
    case decision
    /// Error, delivery failure, auth/sign-in block, quota block, or crashed/stuck failure.
    case failure
    /// Explicit urgent / high-priority wake alert or goal/mission blocker.
    case urgentAlert
    /// Routine chat reply in a direct or group conversation.
    case routineReply
    /// Background helper completion, inter-bot FYI/status update, or routine mission/check-in report.
    case backgroundUpdate

    var isCritical: Bool {
        switch self {
        case .approval, .decision, .failure, .urgentAlert: true
        case .routineReply, .backgroundUpdate: false
        }
    }

    var reasonBadge: String? {
        switch self {
        case .approval: "Approval needed"
        case .decision: "Decision needed"
        case .failure: "Action failed"
        case .urgentAlert: "Urgent alert"
        case .routineReply, .backgroundUpdate: nil
        }
    }
}

/// Pure inputs to the notification gating policy so every rule is unit-testable without `NSApp`.
struct NotificationDecisionInput: Equatable, Sendable {
    var level: NotificationLevel
    var kind: NotificationKind
    var botNotificationsEnabled: Bool = true
    var groupIsMuted: Bool = false
    var isSilentReply: Bool = false
    var isAppActive: Bool = false
    var isViewingConversation: Bool = false
    /// Blocking choice cards with deadlines still alert even when the bot or group is muted.
    var bypassesConversationMute: Bool = false
}

enum NotificationPolicy {
    /// Returns whether a macOS notification should be posted for `input`.
    static func shouldNotify(_ input: NotificationDecisionInput) -> Bool {
        guard !input.isSilentReply else { return false }
        guard input.level != .off else { return false }
        if input.isAppActive || input.isViewingConversation { return false }
        if !input.bypassesConversationMute {
            guard input.botNotificationsEnabled, !input.groupIsMuted else { return false }
        }
        switch input.level {
        case .off:
            return false
        case .criticalOnly:
            return input.kind.isCritical
        case .all:
            return input.kind != .backgroundUpdate
        }
    }

    /// Formats the notification title and optional subtitle with bot name + clear reason prefix.
    static func header(botName: String, groupName: String?, kind: NotificationKind) -> (title: String, subtitle: String) {
        if let badge = kind.reasonBadge {
            return ("\(botName) · \(badge)", groupName ?? "")
        }
        if let groupName, !groupName.isEmpty {
            return ("\(botName) in \(groupName)", "")
        }
        return (botName, "")
    }
}

enum NotificationClassifier {
    /// Classifies a chat reply (direct or group) into its notification kind.
    static func classifyReply(_ content: String, isHelper: Bool = false) -> NotificationKind {
        if ChoiceFallback.blocksWork(content) { return .decision }
        if content.contains("```") {
            let blocks = ChatCardParser.parseVisibleReply(content)
            for block in blocks {
                switch block {
                case .choices, .multiChoices:
                    return .decision
                case .draft, .pageDraft:
                    return .approval
                case .markdown, .code, .image:
                    continue
                }
            }
        }
        return isHelper ? .backgroundUpdate : .routineReply
    }

    /// Classifies a server-synced team history entry (`HerdrClient.TeamPage.Entry`).
    static func classifyTeamHistoryItem(
        kind: String,
        code: String?,
        text: String,
        notify: Bool,
        isWarningTone: Bool,
        isHelper: Bool = false
    ) -> NotificationKind? {
        if kind == "person" { return nil }
        if isWarningTone { return .failure }
        if kind == "said" {
            let replyKind = classifyReply(text, isHelper: isHelper)
            if replyKind.isCritical { return replyKind }
            if code == "routine_result" || code == "direct_followup" {
                return .backgroundUpdate
            }
            return notify ? replyKind : nil
        }
        if kind == "message" {
            return .backgroundUpdate
        }
        if code == "urgent_alert" || code == "goal_blocked" || code == "mission_blocked" {
            return .urgentAlert
        }
        // A card the main bot had first is the person's now, and this is the first they hear of it.
        if code == "card_fallback" { return notify ? .decision : nil }
        return notify ? .backgroundUpdate : nil
    }

    /// Extracts a concise single-line summary for open choice cards (with or without a deadline).
    static func decisionBody(from content: String) -> String {
        let blocks = ChatCardParser.parseVisibleReply(content)
        for (index, block) in blocks.enumerated() {
            switch block {
            case .choices(let prompt, let options, _, _):
                var question = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
                if question.isEmpty, index > 0, case .markdown(let prose) = blocks[index - 1] {
                    question = prose.split(separator: "\n").last.map(String.init)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                }
                if !question.isEmpty { return question }
                if !options.isEmpty { return options.joined(separator: " / ") }
            case .multiChoices(let prompt, let options):
                var question = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
                if question.isEmpty, index > 0, case .markdown(let prose) = blocks[index - 1] {
                    question = prose.split(separator: "\n").last.map(String.init)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                }
                if !question.isEmpty { return question }
                if !options.isEmpty { return options.joined(separator: " / ") }
            default:
                continue
            }
        }
        return SwarmhubBlock.visibleText(content)
    }
}

/// Resolved payload handed to macOS notification delivery (or a unit-test capture closure).
struct BotNotificationPayload: Equatable, Sendable {
    let botID: UUID
    let botName: String
    let groupID: UUID?
    let groupName: String?
    let kind: NotificationKind
    let title: String
    let subtitle: String
    let body: String
    let threadIdentifier: String
}

/// Non-persisted notification state owned by `AppStore`.
struct NotificationBook {
    var notifiedApprovalKeys: Set<String> = []
    var notifiedVaultKeys: Set<String> = []
    /// The question to macOS is under way (`askToNotifyAfterReply`).
    var askingPermission = false
    /// The servers whose main bot decides some cards before the person sees them (`TeamPage.cardJarvisFirst`).
    var serversDecidingFirst: Set<String> = []
    /// How long an alert for a new card waits for the card's state, and how often it asks for it.
    var cardStateWait: (total: Duration, step: Duration) = (.seconds(3), .milliseconds(500))
    /// Test hook: stands in for macOS's own permission question.
    var permission: NotificationPermission?
    /// Test hook: when set, receives every accepted notification payload instead of calling `UNUserNotificationCenter`.
    var deliver: (@MainActor (BotNotificationPayload) -> Void)?
}

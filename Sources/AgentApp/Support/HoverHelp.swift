import Foundation
import SwarmHubCore

/// What the short numbers, letters and symbols of the main window mean, in words, for their tooltips (#todo-7938).
/// Pure text from values the views already hold. Texts beside translated ones are translated too; the message box's
/// load and quota are English in the app, and so are their tooltips.
enum HoverHelp {
    private static func lines(_ parts: String?...) -> String {
        parts.compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: "\n")
    }

    // MARK: Server

    /// "1m load 5.46": what is measured, how much of the machine that is, and what it means.
    static func serverLoad(average: Double?, cores: Int? = nil, server: String, isLoading: Bool = false, locale: Locale = .current) -> String {
        let meaning = "How much work was running or waiting for the CPU, averaged over the last minute."
        guard let average else {
            return lines(isLoading ? "Reading the server load of \(server)…" : "\(server) has not reported its server load.", meaning)
        }
        let value = average.formatted(.number.locale(locale).precision(.fractionLength(2)))
        let title = "Server load on \(server): \(value) (1-minute average)"
        guard let cores, cores > 0,
              let percent = ServerLoadSnapshot(oneMinuteLoadAverage: average, cpuCores: cores).cpuLoadPercent else {
            return lines(title, meaning, "The closer it gets to the number of CPU cores, the busier the server is.")
        }
        let state = switch percent {
        case ..<70: "The server has room to spare."
        case ..<100: "The server is busy."
        default: "The server has more work than its cores can run at once, so replies can be slower."
        }
        return lines(title, "About \(percent)% of its \(cores == 1 ? "1 CPU core" : "\(cores) CPU cores"). \(state)", meaning)
    }

    /// "5 (0b · 5h)": the breakdown in words, then what the letters stand for. Nobody at work shows no letters.
    static func workingAgents(_ counts: WorkingAgentCounts, locale: String? = nil) -> String {
        lines(counts.summary(locale: locale),
              counts.total == 0 ? nil : L10n.tr("b = bots answering in their own chat, h = helpers doing a task for a bot. Idle ones are not counted.", locale: locale))
    }

    enum ServerCount { case agents, helpers }

    /// "A 2" and "H 5" in the sidebar's usage panel.
    static func serverCount(_ value: Int?, of kind: ServerCount, server: String) -> String {
        guard let value else {
            return "\(kind == .agents ? "A = agents" : "H = helpers"). \(server) has not reported how many are working."
        }
        return switch kind {
        case .agents: "A = agents: \(value) \(value == 1 ? "bot session is" : "bot sessions are") working on \(server) now"
        case .helpers: "H = helpers: \(value) \(value == 1 ? "helper is" : "helpers are") working for bots on \(server) now"
        }
    }

    static let cpuLine = "Average load over the last 1, 5 and 15 minutes, then the 1-minute load as a percentage of all CPU cores (c = cores)."
    static let memoryLine = "Memory in use out of all memory on this server. “Core” is what SwarmHub’s own service uses."
    static let activityLine = "Bot and helper sessions that are working now, as this server counts them."
    static let workingLine = "Bots answering in their own chat, and helpers doing a task for a bot. Idle ones are not counted."

    // MARK: Usage limits

    static let quotaMeaning = "Each provider limits use within a time window, such as 5 hours or a week. At 100% it can refuse work until the window resets."

    /// One window: "Weekly limit: 36% used, 64% left" and when it starts again.
    static func quotaWindow(_ window: AIQuota.Window, locale: Locale = .current, timeZone: TimeZone = .current) -> String {
        let used = min(max(window.usedPercent, 0), 100), name = AIQuota.name(of: window)
        let reset = window.resetDate.map {
            "Resets " + ComposerModelQuotaProjection.QuotaReading.formatReset($0, locale: locale, timeZone: timeZone)
        }
        return lines("\(name == "Limit" ? "Usage limit" : name + " limit"): \(used)% used, \(100 - used)% left", reset)
    }

    /// The meters in the sidebar's usage panel: the selected bot's account, or every account that is shown.
    static func quotaFooter(_ quotas: [AIQuota.Row], selected: AIQuota.Row?, locale: Locale = .current, timeZone: TimeZone = .current) -> String {
        let shown = (selected.map { [$0] } ?? quotas).compactMap { row in
            (row.quota.weekly ?? row.quota.shortWindow).map {
                "\(row.quota.provider) (\(row.sourceLabel))\n" + quotaWindow($0, locale: locale, timeZone: timeZone)
            }
        }
        return lines("AI usage limits", shown.joined(separator: "\n"), quotaMeaning, "Click for all AI usage limits")
    }

    // MARK: Session

    /// "45% ctx" and its meter. The token counts are missing in a sample chat.
    static func contextWindow(percent: Int, used: Int64? = nil, window: Int64? = nil, locale: Locale = .current) -> String {
        let tokens: String? = if let used, let window {
            "\(used.formatted(.number.locale(locale))) of \(window.formatted(.number.locale(locale))) tokens"
        } else { nil }
        return lines("Context window: \(percent)% full", tokens,
                     "How much of this session the model can keep in mind at once. When it is almost full, summarize the chat to continue in a fresh session.")
    }

    static let estimatedCost = "Estimated cost of this session so far, in US dollars"
    static let totalTokens = "All tokens this session has used so far, not only those in its context window now"

    // MARK: Chats

    /// What a place of the chat list, or the state of a chat, means.
    static func place(_ place: ListPlace, locale: String? = nil) -> String {
        switch place {
        case .needsYou: L10n.tr("Waiting for your answer or decision.", locale: locale)
        case .working: L10n.tr("Working on something right now.", locale: locale)
        case .finished: L10n.tr("Has news you have not read yet.", locale: locale)
        case .resting: L10n.tr("Idle and ready for your next message.", locale: locale)
        case .sleeping: L10n.tr("Asleep. Wakes when you write.", locale: locale)
        }
    }

    /// The short time in a chat's row, "12 min": what has lasted that long. `moment` is the full date.
    static func chatTime(_ place: ListPlace, moment: String, locale: String? = nil) -> String {
        switch place {
        case .needsYou: L10n.tr("Waiting for you since: %@", moment, locale: locale)
        case .working: L10n.tr("Working since: %@", moment, locale: locale)
        case .finished, .resting, .sleeping: L10n.tr("Last message: %@", moment, locale: locale)
        }
    }

    /// The bot's sentence on the message box: the whole of it, and what stands behind it when it says little.
    static func standing(_ line: String, place: ListPlace, sentence: String, waking: Bool, queued: Bool = false, locale: String? = nil) -> String {
        if place == .needsYou { return lines(line, sentence == line ? nil : sentence) }
        if queued { return lines(line, L10n.tr("Your message is waiting to be delivered. The bot starts as soon as it has it.", locale: locale)) }
        return lines(line, waking ? L10n.tr("Its session is starting. It begins as soon as it is ready.", locale: locale) : nil)
    }

    /// One of the places over the list. In a low window it is an icon, so its name and count come first.
    static func sidebarPlace(title: String, count: String?, help: String, low: Bool) -> String {
        guard low else { return help }
        let name = title + (count.map { " (" + $0 + ")" } ?? "")
        return help.hasPrefix(title) ? lines(count == nil ? nil : name, help) : lines(name, help)
    }

    // MARK: Helpers and scripts

    static func terminalPreview(_ title: String) -> String { "Preview terminal for \(title): shows its live output in Details" }

    /// The time in a helper's row runs while it works and then stands still.
    static func sessionTime(working: Bool) -> String {
        working ? "Time since this session started" : "Time from this session’s start to its end or answer"
    }

    static func stepTime(running: Bool) -> String { running ? "Time since this step started" : "Time this step took" }

    /// A script the bot left running: what it is, the command itself, and since when.
    static func backgroundCommand(_ command: HerdrClient.BackgroundCommand, started: String?, locale: String? = nil) -> String {
        [L10n.tr("Runs in the background: %@", command.tooltip, locale: locale),
         started.map { L10n.tr("Running since: %@", $0, locale: locale) }].compactMap { $0 }.joined(separator: "\n\n")
    }
}

extension Date {
    /// The full date and time a tooltip gives for a short time such as "3h".
    var hoverMoment: String { formatted(date: .complete, time: .shortened) }

    /// Nil for a missing or unset server time.
    static func hoverMoment(ms: Int64?) -> String? {
        ms.flatMap { $0 > 0 ? Date(timeIntervalSince1970: Double($0) / 1000).hoverMoment : nil }
    }
}

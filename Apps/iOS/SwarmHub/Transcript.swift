import Foundation

/// One line of a bot's chat on the phone.
struct ChatLine: Identifiable, Equatable, Sendable {
    enum Role: Equatable, Sendable { case person, bot, system }
    let id: String
    let role: Role
    let text: String
    let atMs: Int64
    /// What the person answered, when the line is an answer to a question card.
    var answering: String? = nil
    /// A question card in a bot's reply: the question and its options.
    var choices: Choices? = nil
    /// The line has not reached the agent (yet).
    var pending: Bool = false
    var delivery: MessageDelivery? = nil
    /// Retain the identity of a local bubble when its journal row arrives.
    var localID: String? = nil
    /// The server's journal row ID when this line came from session history.
    var journalID: Int? = nil
    /// The journal row ID of the user message this bot reply answers, when reported.
    var replyToID: Int? = nil
    /// A short excerpt of the user message this bot reply answers, when reported.
    var replyToExcerpt: String? = nil
    /// The journal row ID of the bot reply that answered this user message, when reported.
    var answerID: Int? = nil
    /// Local image attachments for optimistic/pending outbox bubbles.
    var attachments: [TaskAttachment] = []
    /// Attachment filenames parsed from server history when local image bytes are absent.
    var attachmentNames: [String] = []
    /// Structured inter-bot exchange metadata rendered with `BotExchangeCardView`.
    var exchange: BotExchangeInfo? = nil
    /// State of a server-backed email draft card (`suggested`, `reviewed`, `sending`, `sent`, `uncertain`, `dismissed`).
    var emailDraftState: String? = nil
    /// Server message/journal ID for a server-backed email draft card.
    var messageID: Int? = nil
    /// All journal row IDs of user messages answered by this bot reply, when reported as a batch.
    var replyToIDs: [Int] = []
    /// The finished plan of the work this line answers, or of a message that got no answer.
    var plan: TurnPlan? = nil
    /// The line says why a Claude turn failed; it is no answer of the bot.
    var isClaudeError: Bool = false
    var displayID: String { localID ?? id }

    struct Choices: Equatable, Sendable {
        let prompt: String
        let options: [String]
        var recommended: String? = nil
        var isMultiple: Bool = false
    }
}

/// Turns what the server keeps into what a person reads: their own messages without the app's wrapping, the bot's
/// replies without hidden blocks and report lines, and what the workspace typed by itself as short system lines.
enum Transcript {
    static let firstTaskMarker = "\n\nMy first message:\n"
    static let currentUserMessageMarker = "\n\nCurrent user message:\n"
    static let instructionsLead = "Standing instructions for this whole conversation:\n"
    static let launchMessagePrefix = "Apply the standing_instructions in this JSON to the current_task: "
    static let resultsHintFooter = "To share a finished file, move it into the folder named by the SWARMHUB_RESULTS environment variable after writing it. SwarmHub will add it to this conversation."
    static let deferredBotsLead = "Messages from other bots (no reply needed):"
    static let deferredNoticesLead = "SwarmHub notices (no reply needed):"
    static let givenBackLead = "Open hand-offs given back to you after your session ended (they need your report):"
    static let deferredTaskSeparator = "\n\n---\n\nYour task:\n\n"
    static let personBackgroundSeparator = "\n\n---\n\nBackground notices (for context; answer the person's message above first):\n\n"
    static let openTodosLead = "Open persistent Todos (use `todo_list` for the queue):"
    static let dynamicContextLead = "[SwarmHub current state]"
    static let standingRulesLead = "[Standing Rules"
    static let standingRulesEnd = "[/Standing Rules]"
    static let matchedPlaybookLead = "[Matched Playbook: "
    static let matchedPlaybookEnd = "[/Matched Playbook]"
    static let carryOverLead = "The chat so far, carried over from your previous session"
    static let deliveryReadLead = "Read the full task with MCP bot_delivery_read"

    /// The first task of a new agent, as the Mac app writes it: the bot's standing instructions, then the message.
    static func firstTask(_ text: String, instructions: String) -> String {
        let rules = instructions.trimmingCharacters(in: .whitespacesAndNewlines)
        return rules.isEmpty ? text : instructionsLead + String(decoding: rules.utf8.prefix(14_000), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines) + firstTaskMarker + text
    }

    /// The answer to a question card, as the Mac app sends it.
    static func answer(_ option: String, to prompt: String, from bot: String) -> String {
        "In reply to “\(bot): \(prompt)”\n\(option)"
    }

    /// Splits an `"In reply to “QUOTE”\nANSWER"` message into `(quote, answer)`, if present.
    static func splitAnswerQuote(_ text: String) -> (answering: String, body: String)? {
        guard text.hasPrefix("In reply to “"), let end = text.range(of: "”\n") else { return nil }
        let quoted = String(text[text.index(text.startIndex, offsetBy: 13)..<end.lowerBound])
        let answer = String(text[end.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        return (quoted, answer)
    }

    /// Normalizes a choice question the same way as macOS `ChoiceLifecycle.sameQuestion` and server `card_life`.
    static func normalizedQuestion(_ question: String) -> String {
        var text = question.lowercased().split(whereSeparator: \.isWhitespace).joined(separator: " ")
        while let last = text.last, "?.!: ".contains(last) { text.removeLast() }
        return text
    }

    /// Whether a quoted `"Bot: Question"` string answers a choice card with `prompt`.
    static func matchesChoiceQuote(_ answering: String, prompt: String) -> Bool {
        let normalizedPrompt = normalizedQuestion(prompt)
        guard !normalizedPrompt.isEmpty, let colon = answering.range(of: ": ") else { return false }
        let speaker = answering[..<colon.lowerBound].trimmingCharacters(in: .whitespaces)
        guard !speaker.isEmpty, speaker.count <= 64, !speaker.contains("\n") else { return false }
        let asked = String(answering[colon.upperBound...]).trimmingCharacters(in: .whitespaces)
        if asked.hasPrefix("…") {
            let suffix = normalizedQuestion(String(asked.dropFirst()))
            return !suffix.isEmpty && normalizedPrompt.hasSuffix(suffix)
        }
        let normalizedAsked = normalizedQuestion(asked)
        if normalizedAsked == normalizedPrompt { return true }
        // Match legacy iOS quotes that leaked trailing `recommended:`/`default:` metadata into the prompt.
        for marker in [" recommended:", " default:", " deadline:"] {
            if let range = normalizedAsked.range(of: marker) {
                var head = String(normalizedAsked[..<range.lowerBound])
                while let last = head.last, "?.!: ".contains(last) { head.removeLast() }
                if head == normalizedPrompt { return true }
            }
        }
        return false
    }

    static func lines(from items: [HistoryPage.Item], receiverName: String = "") -> [ChatLine] {
        items.flatMap { lines(from: $0, receiverName: receiverName) }
    }

    static func lines(from item: HistoryPage.Item, receiverName: String = "") -> [ChatLine] {
        let id = "h\(item.id)"
        switch item.kind {
        case "task":
            let fileNames = (item.files ?? []).map(\.name)
            return tasks(item.text, id: id, at: item.atMs, state: item.state, fileNames: fileNames, receiverName: receiverName).map { original in
                var line = original
                line.journalID = item.id
                if line.role == .person {
                    line.delivery = MessageDelivery(journalState: item.state, detail: item.detail)
                    line.answerID = item.answerId
                    line.plan = finishedPlan(of: item)
                }
                return line
            }
        case "reply":
            let replyToID = item.replyToId ?? item.replyToIds?.first
            let replyToIDs = item.replyToIds ?? []
            if item.isClaudeError {
                // Shown as it is: an error can quote a request, and nothing in it is a card of the bot.
                let text = item.text.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !text.isEmpty else { return [] }
                return [ChatLine(id: id, role: .bot, text: text, atMs: item.atMs,
                                 journalID: item.id, replyToID: replyToID, replyToExcerpt: item.replyToExcerpt,
                                 replyToIDs: replyToIDs, plan: finishedPlan(of: item), isClaudeError: true)]
            }
            if let draftState = item.emailDraft?.trimmingCharacters(in: .whitespacesAndNewlines), !draftState.isEmpty {
                let (parsedText, choices) = reply(item.text)
                let cleanedText = parsedText == "An email draft was suggested." ? "" : parsedText
                return [ChatLine(
                    id: id,
                    role: .bot,
                    text: cleanedText,
                    atMs: item.atMs,
                    choices: choices,
                    journalID: item.id,
                    replyToID: replyToID,
                    replyToExcerpt: item.replyToExcerpt,
                    emailDraftState: draftState,
                    messageID: item.id,
                    replyToIDs: replyToIDs
                )]
            }
            let (text, choices) = reply(item.text)
            guard !text.isEmpty || choices != nil else { return [] }
            return [ChatLine(id: id, role: .bot, text: text, atMs: item.atMs, choices: choices,
                             journalID: item.id, replyToID: replyToID, replyToExcerpt: item.replyToExcerpt,
                             replyToIDs: replyToIDs, plan: finishedPlan(of: item))]
        default:
            return []
        }
    }

    private static func finishedPlan(of item: HistoryPage.Item) -> TurnPlan? {
        item.plan.flatMap { $0.isEnded && !$0.isEmpty ? $0 : nil }
    }

    static func line(_ item: HistoryPage.Item, receiverName: String = "") -> ChatLine? {
        lines(from: item, receiverName: receiverName).first
    }

    static func task(_ raw: String, id: String, at: Int64, state: String, fileNames: [String] = [], receiverName: String = "") -> ChatLine? {
        tasks(raw, id: id, at: at, state: state, fileNames: fileNames, receiverName: receiverName).first
    }

    /// Parses one session journal task row (`kind == "task"`) into one or more `ChatLine`s.
    /// Batched deferred bot tells/notices (`HerdrWorkspace/src/bots/desk.rs`) and background riders
    /// expand into individual `.system` bot-exchange cards or compact system lines so they never
    /// fall through as blue outgoing `.person` chat bubbles.
    static func tasks(_ raw: String, id: String, at: Int64, state: String, fileNames: [String] = [], receiverName: String = "") -> [ChatLine] {
        let unwrapped = unwrapTaskEnvelope(raw, id: id, at: at)
        switch unwrapped {
        case .standaloneSystem(let line):
            return [line]
        case .body(var text):
            // Person message with trailing background riders (`with_person_deferred`).
            if let sep = text.range(of: personBackgroundSeparator) {
                let headRaw = String(text[..<sep.lowerBound])
                let ridersRaw = stripTrailingWorkspaceFooters(String(text[sep.upperBound...]))
                let headLines = parseTaskContent(
                    stripTrailingWorkspaceFooters(headRaw),
                    id: id,
                    at: at,
                    state: state,
                    fileNames: fileNames,
                    receiverName: receiverName
                )
                let riderLines = parseDeferredGroups(
                    ridersRaw,
                    idPrefix: "\(id)#r",
                    at: at,
                    receiverName: receiverName
                )
                return assignSubIDs(headLines + riderLines, baseID: id)
            }

            text = stripTrailingWorkspaceFooters(text)
            return parseTaskContent(text, id: id, at: at, state: state, fileNames: fileNames, receiverName: receiverName)
        }
    }

    private enum UnwrappedTask {
        case standaloneSystem(ChatLine)
        case body(String)
    }

    private static let handoffLeads = [
        "[SwarmHub handoff ",
        "[SwarmHub chat handoff ",
    ]

    private static let preambleLeads = [
        "Standing instructions",
        "Standing operational approvals:",
        "Choice cards for the person",
        "Drafts for approval",
        "Page drafts for review",
        "SwarmHub team commands:",
        "Merging and releasing:",
        "For a model change, end with this block.",
        "The person may be asking you to change which agent program or model",
        "Offer sleep for idle/noisy peers",
        "You are the main bot here.",
        "You cannot create bots yourself:",
        "Delegate a self-contained task in your shell",
        "To message another bot on this server",
        "Bots you can write to on this server right now:",
        "About the person you work for (SwarmHub keeps this",
        "SwarmHub keeps a short text about the person",
        "Your workspace role is read-only document review.",
        "swarmhub-herdr project list",
        "[SwarmHub notes",
        "[SwarmHub current state]",
    ]

    private static let currentUserMessageSeparators = [
        "\n\nCurrent user message:\n",
        "\r\n\r\nCurrent user message:\r\n",
    ]

    private static let envelopeSeparators = [
        "\n\nMy first message:\n",
        "\r\n\r\nMy first message:\r\n",
    ] + currentUserMessageSeparators

    private static func unwrapLaunchTaskJSON(_ text: String) -> String? {
        guard text.hasPrefix(launchMessagePrefix) else { return nil }
        let jsonPart = String(text.dropFirst(launchMessagePrefix.count))
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard let data = jsonPart.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let currentTask = object["current_task"] as? String else { return nil }
        return currentTask
    }

    private static func splitFirstEnvelopeSeparator(_ text: String) -> (prefix: String, payload: String)? {
        var earliest: Range<String.Index>?
        for separator in envelopeSeparators {
            if let range = text.range(of: separator) {
                if earliest == nil || range.lowerBound < earliest!.lowerBound {
                    earliest = range
                }
            }
        }
        guard let earliest else { return nil }
        return (String(text[..<earliest.lowerBound]), String(text[earliest.upperBound...]))
    }

    private static func splitLastSeparator(_ text: String, separators: [String]) -> (prefix: String, payload: String)? {
        var latest: Range<String.Index>?
        for separator in separators {
            if let range = text.range(of: separator, options: .backwards) {
                if latest == nil || range.upperBound > latest!.upperBound {
                    latest = range
                }
            }
        }
        guard let latest else { return nil }
        return (String(text[..<latest.lowerBound]), String(text[latest.upperBound...]))
    }

    private static func unwrapTaskEnvelope(_ raw: String, id: String, at: Int64) -> UnwrappedTask {
        var text = raw
        for _ in 0..<10 {
            let before = text
            text = BotExchangeInfo.stripFirstRunPrefix(text)

            if let unwrapped = unwrapLaunchTaskJSON(text) {
                text = unwrapped
                continue
            }

            if handoffLeads.contains(where: { text.hasPrefix($0) }) {
                if let split = splitLastSeparator(text, separators: currentUserMessageSeparators) {
                    text = split.payload
                    continue
                }
                return .standaloneSystem(ChatLine(id: id, role: .system, text: "Conversation handoff", atMs: at))
            }

            // Carry-over summary prepended on model switch (`quota_fallback.rs:906`).
            // Check before `preambleLeads` so quoted markers inside the summary do not split prematurely.
            if text.hasPrefix(carryOverLead) {
                if let split = text.range(of: "\n\n---\n\n") {
                    text = String(text[split.upperBound...])
                    continue
                } else {
                    return .standaloneSystem(ChatLine(id: id, role: .system, text: "Carried-over conversation context", atMs: at))
                }
            }

            if preambleLeads.contains(where: { text.hasPrefix($0) }),
               let split = splitFirstEnvelopeSeparator(text) {
                text = split.payload
                continue
            }

            if text.hasPrefix(instructionsLead) {
                if let next = stripStandingInstructionsToWorkspaceBlock(text) {
                    text = next
                    continue
                }
            }

            // The workspace's standing notes go before the first thing it types to a new agent: show what follows them.
            if text.hasPrefix("[SwarmHub notes") {
                let parts = text.components(separatedBy: "\n\n")
                if let firstBody = parts.indices.dropFirst().first(where: {
                    let part = parts[$0]
                    return !part.isEmpty && !part.hasPrefix("-") && !part.hasPrefix(" ") && !part.hasPrefix("[Bot Memory:")
                }) {
                    text = parts[firstBody...].joined(separator: "\n\n")
                } else {
                    return .standaloneSystem(ChatLine(id: id, role: .system, text: "SwarmHub notes for this bot", atMs: at))
                }
            }

            if text.hasPrefix("[Bot Memory:") {
                let parts = text.components(separatedBy: "\n\n")
                if let firstBody = parts.indices.dropFirst().first(where: {
                    let part = parts[$0]
                    return !part.isEmpty && !part.hasPrefix("-") && !part.hasPrefix(" ")
                }) {
                    text = parts[firstBody...].joined(separator: "\n\n")
                } else {
                    return .standaloneSystem(ChatLine(id: id, role: .system, text: "Bot memory", atMs: at))
                }
            }

            // Leading unanswered-user-questions rider injected by `desk.rs:2729` ahead of an outcome.
            if text.hasPrefix("[SwarmHub] Unanswered user message(s):"),
               let split = text.range(of: "\n\n") {
                let remainder = String(text[split.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
                if !remainder.isEmpty {
                    text = remainder
                }
            }

            // Leading `[Standing Rules — follow on every turn] ... [/Standing Rules]` block (`playbooks.rs`).
            if text.hasPrefix(standingRulesLead) {
                if let stripped = stripLeadingStandingRules(text) {
                    text = stripped
                } else {
                    return .standaloneSystem(ChatLine(id: id, role: .system, text: "Standing rules", atMs: at))
                }
            }

            // Leading `[Matched Playbook: ...]` metadata blocks (`playbooks.rs:143`).
            if text.hasPrefix(matchedPlaybookLead) {
                if let stripped = stripLeadingMatchedPlaybooks(text) {
                    text = stripped
                } else {
                    return .standaloneSystem(ChatLine(id: id, role: .system, text: "Matched playbook", atMs: at))
                }
            }

            // Leading `[SwarmHub message #<id>]\n` tag prepended to person turns (`main.rs:3500`).
            if let stripped = stripSwarmHubMessageTag(text) {
                text = stripped
            }

            // The workspace adds the person's time zone to what is typed; it is not part of what they wrote.
            text = stripProfile(text)
            if text == before { break }
        }
        return .body(text)
    }

    private static let playbookHeadings = [
        "## Canonical State",
        "## Preflight",
        "## Steps",
        "## Known Error Recovery",
    ]

    private static func stripSwarmHubMessageTag(_ text: String) -> String? {
        let prefix = "[SwarmHub message #"
        guard text.hasPrefix(prefix), let close = text.range(of: "]\n") else { return nil }
        let idSlice = text[text.index(text.startIndex, offsetBy: prefix.count)..<close.lowerBound]
        guard !idSlice.isEmpty, idSlice.allSatisfy(\.isNumber) else { return nil }
        return String(text[close.upperBound...])
    }

    private static func stripStandingInstructionsToWorkspaceBlock(_ text: String) -> String? {
        guard text.hasPrefix(instructionsLead) else { return nil }
        let afterLead = String(text.dropFirst(instructionsLead.count))
        let searchRegion: String
        let trailingBackground: String
        if let sep = afterLead.range(of: personBackgroundSeparator) {
            searchRegion = String(afterLead[..<sep.lowerBound])
            trailingBackground = String(afterLead[sep.lowerBound...])
        } else {
            searchRegion = afterLead
            trailingBackground = ""
        }
        let parts = searchRegion.components(separatedBy: "\n\n")
        guard parts.count >= 2 else { return nil }
        for index in 1..<parts.count {
            let candidate = parts[index]
            if isWorkspaceBlockStart(candidate) {
                return parts[index...].joined(separator: "\n\n") + trailingBackground
            }
        }
        return nil
    }

    private static func stripLeadingStandingRules(_ text: String) -> String? {
        guard text.hasPrefix(standingRulesLead) else { return nil }
        if let close = text.range(of: standingRulesEnd) {
            let remainder = String(text[close.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            return remainder.isEmpty ? nil : remainder
        }
        // Fallback for unclosed `[Standing Rules ...]` blocks: jump only to the next workspace/message block,
        // never leaking trailing rule paragraphs into visible chat text.
        let parts = text.components(separatedBy: "\n\n")
        guard parts.count >= 2 else { return nil }
        for index in 1..<parts.count {
            let candidate = parts[index]
            if stripSwarmHubMessageTag(candidate) != nil
                || (isWorkspaceBlockStart(candidate) && !candidate.hasPrefix(standingRulesLead))
            {
                let remainder = parts[index...].joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
                return remainder.isEmpty ? nil : remainder
            }
        }
        return nil
    }

    private static func stripLeadingMatchedPlaybooks(_ text: String) -> String? {
        // Never scan past a person message into trailing `Background notices` riders.
        if let sep = text.range(of: personBackgroundSeparator) {
            let head = String(text[..<sep.lowerBound])
            let suffix = String(text[sep.lowerBound...])
            guard let strippedHead = stripLeadingMatchedPlaybooksFromHead(head) else { return nil }
            return strippedHead + suffix
        }
        return stripLeadingMatchedPlaybooksFromHead(text)
    }

    private static func stripLeadingMatchedPlaybooksFromHead(_ text: String) -> String? {
        let searchStart = text.index(text.startIndex, offsetBy: matchedPlaybookLead.count)
        let nextLead = text.range(of: matchedPlaybookLead, range: searchStart..<text.endIndex)
        if let close = text.range(of: matchedPlaybookEnd),
           nextLead == nil || close.lowerBound < nextLead!.lowerBound
        {
            let remainder = String(text[close.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            return remainder.isEmpty ? nil : remainder
        }

        let parts = text.components(separatedBy: "\n\n")
        guard parts.count >= 2 else { return nil }
        // Prefer jumping straight to the next unmistakable workspace/exchange block or `[SwarmHub message #...]` tag when present.
        for index in 1..<parts.count {
            let candidate = parts[index]
            if candidate == "---" { break }
            if stripSwarmHubMessageTag(candidate) != nil
                || (isWorkspaceBlockStart(candidate)
                    && !candidate.hasPrefix(matchedPlaybookLead)
                    && !candidate.hasPrefix("[STALE PLAYBOOK"))
            {
                return parts[index...].joined(separator: "\n\n")
            }
        }
        // Otherwise consume leading `[Matched Playbook: ...]` block(s) ahead of a person message,
        // handling both single-paragraph playbooks and multi-paragraph structured playbooks
        // (`## Canonical State` .. `## Known Error Recovery`), without swallowing the person's text.
        var index = 0
        while index < parts.count && parts[index].hasPrefix(matchedPlaybookLead) {
            let headerParagraph = parts[index]
            let isStructured = headerParagraph.contains("\n## Canonical State")
                || (index + 1 < parts.count && parts[index + 1].hasPrefix("## Canonical State"))
                || (index + 2 < parts.count
                    && parts[index + 1].hasPrefix("[STALE PLAYBOOK")
                    && parts[index + 2].hasPrefix("## Canonical State"))
            index += 1

            // Multiple matched playbooks are always adjacent at the front; consume up to the next header.
            if let nextPlaybook = parts[index...].firstIndex(where: { $0.hasPrefix(matchedPlaybookLead) }) {
                index = nextPlaybook
                continue
            }

            if index < parts.count && parts[index].hasPrefix("[STALE PLAYBOOK") {
                index += 1
            }

            if isStructured {
                var nextHeadingSlot = headerParagraph.contains("\n## Canonical State") ? 1 : 0
                while index < parts.count && nextHeadingSlot < playbookHeadings.count {
                    let remainingHeadings = playbookHeadings[nextHeadingSlot...]
                    if let matchedOffset = remainingHeadings.indices.first(where: { hIdx in
                        parts[index].hasPrefix(playbookHeadings[hIdx])
                    }) {
                        index += 1
                        nextHeadingSlot = matchedOffset + 1
                    } else if let futureHeadingIdx = parts[(index + 1)...].firstIndex(where: { part in
                        remainingHeadings.contains(where: { part.hasPrefix($0) })
                    }) {
                        index = futureHeadingIdx
                    } else {
                        break
                    }
                }
            }
        }
        guard index < parts.count else { return nil }
        let remainder = parts[index...].joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
        return remainder.isEmpty ? nil : remainder
    }

    private static func stripTrailingWorkspaceFooters(_ text: String) -> String {
        var result = text
        for _ in 0..<6 {
            let before = result
            result = stripTrailingTodoBlock(result)
            result = stripTrailingDynamicContextBlock(result)
            result = stripTrailingResultsHint(result)
            if result == before { break }
        }
        return result
    }

    private static func stripTrailingResultsHint(_ text: String) -> String {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let marker = "\n\n" + resultsHintFooter
        guard trimmed.hasSuffix(marker) else { return text }
        return String(trimmed.dropLast(marker.count)).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func stripTrailingTodoBlock(_ text: String) -> String {
        let marker = "\n\n" + openTodosLead
        guard let range = text.range(of: marker, options: .backwards) else { return text }
        let afterHeader = String(text[range.upperBound...])
        let lines = afterHeader.components(separatedBy: "\n")
        guard let firstLine = lines.first, firstLine.trimmingCharacters(in: .whitespaces).isEmpty else { return text }
        // Verify that the lines following the marker belong to the todo footer (bullets / closing agent hint).
        var idx = 1
        while idx < lines.count {
            let trimmed = lines[idx].trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty || trimmed.hasPrefix("- ") || trimmed.hasPrefix("Before finishing your turn, ") {
                idx += 1
            } else {
                break
            }
        }
        let head = String(text[..<range.lowerBound])
        if idx >= lines.count {
            return head.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let tail = lines[idx...].joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        return tail.isEmpty ? head.trimmingCharacters(in: .whitespacesAndNewlines) : head + "\n\n" + tail
    }

    private static func stripTrailingDynamicContextBlock(_ text: String) -> String {
        let marker = "\n\n" + dynamicContextLead
        guard let range = text.range(of: marker, options: .backwards) else { return text }
        let head = String(text[..<range.lowerBound])
        let afterMarker = String(text[range.upperBound...])
        guard afterMarker.isEmpty || afterMarker.hasPrefix("\n") else { return text }
        // `[SwarmHub current state]` is appended at the tail of Turn 1 (optionally followed only by
        // `Before finishing your turn, ...` or other workspace footers), and may span multiple paragraphs
        // when standing mission / browser box notes contain blank lines.
        let paragraphs = afterMarker.components(separatedBy: "\n\n").dropFirst()
        let nonFooter = paragraphs.filter { paragraph in
            let trimmed = paragraph.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { return false }
            return !trimmed.hasPrefix("- ")
                && !trimmed.hasPrefix("Before finishing your turn, ")
                && !trimmed.hasPrefix("Standing mission")
                && !trimmed.hasPrefix("Your standing mission")
                && !trimmed.hasPrefix("Browser Box")
                && !trimmed.hasPrefix(openTodosLead)
                && !trimmed.hasPrefix(resultsHintFooter)
        }
        if nonFooter.isEmpty {
            return head.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return head.trimmingCharacters(in: .whitespacesAndNewlines) + "\n\n" + nonFooter.joined(separator: "\n\n")
    }

    private static func parseTaskContent(_ raw: String, id: String, at: Int64, state: String, fileNames: [String], receiverName: String) -> [ChatLine] {
        let unwrapped = unwrapTaskEnvelope(raw, id: id, at: at)
        let text: String
        switch unwrapped {
        case .standaloneSystem(let line):
            return [line]
        case .body(let body):
            text = stripTrailingWorkspaceFooters(body)
        }

        // Deferred rider batch (standalone OR followed by `\n\n---\n\nYour task:\n\n<primary>`).
        if startsWithDeferredGroupHeader(text) {
            if let sep = text.range(of: deferredTaskSeparator) {
                let deferredPart = String(text[..<sep.lowerBound])
                let primaryPart = String(text[sep.upperBound...])
                let riderLines = parseDeferredGroups(deferredPart, idPrefix: "\(id)#", at: at, receiverName: receiverName)
                let primaryLines = parseTaskContent(primaryPart, id: id, at: at, state: state, fileNames: fileNames, receiverName: receiverName)
                return assignSubIDs(riderLines + primaryLines, baseID: id)
            } else {
                let riderLines = parseDeferredGroups(text, idPrefix: "\(id)#", at: at, receiverName: receiverName)
                return assignSubIDs(riderLines, baseID: id)
            }
        }

        // Merged workspace notices/outcomes joined by `SECTION = "\n\n---\n\n"` (`desk.rs:2803`).
        if text.contains("\n\n---\n\n") {
            let sections = text.components(separatedBy: "\n\n---\n\n")
            if sections.count > 1, sections.allSatisfy({ isWorkspaceTaskSection($0, receiverName: receiverName) }) {
                let parsed = sections.flatMap { section in
                    parseSingleTask(
                        section.trimmingCharacters(in: .whitespacesAndNewlines),
                        id: id,
                        at: at,
                        state: state,
                        fileNames: [],
                        receiverName: receiverName
                    )
                }
                if !parsed.isEmpty {
                    return assignSubIDs(parsed, baseID: id)
                }
            }
        }

        return parseSingleTask(text, id: id, at: at, state: state, fileNames: fileNames, receiverName: receiverName)
    }

    private static func parseSingleTask(_ text: String, id: String, at: Int64, state: String, fileNames: [String], receiverName: String) -> [ChatLine] {
        let normalized = BotExchangeInfo.stripFirstRunPrefix(text)
        if let exchange = BotExchangeInfo.parseJournalTask(normalized, receiverName: receiverName) {
            let lead = workspaceLead(normalized) ?? exchange.routeTitle
            return [ChatLine(id: id, role: .system, text: lead, atMs: at, exchange: exchange)]
        }
        // A task the workspace typed by itself: a check-in, a goal step, a mission cycle.
        if let lead = workspaceLead(normalized) {
            return [ChatLine(id: id, role: .system, text: lead, atMs: at)]
        }
        if normalized.hasPrefix(deliveryReadLead) {
            return [ChatLine(id: id, role: .system, text: "SwarmHub task delivery", atMs: at)]
        }
        let pending = ["pending", "not_sent", "start_not_observed", "unconfirmed"].contains(state)
        if let split = splitAnswerQuote(text) {
            return [ChatLine(id: id, role: .person, text: split.body, atMs: at, answering: split.answering, pending: pending)]
        }
        var mutableText = text
        var attachmentNames: [String] = []
        let attachedMarker = "\n\nAttached files (name and terminal path):\n"
        if let range = mutableText.range(of: attachedMarker) {
            let jsonPart = String(mutableText[range.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            if let data = jsonPart.data(using: .utf8),
               let rows = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
                let parsed = rows.compactMap { $0["name"] as? String }
                if parsed.count == rows.count {
                    attachmentNames = parsed
                    mutableText = String(mutableText[..<range.lowerBound])
                }
            }
        }
        if !fileNames.isEmpty {
            attachmentNames = fileNames
        }
        var trimmed = mutableText.trimmingCharacters(in: .whitespacesAndNewlines)
        if !attachmentNames.isEmpty && trimmed == TaskAttachment.emptyTextFallback {
            trimmed = ""
        }
        guard !trimmed.isEmpty || !attachmentNames.isEmpty else { return [] }
        return [ChatLine(id: id, role: .person, text: trimmed, atMs: at, pending: pending, attachmentNames: attachmentNames)]
    }

    private enum DeferredGroupKind {
        case givenBack, botMessages, notices

        var fallbackLabel: String {
            switch self {
            case .givenBack: "Open hand-off"
            case .botMessages: "Message from another bot"
            case .notices: "SwarmHub notice"
            }
        }
    }

    private static func deferredGroupHeader(_ line: String) -> DeferredGroupKind? {
        switch line {
        case deferredBotsLead: .botMessages
        case deferredNoticesLead: .notices
        case givenBackLead: .givenBack
        default: nil
        }
    }

    private static func startsWithDeferredGroupHeader(_ text: String) -> Bool {
        guard let newline = text.firstIndex(of: "\n") else { return false }
        let firstLine = String(text[..<newline])
        return deferredGroupHeader(firstLine) != nil
    }

    private static func isDeferredItemStart(_ text: String) -> Bool {
        let normalized = BotExchangeInfo.stripFirstRunPrefix(text)
        if TodoNudgePrompt.isAutomated(normalized) {
            return true
        }
        let prefixes = [
            "[Message from the bot ",
            "[Answer from the bot ",
            "[Report from the bot ",
            "[Open hand-off, from SwarmHub]",
            "[From SwarmHub]",
            "[Message from ",
            "[SwarmHub ",
            "[SwarmHub]",
            "[Planned check-in",
            "[Mission cycle ",
            "[Goal step ",
            deliveryReadLead,
        ]
        return prefixes.contains(where: { normalized.hasPrefix($0) })
    }

    private static func isWorkspaceBlockStart(_ text: String) -> Bool {
        if deferredGroupHeader(text) != nil || startsWithDeferredGroupHeader(text) || isDeferredItemStart(text) {
            return true
        }
        let prefixes = [
            "[SwarmHub notes",
            "[SwarmHub handoff ",
            "[SwarmHub chat handoff ",
            standingRulesLead,
            matchedPlaybookLead,
            "FIRST run: ",
            launchMessagePrefix,
            carryOverLead,
            deliveryReadLead,
        ]
        return prefixes.contains(where: { text.hasPrefix($0) })
    }

    private static func isWorkspaceTaskSection(_ text: String, receiverName: String) -> Bool {
        let normalized = BotExchangeInfo.stripFirstRunPrefix(text.trimmingCharacters(in: .whitespacesAndNewlines))
        return BotExchangeInfo.parseJournalTask(normalized, receiverName: receiverName) != nil
            || workspaceLead(normalized) != nil
            || normalized.hasPrefix(deliveryReadLead)
    }

    private static func parseDeferredGroups(_ raw: String, idPrefix: String, at: Int64, receiverName: String) -> [ChatLine] {
        let paragraphs = raw.components(separatedBy: "\n\n")
        var currentGroup: DeferredGroupKind?
        var currentItem: String?
        var currentItemGroup: DeferredGroupKind?
        var items: [(text: String, group: DeferredGroupKind?)] = []

        func flush() {
            if let existing = currentItem?.trimmingCharacters(in: .whitespacesAndNewlines), !existing.isEmpty {
                items.append((existing, currentItemGroup))
            }
            currentItem = nil
            currentItemGroup = nil
        }

        for rawParagraph in paragraphs {
            var paragraph = rawParagraph.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !paragraph.isEmpty else { continue }

            if let headerGroup = deferredGroupHeader(paragraph) {
                flush()
                currentGroup = headerGroup
                continue
            }

            // Also handle a single-newline header followed immediately by its first item.
            if let newline = paragraph.firstIndex(of: "\n"),
               let headerGroup = deferredGroupHeader(String(paragraph[..<newline])) {
                flush()
                currentGroup = headerGroup
                paragraph = String(paragraph[paragraph.index(after: newline)...]).trimmingCharacters(in: .whitespacesAndNewlines)
                guard !paragraph.isEmpty else { continue }
            }

            if isDeferredItemStart(paragraph),
               !(TodoNudgePrompt.isContinuationParagraph(paragraph)
                 && currentItem.map(TodoNudgePrompt.isDailyCleanupParagraph) == true) {
                flush()
                currentItem = paragraph
                currentItemGroup = currentGroup
            } else if let existing = currentItem {
                currentItem = existing + "\n\n" + paragraph
            } else {
                currentItem = paragraph
                currentItemGroup = currentGroup
            }
        }
        flush()

        var out: [ChatLine] = []
        for (index, item) in items.enumerated() {
            let subID = "\(idPrefix)\(index)"
            let normalized = BotExchangeInfo.stripFirstRunPrefix(item.text).trimmingCharacters(in: .whitespacesAndNewlines)
            if let exchange = BotExchangeInfo.parseJournalTask(normalized, receiverName: receiverName) {
                let lead = workspaceLead(normalized) ?? exchange.routeTitle
                out.append(ChatLine(id: subID, role: .system, text: lead, atMs: at, exchange: exchange))
            } else if let lead = workspaceLead(normalized) {
                out.append(ChatLine(id: subID, role: .system, text: lead, atMs: at))
            } else if normalized.hasPrefix(deliveryReadLead) {
                out.append(ChatLine(id: subID, role: .system, text: "SwarmHub task delivery", atMs: at))
            } else {
                let cleaned = BotExchangeInfo.cleanBody(normalized)
                let summary = cleaned
                    .components(separatedBy: .newlines)
                    .map { $0.trimmingCharacters(in: .whitespaces) }
                    .first(where: { !$0.isEmpty }) ?? item.group?.fallbackLabel ?? "SwarmHub notice"
                out.append(ChatLine(id: subID, role: .system, text: String(summary.prefix(140)), atMs: at))
            }
        }
        if out.isEmpty, let currentGroup {
            out.append(ChatLine(id: "\(idPrefix)0", role: .system, text: currentGroup.fallbackLabel, atMs: at))
        }
        return out
    }

    private static func assignSubIDs(_ lines: [ChatLine], baseID: String) -> [ChatLine] {
        guard lines.count > 1 else {
            guard var only = lines.first else { return [] }
            if only.id != baseID {
                only = ChatLine(
                    id: baseID, role: only.role, text: only.text, atMs: only.atMs,
                    answering: only.answering, choices: only.choices, pending: only.pending,
                    delivery: only.delivery, localID: only.localID, journalID: only.journalID,
                    replyToID: only.replyToID, replyToExcerpt: only.replyToExcerpt,
                    answerID: only.answerID, attachments: only.attachments,
                    attachmentNames: only.attachmentNames, exchange: only.exchange,
                    emailDraftState: only.emailDraftState, messageID: only.messageID,
                    replyToIDs: only.replyToIDs
                )
            }
            return [only]
        }
        let hasSinglePerson = lines.filter { $0.role == .person }.count == 1
        var systemIndex = 0
        return lines.enumerated().map { idx, line in
            let newID: String
            if hasSinglePerson && line.role == .person {
                newID = baseID
            } else if hasSinglePerson {
                newID = "\(baseID)#r\(systemIndex)"
                systemIndex += 1
            } else {
                newID = "\(baseID)#\(idx)"
            }
            return ChatLine(
                id: newID, role: line.role, text: line.text, atMs: line.atMs,
                answering: line.answering, choices: line.choices, pending: line.pending,
                delivery: line.delivery, localID: line.localID, journalID: line.journalID,
                replyToID: line.replyToID, replyToExcerpt: line.replyToExcerpt,
                answerID: line.answerID, attachments: line.attachments,
                attachmentNames: line.attachmentNames, exchange: line.exchange,
                emailDraftState: line.emailDraftState, messageID: line.messageID,
                replyToIDs: line.replyToIDs
            )
        }
    }

    static func stripProfile(_ text: String) -> String {
        guard let open = text.range(of: "[SwarmHub person profile]"),
              let close = text.range(of: "[/SwarmHub person profile]", range: open.upperBound..<text.endIndex) else { return text }
        var out = text
        out.removeSubrange(open.lowerBound..<close.upperBound)
        return out.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Column alignment parsed from a GFM Markdown table delimiter row (`:---`, `:---:`, `---:`).
    enum TableAlignment: Equatable, Sendable {
        case leading
        case center
        case trailing
    }

    /// A parsed GFM Markdown table with normalized row widths matching `headers.count`.
    struct TableBlock: Equatable, Sendable {
        let headers: [String]
        let alignments: [TableAlignment]
        let rows: [[String]]

        func alignment(at column: Int) -> TableAlignment {
            alignments.indices.contains(column) ? alignments[column] : .leading
        }

        /// Tab-separated rows for clipboard copy / plain-text export.
        var plainText: String {
            ([headers] + rows)
                .map { $0.joined(separator: "\t") }
                .joined(separator: "\n")
        }

        /// Compact single-line summary for list previews without raw pipe/delimiter syntax.
        var previewText: String {
            ([headers] + rows)
                .map { row in
                    row.map { String(TranscriptRenderCache.inlineMarkdown($0).characters).trimmingCharacters(in: .whitespacesAndNewlines) }
                        .filter { !$0.isEmpty }
                        .joined(separator: " · ")
                }
                .filter { !$0.isEmpty }
                .joined(separator: " — ")
        }
    }

    /// A reply as blocks to show: headings, list items, paragraphs, code blocks, tables, and channel draft cards.
    enum Block: Equatable, Sendable {
        case heading(String)
        case item(String)
        case text(String)
        case code(String)
        case draft(ChannelDraftCard)
        case table(TableBlock)
    }

    static func blocks(_ text: String) -> [Block] {
        let normalizedText = text.contains("\r") ? text.replacingOccurrences(of: "\r\n", with: "\n") : text
        let lines = normalizedText.components(separatedBy: "\n")
        var blocks: [Block] = [], paragraph: [String] = [], code: (language: String, lines: [String])? = nil
        func flush() { if !paragraph.isEmpty { blocks.append(.text(paragraph.joined(separator: "\n"))); paragraph = [] } }
        var index = 0
        while index < lines.count {
            let line = lines[index]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if var open = code {
                if trimmed.hasPrefix("```") {
                    if ["draft", "email", "message"].contains(open.language) {
                        blocks.append(.draft(ChannelDraftCard.parse(language: open.language, lines: open.lines)))
                    } else {
                        blocks.append(.code(open.lines.joined(separator: "\n")))
                    }
                    code = nil
                } else {
                    open.lines.append(line)
                    code = open
                }
                index += 1
                continue
            }
            if trimmed.hasPrefix("```") {
                flush()
                let language = trimmed.dropFirst(3).split(separator: " ").first.map { String($0).lowercased() } ?? ""
                code = (language, [])
                index += 1
                continue
            }
            if trimmed.isEmpty {
                flush()
                index += 1
                continue
            }
            if trimmed.hasPrefix("#") {
                let heading = trimmed.drop { $0 == "#" }
                if heading.first == " " {
                    flush()
                    blocks.append(.heading(heading.trimmingCharacters(in: .whitespaces)))
                    index += 1
                    continue
                }
            }
            if let item = listItem(trimmed), !trimmed.first!.isNumber {
                flush()
                blocks.append(.item(item))
                index += 1
                continue
            }
            if let table = parseTable(in: lines, startingAt: &index) {
                flush()
                blocks.append(.table(table))
                continue
            }
            paragraph.append(line)
            index += 1
        }
        if let open = code {
            if ["draft", "email", "message"].contains(open.language) {
                blocks.append(.draft(ChannelDraftCard.parse(language: open.language, lines: open.lines)))
            } else {
                blocks.append(.code(open.lines.joined(separator: "\n")))
            }
        }
        flush()
        return blocks
    }

    /// Plain-text projection of `blocks(_:)` suitable for copy text and previews.
    static func plainText(_ text: String) -> String {
        blocks(text).compactMap { block -> String? in
            switch block {
            case .heading(let s): return s
            case .item(let s): return "• \(s)"
            case .text(let s): return s
            case .code(let s): return s
            case .draft(let draft):
                let parts = [draft.subject, draft.body].compactMap { value -> String? in
                    guard let value else { return nil }
                    let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
                    return trimmed.isEmpty ? nil : trimmed
                }
                return parts.isEmpty ? nil : parts.joined(separator: "\n")
            case .table(let table):
                return table.plainText
            }
        }
        .joined(separator: "\n\n")
    }

    private static func parseTable(in lines: [String], startingAt index: inout Int) -> TableBlock? {
        guard index + 1 < lines.count,
              let headers = splitTableRow(lines[index]), !headers.isEmpty,
              let alignments = parseTableDelimiterRow(lines[index + 1]),
              alignments.count == headers.count else {
            return nil
        }
        let columnCount = headers.count
        var cursor = index + 2
        var rows: [[String]] = []
        while cursor < lines.count {
            let line = lines[cursor]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty || trimmed.hasPrefix("```") { break }
            if trimmed.hasPrefix("#"), trimmed.drop(while: { $0 == "#" }).first == " " { break }
            if listItem(trimmed) != nil, !trimmed.first!.isNumber { break }
            guard let rawCells = splitTableRow(line) else { break }
            let normalized: [String]
            if rawCells.count < columnCount {
                normalized = rawCells + Array(repeating: "", count: columnCount - rawCells.count)
            } else if rawCells.count > columnCount {
                normalized = Array(rawCells.prefix(columnCount))
            } else {
                normalized = rawCells
            }
            rows.append(normalized)
            cursor += 1
        }
        index = cursor
        return TableBlock(headers: headers, alignments: alignments, rows: rows)
    }

    private static func parseTableDelimiterRow(_ line: String) -> [TableAlignment]? {
        guard let cells = splitTableRow(line), !cells.isEmpty else { return nil }
        var alignments: [TableAlignment] = []
        alignments.reserveCapacity(cells.count)
        for cell in cells {
            guard !cell.isEmpty else { return nil }
            let leadingColon = cell.first == ":"
            let afterLeading = leadingColon ? cell.dropFirst() : cell[...]
            let trailingColon = afterLeading.last == ":"
            let dashes = trailingColon ? afterLeading.dropLast() : afterLeading
            guard !dashes.isEmpty, dashes.allSatisfy({ $0 == "-" }) else { return nil }
            if leadingColon && trailingColon {
                alignments.append(.center)
            } else if trailingColon {
                alignments.append(.trailing)
            } else {
                alignments.append(.leading)
            }
        }
        return alignments
    }

    /// Splits one GFM table row on unescaped pipes outside inline backtick code spans.
    /// Returns `nil` when the line has no unescaped pipe separator (so plain prose / Setext headings never match).
    static func splitTableRow(_ line: String) -> [String]? {
        guard line.contains("|") else { return nil }
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else { return nil }

        let pipes = tablePipeIndices(in: trimmed)
        guard !pipes.isEmpty else { return nil }

        var sliceStart = trimmed.startIndex
        var sliceEnd = trimmed.endIndex
        var internalStart = 0
        var internalEnd = pipes.count

        if pipes[0] == trimmed.startIndex {
            sliceStart = trimmed.index(after: pipes[0])
            internalStart = 1
        }
        if internalEnd > internalStart, pipes[internalEnd - 1] == trimmed.index(before: trimmed.endIndex) {
            sliceEnd = pipes[internalEnd - 1]
            internalEnd -= 1
        } else if pipes.count == 1 && pipes[0] == trimmed.startIndex && sliceStart == trimmed.endIndex {
            return nil
        }

        guard sliceStart <= sliceEnd else { return nil }

        var cells: [String] = []
        cells.reserveCapacity((internalEnd - internalStart) + 1)
        var cursor = sliceStart
        for pipeIndex in pipes[internalStart..<internalEnd] {
            cells.append(cleanTableCell(trimmed[cursor..<pipeIndex]))
            cursor = trimmed.index(after: pipeIndex)
        }
        cells.append(cleanTableCell(trimmed[cursor..<sliceEnd]))
        return cells
    }

    private static func tablePipeIndices(in line: String) -> [String.Index] {
        var indices: [String.Index] = []
        var i = line.startIndex
        var escaped = false

        while i < line.endIndex {
            let ch = line[i]
            if escaped {
                escaped = false
                i = line.index(after: i)
                continue
            }
            if ch == "\\" {
                escaped = true
                i = line.index(after: i)
                continue
            }
            if ch == "`" {
                var runEnd = i
                var tickCount = 0
                while runEnd < line.endIndex, line[runEnd] == "`" {
                    tickCount += 1
                    runEnd = line.index(after: runEnd)
                }
                if let closingEnd = findClosingBackticks(in: line, from: runEnd, count: tickCount) {
                    i = closingEnd
                    continue
                }
                i = runEnd
                continue
            }
            if ch == "|" {
                indices.append(i)
            }
            i = line.index(after: i)
        }
        return indices
    }

    private static func findClosingBackticks(in line: String, from start: String.Index, count: Int) -> String.Index? {
        var i = start
        while i < line.endIndex {
            if line[i] == "`" {
                var runEnd = i
                var runCount = 0
                while runEnd < line.endIndex, line[runEnd] == "`" {
                    runCount += 1
                    runEnd = line.index(after: runEnd)
                }
                if runCount == count {
                    return runEnd
                }
                i = runEnd
            } else {
                i = line.index(after: i)
            }
        }
        return nil
    }

    private static func cleanTableCell(_ raw: Substring) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespaces)
        guard trimmed.contains("\\") else { return trimmed }
        var out = ""
        out.reserveCapacity(trimmed.count)
        var i = trimmed.startIndex
        while i < trimmed.endIndex {
            let ch = trimmed[i]
            if ch == "\\" {
                let next = trimmed.index(after: i)
                if next < trimmed.endIndex {
                    let escapedChar = trimmed[next]
                    if escapedChar == "|" {
                        out.append("|")
                        i = trimmed.index(after: next)
                        continue
                    } else if escapedChar == "\\" {
                        out.append("\\")
                        out.append("\\")
                        i = trimmed.index(after: next)
                        continue
                    }
                }
            }
            out.append(ch)
            i = trimmed.index(after: i)
        }
        return out
    }

    /// "Mission cycle 4" for `[Mission cycle 4, from SwarmHub] …`; nil for text the person wrote.
    static func workspaceLead(_ text: String) -> String? {
        if let todoLabel = TodoNudgePrompt.systemLabel(for: text) {
            return todoLabel
        }
        guard text.hasPrefix("["), let close = text.firstIndex(of: "]") else { return nil }
        let inside = text[text.index(after: text.startIndex)..<close]
        guard inside.contains("SwarmHub") || inside.hasPrefix("Message from the bot") else { return nil }
        let label = inside.replacingOccurrences(of: ", from SwarmHub", with: "")
            .replacingOccurrences(of: ", passed on by SwarmHub", with: "")
        if label == "From SwarmHub" || label == "SwarmHub" {
            let rest = text[text.index(after: close)...].trimmingCharacters(in: .whitespacesAndNewlines)
            let firstLine = rest.components(separatedBy: .newlines)
                .map { $0.trimmingCharacters(in: .whitespaces) }
                .first(where: { !$0.isEmpty }) ?? rest
            if !firstLine.isEmpty {
                return String(firstLine.prefix(140))
            }
        }
        return String(label.prefix(140))
    }

    /// A reply without ```swarmhub blocks and a goal or mission report line; a ```choices block becomes a card.
    static func reply(_ raw: String) -> (String, ChatLine.Choices?) {
        var kept: [String] = []
        var choices: ChatLine.Choices?
        var fence: (language: String, body: [String])?
        for line in raw.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if var open = fence {
                if trimmed.hasPrefix("```") && trimmed.allSatisfy({ $0 == "`" }) {
                    if open.language == "choices", let card = card(open.body, isMultiple: false) { choices = card }
                    else if open.language == "choices-multiple", let card = card(open.body, isMultiple: true) { choices = card }
                    else if open.language != "swarmhub" && open.language != "choices" && open.language != "choices-multiple" {
                        kept.append("```" + open.language); kept.append(contentsOf: open.body); kept.append("```")
                    }
                    fence = nil
                } else {
                    open.body.append(line); fence = open
                }
                continue
            }
            if trimmed.hasPrefix("```") {
                let language = trimmed.dropFirst(3).split(separator: " ").first.map { String($0).lowercased() } ?? ""
                fence = (language, [])
                continue
            }
            kept.append(line)
        }
        // An unclosed fence is a reply still being written: keep what it holds unless it is hidden.
        if let open = fence, open.language != "swarmhub", open.language != "choices", open.language != "choices-multiple" {
            kept.append(contentsOf: open.body)
        }
        while let last = kept.last, last.trimmingCharacters(in: .whitespaces).isEmpty { kept.removeLast() }
        if let last = kept.last, isReportLine(last) { kept.removeLast() }
        return (kept.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines), choices)
    }

    static func isReportLine(_ line: String) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard trimmed.hasPrefix("{"), trimmed.hasSuffix("}"),
              let object = try? JSONSerialization.jsonObject(with: Data(trimmed.utf8)) as? [String: Any] else { return false }
        return object["iteration"] != nil || object["cycle"] != nil
    }

    static func card(_ body: [String], isMultiple: Bool = false) -> ChatLine.Choices? {
        var rawPrompt: [String] = [], options: [String] = []
        for line in body where !line.trimmingCharacters(in: .whitespaces).isEmpty {
            if let option = listItem(line) { options.append(option) } else { rawPrompt.append(line.trimmingCharacters(in: .whitespaces)) }
        }
        guard options.count >= 2 else { return nil }
        if isMultiple && Set(options).count != options.count { return nil }
        var prompt: [String] = []
        var recommended: String? = nil
        for line in rawPrompt {
            if let field = choiceField(line) {
                if field.key == "recommended", !isMultiple {
                    recommended = matchedOption(field.value, in: options)
                }
                continue
            }
            prompt.append(line)
        }
        return .init(prompt: prompt.joined(separator: " "), options: options, recommended: recommended, isMultiple: isMultiple)
    }

    private static func choiceField(_ line: String) -> (key: String, value: String)? {
        guard let colon = line.firstIndex(of: ":") else { return nil }
        let key = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
        guard key == "default" || key == "deadline" || key == "recommended" else { return nil }
        return (key, line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces))
    }

    private static func matchedOption(_ value: String, in options: [String]) -> String? {
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        if let exact = options.first(where: { $0.caseInsensitiveCompare(trimmed) == .orderedSame }) { return exact }
        if let index = Int(trimmed), (1...options.count).contains(index) { return options[index - 1] }
        return nil
    }

    /// `- x`, `* x`, `+ x`, `1. x` or `1) x` → `x`.
    static func listItem(_ line: String) -> String? {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if let first = trimmed.first, "-*+".contains(first), trimmed.dropFirst().first == " " {
            let rest = trimmed.dropFirst(2).trimmingCharacters(in: .whitespaces)
            return rest.isEmpty ? nil : rest
        }
        let digits = trimmed.prefix { $0.isASCII && $0.isNumber }
        guard !digits.isEmpty, digits.count <= 3 else { return nil }
        let rest = trimmed.dropFirst(digits.count)
        guard let mark = rest.first, mark == "." || mark == ")", rest.dropFirst().first == " " else { return nil }
        let option = rest.dropFirst(2).trimmingCharacters(in: .whitespaces)
        return option.isEmpty ? nil : option
    }

    /// A workspace notice or a bot's words to a turn the workspace started, from the bot's history.
    static func line(_ entry: BotHistory.Entry) -> ChatLine? {
        // Routine remediation and session rotation successes are not chat lines.
        if entry.code == "trigger_remediated" || entry.code == "context_rotation" { return nil }
        if entry.kind == "notice",
           entry.text == "Session rotated. Its next launch will receive the conversation handoff."
            || entry.text == "Idle session rotated. Its next launch will receive the conversation handoff."
            || entry.text.hasPrefix("Prepared a session handoff at ")
            || entry.text.hasPrefix("Prepared an idle session handoff at ") {
            return nil
        }
        switch entry.kind {
        case "notice":
            return ChatLine(id: "b\(entry.id)", role: .system, text: entry.text, atMs: entry.atMs)
        case "message":
            guard let exchange = entry.message else { return nil }
            let info = BotExchangeInfo(entry: entry, exchange: exchange)
            return ChatLine(
                id: "b\(entry.id)",
                role: .system,
                text: info.body.isEmpty ? info.routeTitle : info.body,
                atMs: entry.atMs,
                exchange: info
            )
        default:
            return nil
        }
    }
}

/// Pre-rendered inline Markdown table for SwiftUI display, cached alongside other reply blocks.
struct RenderedTable: Equatable, Sendable {
    let headers: [AttributedString]
    let alignments: [Transcript.TableAlignment]
    let rows: [[AttributedString]]
    let plainText: String

    func alignment(at column: Int) -> Transcript.TableAlignment {
        alignments.indices.contains(column) ? alignments[column] : .leading
    }
}

/// Pre-parsed markdown blocks for a bot reply, cached by `(lineID, text)` so SwiftUI re-renders
/// never re-parse blocks or inline `AttributedString(markdown:)` on every keystroke or poll.
enum RenderedBlock: Equatable, Sendable {
    case heading(AttributedString)
    case item(AttributedString)
    case text(AttributedString)
    case code(String)
    case draft(ChannelDraftCard)
    case table(RenderedTable)
}

final class TranscriptRenderCache: @unchecked Sendable {
    static let shared = TranscriptRenderCache()

    struct Key: Hashable, Sendable {
        let lineID: String
        let text: String
    }

    private let lock = NSLock()
    private var entries: [Key: [RenderedBlock]] = [:]
    private var order: [Key] = []
    private let capacity: Int
    private var misses = 0

    init(capacity: Int = 512) {
        self.capacity = max(16, capacity)
    }

    func renderedBlocks(lineID: String, text: String) -> [RenderedBlock] {
        let key = Key(lineID: lineID, text: text)
        if let cached = lock.withLock({ entries[key] }) {
            return cached
        }
        let rendered = Self.render(text)
        lock.withLock {
            misses += 1
            if entries[key] == nil {
                order.append(key)
                if order.count > capacity {
                    let evicted = order.removeFirst()
                    entries.removeValue(forKey: evicted)
                }
            }
            entries[key] = rendered
        }
        return rendered
    }

    static func render(_ text: String) -> [RenderedBlock] {
        Transcript.blocks(text).map { block in
            switch block {
            case .heading(let s): .heading(inlineMarkdown(s))
            case .item(let s): .item(inlineMarkdown(s))
            case .text(let s): .text(inlineMarkdown(s))
            case .code(let s): .code(s)
            case .draft(let d): .draft(d)
            case .table(let t):
                .table(RenderedTable(
                    headers: t.headers.map(inlineMarkdown),
                    alignments: t.alignments,
                    rows: t.rows.map { $0.map(inlineMarkdown) },
                    plainText: t.plainText
                ))
            }
        }
    }

    static func inlineMarkdown(_ text: String) -> AttributedString {
        let normalized = normalizeBareFileLinksAndImages(text)
        var attributed = (try? AttributedString(
            markdown: normalized,
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        )) ?? AttributedString(text)
        for run in attributed.runs {
            if run.link == nil, let imageURL = run.imageURL {
                attributed[run.range].link = imageURL
            }
        }
        return attributed
    }

    /// Makes markdown images with empty alt text (`![](path.png)`) and bare `file:///...` URLs clickable links
    /// without altering inline code spans or already-bracketed markdown links.
    private static func normalizeBareFileLinksAndImages(_ text: String) -> String {
        guard text.contains("![](") || text.contains("file://") else { return text }
        var result = ""
        result.reserveCapacity(text.count)
        var i = text.startIndex
        while i < text.endIndex {
            // Preserve inline code spans verbatim.
            if text[i] == "`" {
                var endTicks = i
                var count = 0
                while endTicks < text.endIndex, text[endTicks] == "`" {
                    count += 1
                    endTicks = text.index(after: endTicks)
                }
                if let closing = findClosingInlineTicks(in: text, from: endTicks, count: count) {
                    result.append(contentsOf: text[i..<closing])
                    i = closing
                    continue
                }
            }
            // Convert `![](path/to/img.png)` into `[img.png](path/to/img.png)` so empty-alt images remain tappable.
            if text[i...].hasPrefix("![]("),
               let closeParen = text[text.index(i, offsetBy: 4)...].firstIndex(of: ")")
            {
                let dest = String(text[text.index(i, offsetBy: 4)..<closeParen]).trimmingCharacters(in: .whitespaces)
                if !dest.isEmpty {
                    let label = (dest as NSString).lastPathComponent
                    result.append("[\(label.isEmpty ? dest : label)](\(dest))")
                    i = text.index(after: closeParen)
                    continue
                }
            }
            // Auto-link bare `file:///...` outside markdown `(...)` or `<...>` destinations.
            if text[i...].hasPrefix("file://") {
                let prevChar: Character? = i > text.startIndex ? text[text.index(before: i)] : nil
                if prevChar != "(" && prevChar != "<" && prevChar != "\"" && prevChar != "'" {
                    var end = i
                    while end < text.endIndex, !text[end].isWhitespace, !"<>\")]}".contains(text[end]) {
                        end = text.index(after: end)
                    }
                    while end > i, ".,;:!?".contains(text[text.index(before: end)]) {
                        end = text.index(before: end)
                    }
                    let rawURL = String(text[i..<end])
                    if rawURL.count > "file://".count {
                        result.append("<\(rawURL)>")
                        i = end
                        continue
                    }
                }
            }
            result.append(text[i])
            i = text.index(after: i)
        }
        return result
    }

    private static func findClosingInlineTicks(in text: String, from start: String.Index, count: Int) -> String.Index? {
        var i = start
        while i < text.endIndex {
            if text[i] == "`" {
                var end = i
                var ticks = 0
                while end < text.endIndex, text[end] == "`" {
                    ticks += 1
                    end = text.index(after: end)
                }
                if ticks == count { return end }
                i = end
            } else {
                i = text.index(after: i)
            }
        }
        return nil
    }

    func removeAll() {
        lock.withLock {
            entries.removeAll()
            order.removeAll()
            misses = 0
        }
    }

    var count: Int { lock.withLock { entries.count } }
    var missCount: Int { lock.withLock { misses } }
}

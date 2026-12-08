import Foundation

/// A ```swarmhub fence in a reply is how a bot's agent asks the app for something: the main bot for a new bot
/// (`HerdrBotRequest`), any other bot for the main bot's help (`HerdrBotRelay`). The chat does not draw the fence:
/// the reply shows without it, and each fence reads as one line that unfolds to the block (`FoldedBlockLine`).
enum SwarmhubBlock {
    /// The reply as the chat shows it: every ```swarmhub fence and trailing machine-only goal/mission
    /// JSON report removed (the stored message keeps them).
    static func visibleText(_ text: String, preservingWhitespace: Bool = false) -> String {
        let found = fences(in: text)
        var visible: String
        if found.isEmpty {
            visible = text
        } else {
            var lines = text.components(separatedBy: "\n")
            for fence in found.reversed() { lines.removeSubrange(fence.lines) }
            visible = lines.joined(separator: "\n")
        }
        visible = stripTrailingMachineReport(visible)
        return preservingWhitespace ? visible : visible.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Strips a trailing goal (`{"iteration":...,"outcome":...,"evidence":...}`) or mission
    /// (`{"cycle":...,"outcome":...,"did":...}`) JSON report (bare or inside a trailing ```json fence).
    /// When the entire reply is only the report, shows its human-readable `evidence`/`did` text instead.
    private static func stripTrailingMachineReport(_ text: String) -> String {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.hasSuffix("}") || trimmed.hasSuffix("`") else { return text }

        func extractReportProse(_ jsonText: String) -> String? {
            let candidate = jsonText.trimmingCharacters(in: .whitespacesAndNewlines)
            guard candidate.hasPrefix("{"), candidate.hasSuffix("}"),
                  let data = candidate.data(using: .utf8),
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let outcome = obj["outcome"] as? String else { return nil }
            let goalOutcomes: Set<String> = ["progress", "complete", "blocked", "no_progress", "failed"]
            if obj["iteration"] is String, goalOutcomes.contains(outcome.lowercased()),
               let evidence = (obj["evidence"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
               !evidence.isEmpty {
                return evidence
            }
            let missionOutcomes: Set<String> = ["progress", "no_progress", "blocked"]
            if obj["cycle"] is String, missionOutcomes.contains(outcome.lowercased()),
               let did = (obj["did"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
               !did.isEmpty {
                return did
            }
            return nil
        }

        let lines = trimmed.components(separatedBy: "\n")
        guard let last = lines.last?.trimmingCharacters(in: .whitespaces) else { return text }

        if let summary = extractReportProse(last) {
            let prose = lines.dropLast().joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
            return prose.isEmpty ? summary : prose
        }

        if last.count >= 3, last.allSatisfy({ $0 == "`" }) {
            let ticks = last.count
            for open in stride(from: lines.count - 2, through: 0, by: -1) {
                let line = lines[open].trimmingCharacters(in: .whitespaces)
                let openTicks = line.prefix { $0 == "`" }.count
                guard openTicks >= ticks else { continue }
                let lang = line.dropFirst(openTicks).trimmingCharacters(in: .whitespaces).lowercased()
                guard lang.isEmpty || lang == "json" else { break }
                let body = lines[(open + 1)..<(lines.count - 1)].joined(separator: "\n")
                if let summary = extractReportProse(body) {
                    let prose = lines[..<open].joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
                    return prose.isEmpty ? summary : prose
                }
                break
            }
        }
        return text
    }

    /// ```swarmhub fences: line range (an unclosed fence runs to the end, as while streaming) and body.
    static func fences(in text: String) -> [(lines: Range<Int>, body: String)] {
        guard text.contains("```"), text.range(of: "swarmhub", options: .caseInsensitive) != nil else { return [] }
        let lines = text.components(separatedBy: "\n"); var result: [(Range<Int>, String)] = []; var index = 0
        while index < lines.count {
            let trimmed = lines[index].trimmingCharacters(in: .whitespaces)
            let ticks = trimmed.prefix { $0 == "`" }.count
            guard ticks >= 3, trimmed.dropFirst(ticks).trimmingCharacters(in: .whitespaces).lowercased() == "swarmhub" else { index += 1; continue }
            var end = index + 1
            while end < lines.count {
                let line = lines[end].trimmingCharacters(in: .whitespaces)
                if line.count >= ticks, line.allSatisfy({ $0 == "`" }) { break }
                end += 1
            }
            result.append((index..<min(end + 1, lines.count), lines[(index + 1)..<min(end, lines.count)].joined(separator: "\n")))
            index = end + 1
        }
        return result
    }
}

/// A ```swarmhub fence as one plain line made from what it asks for, e.g. "Suggested a new bot: Research". The raw
/// block is never drawn. A block this build does not know, or cannot read, gets no line: nothing comes of it.
enum SwarmhubSummary {
    struct Line: Equatable {
        var summary: String; var block: String
        /// The symbol that goes with what the block asked for.
        var symbol: String {
            if summary.hasPrefix("Wrote to") { return "paperplane" }
            if summary.hasPrefix("Offered to put") { return "moon.zzz" }
            if summary.hasPrefix("Offered to wake") { return "sun.max" }
            if summary.hasPrefix("Noted") { return "person.text.rectangle" }
            if summary.hasPrefix("Asked to switch") { return "arrow.triangle.2.circlepath" }
            return summary.hasPrefix("Said no") ? "xmark.circle" : "person.crop.circle.badge.plus"
        }
    }

    /// One line per fence, in order (an unclosed fence, as while streaming, too). `summary` reads a fence's body
    /// (a streaming reply's renders read each body once, `ReplyRenderCache`).
    static func lines(in text: String, summary: (String) -> String = { summary(body: $0) }) -> [Line] {
        guard text.contains("`") else { return [] }
        return SwarmhubBlock.fences(in: text).map { Line(summary: summary($0.body), block: $0.body) }.filter { !$0.summary.isEmpty }
    }

    static func summary(body: String) -> String {
        guard let data = body.data(using: .utf8), let json = try? JSONSerialization.jsonObject(with: data) else { return "" }
        let objects = (json as? [String: Any]).map { [$0] } ?? (json as? [Any])?.compactMap { $0 as? [String: Any] } ?? []
        let parts = objects.map(line).filter { !$0.isEmpty }
        guard !parts.isEmpty else { return "" }
        let shown = parts.prefix(2).joined(separator: " · ")
        return parts.count > 2 ? shown + " · \(parts.count - 2) more" : shown
    }

    private static func line(_ object: [String: Any]) -> String {
        let op = object["op"] as? String ?? "", name = (object["name"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? "a bot"
        switch op {
        case "create_bot": return "Suggested a new bot: \(name)"
        case "request_bot": return "Asked the main bot for a new bot: \(name)"
        case "decline_bot": return "Said no to a new bot: \(name)"
        case "message_bot": return "Wrote to " + ((object["to"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? "another bot")
        case "about_you": return "Noted something about you"
        case HerdrSleepRequest.op: return HerdrSleepRequest(object)?.summary ?? ""
        case HerdrModelRequest.op: return HerdrModelRequest(object).map { "Asked to switch \($0.all ? "all bots" : $0.who) to \($0.what)" } ?? ""
        default: return ""
        }
    }

    /// The block as indented JSON when it is JSON, else as written; at most 4,000 characters.
    static func pretty(_ block: String) -> String {
        var text = block
        if let data = block.data(using: .utf8), let json = try? JSONSerialization.jsonObject(with: data),
           let out = try? JSONSerialization.data(withJSONObject: json, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]) { text = String(decoding: out, as: UTF8.self) }
        return text.count > 4_000 ? String(text.prefix(4_000)) + "…" : text
    }
}

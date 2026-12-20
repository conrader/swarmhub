import Foundation

struct HerdrReplyResults: Codable, Sendable, Equatable {
    let serverID: String
    var items: [HerdrPublishedResult]
}

/// The journal row identifies the card. Pages also carry a separate document ID.
struct HerdrPublishedResult: Identifiable, Codable, Sendable, Equatable {
    enum Kind: String, Codable, Sendable { case file, page, memory, emailDraft }
    let id: Int
    let kind: Kind
    let title: String
    let pageID: Int?
    let revision: Int?

    var excerpt: String?
    var routineAt: Date?
    var emailSession: HerdrEmailDraft.Session? = nil
    var emailState: String? = nil

    func matchesPage(_ term: String) -> Bool {
        kind == .page && (term.isEmpty || title.localizedStandardContains(term) || excerpt?.localizedStandardContains(term) == true)
    }

    init(memoryJournalID: Int) {
        id = memoryJournalID
        kind = .memory
        title = "Memory suggestion"
        pageID = nil
        revision = nil
    }

    init(emailJournalID: Int, session: HerdrEmailDraft.Session? = nil, state: String? = nil) {
        id = emailJournalID
        kind = .emailDraft
        title = "Email draft"
        pageID = nil
        revision = nil
        emailSession = session
        emailState = state
    }

    init(page: HerdrClient.RoutinePage, journalID: Int, routineAt: Date? = nil) {
        self.routineAt = routineAt
        id = journalID
        kind = .page
        title = page.title
        pageID = page.id
        revision = page.revision
        excerpt = page.excerpt
    }

    init?(publication: HerdrClient.TeamPage.Publication) {
        guard publication.id > 0 else { return nil }
        switch publication.kind {
        case "file":
            kind = .file
            pageID = nil
            revision = nil
        case "page" where (publication.pageId ?? 0) > 0:
            kind = .page
            pageID = publication.pageId
            revision = publication.revision
        default:
            return nil
        }
        id = publication.id
        title = publication.title.isEmpty ? (kind == .file ? "Published file" : "Published Page") : publication.title
    }

    init?(_ row: HerdrClient.Item) {
        guard row.id > 0 else { return nil }
        switch row.kind {
        case "artifact": kind = .file
        case "page" where (row.pageId ?? 0) > 0: kind = .page
        case "reply" where row.isMemoryProposal: kind = .memory
        case "reply" where row.isEmailDraft: kind = .emailDraft
        default: return nil
        }
        id = row.id
        let fallbackTitle: String = switch kind {
        case .file: "Published file"
        case .memory: "Memory suggestion"
        case .emailDraft: "Email draft"
        case .page: "Published Page"
        }
        title = row.detail.flatMap { $0.isEmpty ? nil : $0 } ?? fallbackTitle
        pageID = row.pageId
        revision = row.pageRevision
        emailState = kind == .emailDraft ? row.emailDraft : nil
    }

    static func from(_ row: HerdrClient.Item, session: HerdrEmailDraft.Session?) -> Self? {
        guard var result = Self(row) else { return nil }
        if result.kind == .emailDraft {
            result.emailSession = session
        }
        return result
    }
}

struct WorkspacePageLink: Hashable, Identifiable, Sendable {
    let serverID: String
    let pageID: Int
    let revision: Int?
    let title: String

    var id: String { "page-\(serverID)-\(pageID)-\(revision.map(String.init) ?? "latest")" }
}

extension HerdrClient {
    struct Approval: Decodable, Identifiable, Equatable, Sendable {
        let id: Int
        var launchModel: String? = nil
        let agent, provider, tool, cwd, arguments: String
        let core, address: String?
        let createdMs: UInt64?
        struct Reviewer: Codable, Equatable, Sendable {
            let model: String
            let assessment: String?
            var botId: String? = nil
            var botName: String? = nil
            var problem: String? = nil
            var provider: String? = nil

            var resultText: String? {
                guard let text = problem ?? assessment, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
                return Approval.visible(text)
            }

            private var providerLabel: String? {
                guard let raw = provider else { return nil }
                let stripped = String(raw.unicodeScalars.filter { scalar in
                    switch scalar.properties.generalCategory {
                    case .control, .format, .lineSeparator, .paragraphSeparator: return false
                    default: return true
                    }
                }).trimmingCharacters(in: .whitespacesAndNewlines)
                return stripped.isEmpty ? nil : Approval.visible(stripped)
            }

            private var modelLabel: String {
                let trimmed = model.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !trimmed.isEmpty else { return "" }
                if trimmed == "@provider-default" { return "Default" }
                if let remembered = HerdrModelNames.label(trimmed), !remembered.isEmpty {
                    return Approval.visible(remembered)
                }
                let display = trimmed.allSatisfy(\.isLetter) && trimmed == trimmed.lowercased() ? trimmed.capitalized : trimmed
                return Approval.visible(display)
            }

            var resultTitle: String {
                if problem == nil, let botName, !botName.isEmpty {
                    let suffix = providerLabel.map { " (\($0))" } ?? ""
                    return "Reviewed by " + Approval.visible(botName) + suffix
                }
                return title
            }

            var title: String {
                if let botName, !botName.isEmpty {
                    let kind = providerLabel.map { "\($0) review" } ?? "Command review"
                    return Approval.visible(botName) + " · " + kind
                }
                if botId != nil { return "Selected bot review" }
                let label = modelLabel
                if let provider = providerLabel {
                    if label.isEmpty { return "\(provider) review" }
                    if label.localizedCaseInsensitiveContains(provider) { return "\(label) review" }
                    return "\(provider) \(label) review"
                }
                return label.isEmpty ? "Command review" : "\(label) review"
            }
        }
        var reviewer: Reviewer? = nil
        var canRememberCommand: Bool? = nil
        var canRememberCommandHour: Bool? = nil

        static let commandTools: Set<String> = [
            "bash", "shell", "shell_command", "exec", "exec_command",
            "local_shell", "run_command", "run_shell_command", "apply_patch"
        ]

        private static let commandKeys = ["command", "cmd", "CommandLine", "command_line"]

        private var isCommandTool: Bool { Self.commandTools.contains(tool.lowercased()) }

        private static func extractedCommand(from object: [String: Any]) -> String? {
            for key in commandKeys {
                if let text = object[key] as? String, !text.isEmpty { return text }
                if let parts = object[key] as? [String], !parts.isEmpty {
                    let joined = parts.joined(separator: " ")
                    if !joined.isEmpty { return joined }
                }
            }
            return nil
        }

        var commandPreview: String? {
            guard isCommandTool,
                  let object = try? JSONSerialization.jsonObject(with: Data(arguments.utf8)) as? [String: Any],
                  let command = Self.extractedCommand(from: object) else { return nil }
            return Self.visible(command)
        }

        var inboxArguments: String {
            if isCommandTool,
               let object = try? JSONSerialization.jsonObject(with: Data(arguments.utf8)) as? [String: Any],
               object.count == 1,
               let command = Self.extractedCommand(from: object) {
                return Self.visible(command)
            }
            return Self.visible(arguments)
        }

        static func visible(_ value: String) -> String {
            value.unicodeScalars.map { scalar in
                switch scalar.properties.generalCategory {
                case .format, .lineSeparator, .paragraphSeparator: return String(format: "\\u{%04X}", scalar.value)
                case .control where scalar != "\n" && scalar != "\t": return String(format: "\\u{%04X}", scalar.value)
                default: return String(scalar)
                }
            }.joined()
        }
    }

    func pendingApprovals() async throws -> [Approval] {
        struct Inbox: Decodable { let pending: [Approval] }
        let inbox: Inbox = try await get("/api/approvals?pending_only=true")
        return inbox.pending
    }

    func approvals(for name: String) async throws -> [Approval] {
        try await approvals(for: Set([name]))[name] ?? []
    }

    func approvals(for names: Set<String>) async throws -> [String: [Approval]] {
        let pending = try await pendingApprovals()
        guard !pending.isEmpty else { return [:] }
        let current = try await workspace()
        var matches: [String: [Approval]] = [:]
        for name in names {
            guard let agent = liveAgent(named: name, in: current) else { continue }
            let rows = pending.filter {
                $0.agent == agent.name && $0.core == current.core && $0.address == agent.address && $0.createdMs == agent.createdMs
            }
            if !rows.isEmpty { matches[name] = rows }
        }
        return matches
    }

    struct CommandRule: Decodable, Identifiable, Sendable {
        let id: Int
        let bot, agent, provider, cwd, command: String
        var expiresMs: Int64? = nil
    }
    func commandRules(for botID: UUID) async throws -> [CommandRule] {
        let rules: [CommandRule] = try await get("/api/project-command-rules")
        return rules.filter { UUID(uuidString: $0.bot) == botID }
    }
    func revokeCommandRule(_ id: Int) async throws {
        struct Result: Decodable { let revoked: Bool }
        let _: Result = try await send(request("/api/project-command-rules/\(id)/revoke", method: "POST", body: Data("{}".utf8)))
    }

    enum Decision: String { case approve, deny, rememberCommand = "remember_command", rememberCommandHour = "remember_command_hour" }
    func decide(_ approval: Approval, _ decision: Decision) async throws {
        struct Accepted: Decodable { let id: Int }
        let _: Accepted = try await send(request("/api/approvals/\(approval.id)", method: "POST", body: try JSONEncoder().encode(decision.rawValue)))
    }

    struct PageSummary: Decodable, Identifiable, Sendable {
        let id: Int
        let title: String
        let pinned: Bool?
    }

    func workspacePages(matching term: String) async throws -> [PageSummary] {
        guard !term.isEmpty else { return try await get("/api/pages") }
        var components = URLComponents()
        components.queryItems = [URLQueryItem(name: "kind", value: "pages"), URLQueryItem(name: "q", value: term)]
        let query = (components.percentEncodedQuery ?? "").replacingOccurrences(of: "+", with: "%2B")
        return try await get("/api/search?" + query)
    }

    struct PublishedPage: Decodable { let title, markdown: String }
    func publishedPage(id: Int, revision: Int?) async throws -> PublishedPage {
        try await get("/api/pages/\(id)" + (revision.map { "/revisions/\($0)" } ?? ""))
    }

    struct MediaSliceResponse: Sendable {
        let data: Data
        let isPartial: Bool
        let rangeStart: Int64
        let totalLength: Int64
        let contentType: String?
        let acceptsRanges: Bool
    }

    func publishedFile(id: Int) async throws -> Data {
        let (data, response) = try await rawMedia(request("/api/library/files/\(id)/download", method: "GET", body: nil))
        let status = response?.statusCode ?? 0
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return data
    }

    /// Fetches a byte range of a published artifact using the dedicated media session.
    /// Gracefully handles both `206 Partial Content` (streaming servers) and `200 OK` (older servers / mocks).
    func publishedFileSlice(id: Int, range: ClosedRange<Int64>?, inline: Bool = true) async throws -> MediaSliceResponse {
        let path = inline ? "/api/library/files/\(id)/download?inline=1" : "/api/library/files/\(id)/download"
        var req = try request(path, method: "GET", body: nil)
        if let range {
            req.setValue("bytes=\(range.lowerBound)-\(range.upperBound)", forHTTPHeaderField: "Range")
        }
        let (data, response) = try await rawMedia(req)
        let status = response?.statusCode ?? 0
        guard status == 206 || status == 200 else { throw Self.failure(status: status, body: data) }
        let contentType = response?.value(forHTTPHeaderField: "Content-Type")
        let acceptsRanges = response?.value(forHTTPHeaderField: "Accept-Ranges")?.lowercased().contains("bytes") == true
        if status == 206 {
            guard let parsed = Self.parseContentRange(response?.value(forHTTPHeaderField: "Content-Range")),
                  parsed.start >= 0, parsed.end < parsed.total,
                  parsed.end - parsed.start + 1 == Int64(data.count),
                  range.map({ parsed.start == $0.lowerBound && parsed.end <= $0.upperBound }) ?? true else {
                throw Failure.http(206, "The server returned an invalid partial media response.")
            }
            return MediaSliceResponse(
                data: data,
                isPartial: true,
                rangeStart: parsed.start,
                totalLength: parsed.total,
                contentType: contentType,
                acceptsRanges: true
            )
        }
        let total = Int64(data.count)
        return MediaSliceResponse(
            data: data,
            isPartial: false,
            rangeStart: 0,
            totalLength: total,
            contentType: contentType,
            acceptsRanges: acceptsRanges
        )
    }

    /// Requests a downscaled raster thumbnail from the workspace server. Returns nil if the server does not
    /// serve thumbnails for this artifact (e.g. older server or non-raster), allowing a transparent fallback.
    func publishedImageThumbnail(id: Int, maxPixels: Int) async throws -> Data? {
        let req = try request("/api/library/files/\(id)/image?w=\(maxPixels)", method: "GET", body: nil)
        let (data, response) = try await rawMedia(req)
        let status = response?.statusCode ?? 0
        if status == 404 { return nil }
        guard (200..<300).contains(status), !data.isEmpty else { return nil }
        return data
    }

    static func parseContentRange(_ header: String?) -> (start: Int64, end: Int64, total: Int64)? {
        guard let header = header?.trimmingCharacters(in: .whitespaces),
              header.lowercased().hasPrefix("bytes ") else { return nil }
        let spec = header.dropFirst(6).trimmingCharacters(in: .whitespaces)
        let parts = spec.split(separator: "/", maxSplits: 1)
        guard parts.count == 2, let total = Int64(parts[1]) else { return nil }
        let bounds = parts[0].split(separator: "-", maxSplits: 1)
        guard bounds.count == 2, let start = Int64(bounds[0]), let end = Int64(bounds[1]), start <= end else { return nil }
        return (start, end, total)
    }

    /// A file a reply links to in its bot's own folder on the server. The bridge refuses anything else, and says why.
    func linkedFile(_ file: LinkedBotFile) async throws -> Data {
        let (data, response) = try await rawMedia(request(file.route, method: "GET", body: nil))
        let status = response?.statusCode ?? 0
        guard (200..<300).contains(status) else { throw Self.linkedFileFailure(status: status, body: data) }
        return data
    }

    static let linkedFilesUnsupported = "This bot’s server cannot send files a reply links to yet. Update SwarmHub on that server, or ask the bot to publish the file."

    /// The bridge's own reason; a 404 without one comes from a bridge older than linked files.
    static func linkedFileFailure(status: Int, body: Data) -> Failure {
        let explained = (try? JSONSerialization.jsonObject(with: body) as? [String: Any])?["error"] is String
        return status == 404 && !explained ? .http(404, linkedFilesUnsupported) : failure(status: status, body: body)
    }

    struct MemoryProposal: Decodable, Sendable, Equatable {
        struct Profile: Decodable, Sendable, Equatable {
            let id: Int
            let name: String
            let remainingBytes: Int
        }
        let text: String?
        let state: String
        let profile: Profile?
    }

    func memoryProposal(messageID: Int) async throws -> MemoryProposal {
        try await get("/api/memory-proposals/\(messageID)")
    }

    func saveMemoryProposal(messageID: Int, profileID: Int, text: String) async throws {
        struct Saved: Decodable { let profileId: Int; let revision: Int }
        let _: Saved = try await post("/api/memory-proposals/\(messageID)", ["profile_id": profileID, "text": text])
    }

    func dismissMemoryProposal(messageID: Int) async throws {
        struct Dismissed: Decodable { let dismissed: Bool }
        let _: Dismissed = try await send(request("/api/memory-proposals/\(messageID)/dismiss", method: "POST", body: Data("{}".utf8)))
    }
}

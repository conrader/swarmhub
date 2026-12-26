import Foundation

/// Byte-level Server-Sent Events parser.
///
/// Feeds raw `Data` chunks directly (never `URLSession.AsyncBytes.lines`, which drops blank
/// event-delimiter lines). Preserves multi-byte UTF-8 sequences split across chunk boundaries,
/// handles both `\r\n` and `\n` line endings, joins multi-line `data:` fields with `\n`,
/// emits `: comment` frames (such as `: heartbeat`), and ignores unknown fields.
struct SSEParser: Sendable {
    enum Frame: Sendable, Equatable {
        case event(name: String, data: String)
        case comment(String)
    }

    private var buffer = Data()
    private var eventName = ""
    private var dataLines: [String] = []

    mutating func feed(_ chunk: Data) -> [Frame] {
        guard !chunk.isEmpty else { return [] }
        buffer.append(chunk)
        var frames: [Frame] = []
        var cursor = buffer.startIndex
        while let newlineIndex = buffer[cursor...].firstIndex(of: 0x0A) {
            var lineBytes = buffer[cursor..<newlineIndex]
            cursor = buffer.index(after: newlineIndex)
            if lineBytes.last == 0x0D {
                lineBytes = lineBytes.dropLast()
            }
            let line = String(decoding: lineBytes, as: UTF8.self)
            if line.isEmpty {
                if !dataLines.isEmpty || !eventName.isEmpty {
                    let resolvedName = eventName.isEmpty ? "message" : eventName
                    frames.append(.event(name: resolvedName, data: dataLines.joined(separator: "\n")))
                }
                eventName = ""
                dataLines.removeAll(keepingCapacity: true)
            } else if line.hasPrefix(":") {
                let text = String(line.dropFirst()).trimmingCharacters(in: .whitespaces)
                frames.append(.comment(text))
            } else {
                let parts = line.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
                let field = parts[0]
                var value = parts.count > 1 ? String(parts[1]) : ""
                if value.hasPrefix(" ") {
                    value.removeFirst()
                }
                switch field {
                case "event":
                    eventName = value
                case "data":
                    dataLines.append(value)
                default:
                    break
                }
            }
        }
        if cursor > buffer.startIndex {
            if cursor >= buffer.endIndex {
                buffer.removeAll(keepingCapacity: true)
            } else {
                buffer = Data(buffer[cursor...])
            }
        }
        return frames
    }
}

/// Live streaming reply state with strict UTF-8 byte-length offset validation matching `HerdrWorkspace/src/events.rs`.
struct LiveDraftState: Sendable, Equatable {
    var id: String?
    var text: String = ""

    mutating func applyDraft(_ draft: AgentSSEEvent.Draft?) {
        if let draft {
            self.id = draft.id
            self.text = draft.text
        } else {
            self.id = nil
            self.text = ""
        }
    }

    /// Appends incremental text only if `id` matches and `offset` equals the current UTF-8 byte count.
    /// Returns `false` on mismatch so the caller can reconnect and resync the full draft.
    mutating func applyAppend(id: String, offset: Int, text addition: String) -> Bool {
        if self.id == nil && self.text.isEmpty && offset == 0 {
            self.id = id
            self.text = addition
            return true
        }
        guard self.id == id, self.text.utf8.count == offset else {
            return false
        }
        self.text += addition
        return true
    }
}

/// Typed events emitted by `GET /api/agents/{address}/{created_ms}/events`.
enum AgentSSEEvent: Sendable, Equatable {
    struct Draft: Decodable, Sendable, Equatable {
        let id: String
        var text: String
    }

    struct ToolCall: Decodable, Sendable, Equatable, Identifiable {
        let seq: UInt64
        let tool: String
        var detail: String? = nil
        var finished: Bool = false
        var failed: Bool = false
        var startedMs: UInt64? = nil
        var completedMs: UInt64? = nil

        var id: UInt64 { seq }

        private enum CodingKeys: String, CodingKey {
            case seq, tool, detail, finished, failed, startedMs, completedMs
        }

        init(
            seq: UInt64,
            tool: String,
            detail: String? = nil,
            finished: Bool = false,
            failed: Bool = false,
            startedMs: UInt64? = nil,
            completedMs: UInt64? = nil
        ) {
            self.seq = seq
            self.tool = tool
            self.detail = detail
            self.finished = finished
            self.failed = failed
            self.startedMs = startedMs
            self.completedMs = completedMs
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            seq = try c.decode(UInt64.self, forKey: .seq)
            tool = try c.decode(String.self, forKey: .tool)
            detail = try c.decodeIfPresent(String.self, forKey: .detail)
            finished = try c.decodeIfPresent(Bool.self, forKey: .finished) ?? false
            failed = try c.decodeIfPresent(Bool.self, forKey: .failed) ?? false
            startedMs = try c.decodeIfPresent(UInt64.self, forKey: .startedMs)
            completedMs = try c.decodeIfPresent(UInt64.self, forKey: .completedMs)
        }
    }

    struct Snapshot: Sendable, Equatable {
        var core: String?
        var address: String?
        var createdMs: Int64?
        var agent: Agent?
        var history: HistoryPage?
        var draft: Draft?
        var tools: [ToolCall]
        var steps: [TodoStep]
        var helpers: HelperList?
        var plan: TurnPlan? = nil
    }

    case snapshot(Snapshot)
    case history(HistoryPage.Item)
    case draft(Draft?)
    case draftAppend(id: String, offset: Int, text: String)
    case tool(ToolCall)
    case steps([TodoStep])
    /// The same list with its sentence and state; nil when it is over and belongs to a saved row.
    case plan(TurnPlan?)
    case agent(Agent)
    case helpers(HelperList?)
    case end(reason: String)
    case heartbeat

    static func decode(name: String, data: String) -> AgentSSEEvent? {
        struct DraftAppendWire: Decodable {
            let id: String
            let offset: Int
            let text: String
        }
        struct EndWire: Decodable {
            let reason: String?
        }
        struct SnapshotWire: Decodable {
            let core: String?
            let address: String?
            let createdMs: Int64?
            let agent: Agent?
            let history: HistoryPage?
            let draft: Draft?
            let tools: [ToolCall]?
            let steps: [TodoStep]?
            let helpers: HelperList?
            let plan: TurnPlan?
        }

        let trimmed = data.trimmingCharacters(in: .whitespacesAndNewlines)
        let bytes = Data(data.utf8)
        func decodeJSON<T: Decodable>(_ type: T.Type) -> T? {
            try? WorkspaceAPI.decoder.decode(type, from: bytes)
        }

        switch name {
        case "snapshot":
            return decodeJSON(SnapshotWire.self).map {
                .snapshot(Snapshot(
                    core: $0.core,
                    address: $0.address,
                    createdMs: $0.createdMs,
                    agent: $0.agent,
                    history: $0.history,
                    draft: $0.draft,
                    tools: $0.tools ?? [],
                    steps: $0.steps ?? [],
                    helpers: $0.helpers,
                    plan: $0.plan
                ))
            }
        case "history":
            return decodeJSON(HistoryPage.Item.self).map(AgentSSEEvent.history)
        case "draft":
            if trimmed == "null" { return .draft(nil) }
            return decodeJSON(Draft.self).map { .draft($0) }
        case "draft_append":
            return decodeJSON(DraftAppendWire.self).map {
                .draftAppend(id: $0.id, offset: $0.offset, text: $0.text)
            }
        case "tool":
            return decodeJSON(ToolCall.self).map(AgentSSEEvent.tool)
        case "steps":
            if trimmed == "null" { return .steps([]) }
            return decodeJSON([TodoStep].self).map(AgentSSEEvent.steps)
        case "plan":
            if trimmed == "null" { return .plan(nil) }
            return decodeJSON(TurnPlan.self).map { .plan($0) }
        case "agent":
            return decodeJSON(Agent.self).map(AgentSSEEvent.agent)
        case "helpers":
            if trimmed == "null" { return .helpers(nil) }
            return decodeJSON(HelperList.self).map { .helpers($0) }
        case "end":
            return .end(reason: decodeJSON(EndWire.self)?.reason ?? "ended")
        default:
            return nil
        }
    }
}

/// Typed events emitted by `GET /api/bots/events`.
enum BotSSEEvent: Sendable, Equatable {
    struct Snapshot: Sendable, Equatable {
        let bots: [Bot]
        let main: String?
        let historyItems: [BotHistory.Entry]
        let historyMore: Bool
        let last: Int64?
        let approvals: [Approvals.Pending]?
        let cards: [BotHistory.Card]?
    }

    case snapshot(Snapshot)
    case entry(BotHistory.Entry)
    case bots(Directory)
    case approvals([Approvals.Pending])
    case cards([BotHistory.Card])
    case heartbeat

    static func decode(name: String, data: String) -> BotSSEEvent? {
        struct HistoryEnvelope: Decodable {
            let items: [BotHistory.Entry]
            var more: Bool? = nil
        }
        struct SnapshotWire: Decodable {
            let bots: [Bot]
            let main: String?
            let history: HistoryEnvelope?
            let last: Int64?
            let approvals: [Approvals.Pending]?
            let cards: [BotHistory.Card]?
        }
        struct ApprovalsEnvelope: Decodable {
            let approvals: [Approvals.Pending]?
            let pending: [Approvals.Pending]?
        }
        struct CardsEnvelope: Decodable {
            let cards: [BotHistory.Card]
        }

        let bytes = Data(data.utf8)
        func decodeJSON<T: Decodable>(_ type: T.Type) -> T? {
            try? WorkspaceAPI.decoder.decode(type, from: bytes)
        }

        switch name {
        case "snapshot":
            return decodeJSON(SnapshotWire.self).map {
                .snapshot(Snapshot(
                    bots: $0.bots,
                    main: $0.main,
                    historyItems: $0.history?.items ?? [],
                    historyMore: $0.history?.more ?? false,
                    last: $0.last,
                    approvals: $0.approvals,
                    cards: $0.cards
                ))
            }
        case "entry":
            return decodeJSON(BotHistory.Entry.self).map(BotSSEEvent.entry)
        case "bots":
            return decodeJSON(Directory.self).map(BotSSEEvent.bots)
        case "approvals":
            if let envelope = decodeJSON(ApprovalsEnvelope.self),
               let items = envelope.approvals ?? envelope.pending {
                return .approvals(items)
            }
            if let direct = decodeJSON([Approvals.Pending].self) {
                return .approvals(direct)
            }
            return nil
        case "cards":
            if let envelope = decodeJSON(CardsEnvelope.self) {
                return .cards(envelope.cards)
            }
            if let direct = decodeJSON([BotHistory.Card].self) {
                return .cards(direct)
            }
            return nil
        default:
            return nil
        }
    }
}

/// Exponential backoff (`0.5s -> 1s -> 2s -> 4s -> 8s -> 15s` + jitter) for SSE reconnect loops.
struct SSEBackoff: Sendable, Equatable {
    static let schedule: [Double] = [0.5, 1.0, 2.0, 4.0, 8.0, 15.0]
    private(set) var attempt: Int = 0

    mutating func reset() {
        attempt = 0
    }

    mutating func nextDelay(jitterFraction: Double = Double.random(in: 0...0.2)) -> Duration {
        let base = Self.schedule[min(attempt, Self.schedule.count - 1)]
        if attempt < Self.schedule.count - 1 {
            attempt += 1
        }
        let clampedJitter = max(0, min(jitterFraction, 0.5))
        return .milliseconds(Int((base * (1.0 + clampedJitter) * 1000.0).rounded()))
    }
}

enum SSEErrorAction: Sendable, Equatable {
    /// Stop retrying (401/403).
    case stop
    /// Degrade gracefully to HTTP polling (404/429).
    case degradeToPolling
    /// Retry with exponential backoff.
    case retry

    static func classify(_ error: Error) -> SSEErrorAction {
        guard let failure = error as? WorkspaceAPI.Failure else {
            return .retry
        }
        switch failure {
        case .unauthorized, .forbidden:
            return .stop
        case .http(let status, _) where status == 404 || status == 429:
            return .degradeToPolling
        default:
            return .retry
        }
    }
}

enum SSEClient {
    /// Dedicated ephemeral `URLSession` tuned for persistent Server-Sent Events streams.
    static let defaultSession: URLSession = URLSession(configuration: makeSessionConfiguration())

    static func makeSessionConfiguration(protocolClasses: [AnyClass]? = nil) -> URLSessionConfiguration {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 45
        config.timeoutIntervalForResource = 0
        config.waitsForConnectivity = false
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        if let protocolClasses {
            config.protocolClasses = protocolClasses
        }
        return config
    }

    private static func resolveSession(for api: WorkspaceAPI) -> (session: URLSession, ownsSession: Bool) {
        if let explicit = api.sseSession {
            return (explicit, false)
        }
        if api.session !== URLSession.shared,
           api.session !== WorkspaceAPI.defaultSession,
           let protocols = api.session.configuration.protocolClasses,
           !protocols.isEmpty {
            let config = makeSessionConfiguration(protocolClasses: protocols)
            return (URLSession(configuration: config), true)
        }
        return (defaultSession, false)
    }

    private static func makeSSERequest(api: WorkspaceAPI, path: String) -> URLRequest {
        var request = api.request(path, method: "GET", body: nil, timeout: 45)
        request.setValue("text/event-stream", forHTTPHeaderField: "Accept")
        request.setValue("no-cache", forHTTPHeaderField: "Cache-Control")
        request.cachePolicy = .reloadIgnoringLocalCacheData
        return request
    }

    static func streamAgentEvents(
        api: WorkspaceAPI,
        session: SessionRef,
        after: Int64? = nil
    ) -> AsyncThrowingStream<AgentSSEEvent, Error> {
        var path = "/api/agents/\(WorkspaceAPI.segment(session.address))/\(session.createdMs)/events"
        if let after {
            path += "?after=\(after)"
        }
        let request = makeSSERequest(api: api, path: path)
        return openStream(api: api, request: request) { frame in
            switch frame {
            case .comment:
                return .heartbeat
            case .event(let name, let data):
                return AgentSSEEvent.decode(name: name, data: data)
            }
        }
    }

    static func streamBotEvents(
        api: WorkspaceAPI,
        after: Int64? = nil
    ) -> AsyncThrowingStream<BotSSEEvent, Error> {
        var path = "/api/bots/events"
        if let after {
            path += "?after=\(after)"
        }
        let request = makeSSERequest(api: api, path: path)
        return openStream(api: api, request: request) { frame in
            switch frame {
            case .comment:
                return .heartbeat
            case .event(let name, let data):
                return BotSSEEvent.decode(name: name, data: data)
            }
        }
    }

    private static func openStream<Event: Sendable>(
        api: WorkspaceAPI,
        request: URLRequest,
        decodeFrame: @escaping @Sendable (SSEParser.Frame) -> Event?
    ) -> AsyncThrowingStream<Event, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                let (urlSession, ownsSession) = resolveSession(for: api)
                defer {
                    if ownsSession {
                        urlSession.invalidateAndCancel()
                    }
                }
                do {
                    let (bytes, response): (URLSession.AsyncBytes, URLResponse)
                    do {
                        (bytes, response) = try await urlSession.bytes(for: request)
                    } catch {
                        if Task.isCancelled || error is CancellationError || (error as? URLError)?.code == .cancelled {
                            continuation.finish()
                            return
                        }
                        throw WorkspaceAPI.Failure.unreachable(error.localizedDescription)
                    }

                    guard let http = response as? HTTPURLResponse else {
                        throw WorkspaceAPI.Failure.undecodable
                    }
                    switch http.statusCode {
                    case 200..<300:
                        break
                    case 401:
                        throw WorkspaceAPI.Failure.unauthorized
                    case 403:
                        throw WorkspaceAPI.Failure.forbidden
                    default:
                        throw WorkspaceAPI.Failure.http(
                            http.statusCode,
                            "The server answered with status \(http.statusCode)."
                        )
                    }

                    var parser = SSEParser()
                    var chunk: [UInt8] = []
                    chunk.reserveCapacity(1024)

                    for try await byte in bytes {
                        if Task.isCancelled { break }
                        chunk.append(byte)
                        if byte == 0x0A || chunk.count >= 4096 {
                            let frames = parser.feed(Data(chunk))
                            chunk.removeAll(keepingCapacity: true)
                            for frame in frames {
                                if let event = decodeFrame(frame) {
                                    continuation.yield(event)
                                }
                            }
                        }
                    }

                    if !chunk.isEmpty {
                        let frames = parser.feed(Data(chunk))
                        for frame in frames {
                            if let event = decodeFrame(frame) {
                                continuation.yield(event)
                            }
                        }
                    }
                    continuation.finish()
                } catch {
                    if Task.isCancelled || error is CancellationError || (error as? URLError)?.code == .cancelled {
                        continuation.finish()
                    } else if let failure = error as? WorkspaceAPI.Failure {
                        continuation.finish(throwing: failure)
                    } else {
                        continuation.finish(throwing: WorkspaceAPI.Failure.unreachable(error.localizedDescription))
                    }
                }
            }
            continuation.onTermination = { _ in
                task.cancel()
            }
        }
    }
}

import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// The SwarmHub bridge that runs beside Herdr Core (`HerdrWorkspace/`, `swarmhub-herdr`), over its local HTTP API.
/// Herdr Core runs agent programs in terminals; the bridge launches them from Core's templates, types tasks into them
/// and saves each finished reply through the agent's own Stop hook. This client only talks to the bridge.
///
/// The bridge listens on loopback and refuses any request whose `Host` is not `127.0.0.1:<port>` or
/// `localhost:<port>`; a `POST` must also carry the matching `Origin`. An app-managed SSH forward can listen on
/// another local port while sending the bridge’s own Host and Origin. Foundation only for Linux checks.
struct HerdrClient: Sendable {
    struct Template: Decodable, Sendable, Equatable {
        /// On a template: its agent program. On a saved session (`Profile.Session`): also the model the agent was
        /// started on, `modelId` and its `model` label, both nil when it was started without one.
        struct Runtime: Decodable, Sendable, Equatable {
            let harness: String?; let provider: String?; let model: String?; var modelId: String? = nil
            /// The short name people call the agent program by ("Claude"), when the server sends one (`display_name`).
            var displayName: String? = nil
            var managedAccountId: String? = nil
        }
        /// A model the template offers by name (the bridge's `runtime-catalog.json`).
        struct Model: Decodable, Sendable, Equatable {
            let id: String
            var label: String?
            var supportedEfforts: [String]? = nil
            var defaultEffort: String? = nil
        }
        let name: String; let description: String?; let error: String?; let runtime: Runtime?
        /// Set when the template can start its agent on a chosen model; `discoverModels` when the agent program can list them.
        var supportsToolReview: Bool? = nil
        var toolReviewProgram: String? = nil
        var toolReviewCommandSha256: String? = nil
        var supportsDocumentReview: Bool? = nil
        var supportsSessionCap: Bool? = nil
        var modelAgent: String? = nil; var models: [Model]? = nil; var discoverModels: Bool? = nil
        /// The program is in beta on this server, which then lists it after the others, so it is "the server's
        /// first" only when it is the only one. `note` is the server's one sentence on what it cannot do yet,
        /// shown where a program is chosen (`HerdrProgramNote`). A server from before betas sends neither.
        var beta: Bool? = nil; var note: String? = nil
        var takesModel: Bool { modelAgent != nil }
        /// The agent program by the name people use for it ("Claude"): the server's `display_name`, else the program's
        /// own name without a word that only says what kind of program it is (`HerdrProgramName`). nil when the
        /// template names no program.
        var programName: String? {
            if runtime?.managedAccountId != nil { return runtime?.displayName }
            return HerdrProgramName.friendly(display: runtime?.displayName, program: runtime?.harness)
        }
        /// What a choice of this template reads as: the program's friendly name, never the template's own name unless
        /// it names no program. Two choices that would read the same are told apart by `HerdrProgramName.labels`.
        var label: String { programName ?? name }

        /// Some runtimes advertise the provider as their display name (Gemini through Antigravity).
        var programDetail: String? {
            guard runtime?.managedAccountId == nil, let program = HerdrProgramName.friendly(display: nil, program: runtime?.harness),
                  program.caseInsensitiveCompare(label) != .orderedSame else { return nil }
            return program
        }
        var pickerLabel: String { programDetail.map { "\(label) · \($0)" } ?? label }
    }

    struct SessionUsage: Decodable, Sendable, Equatable {
        let contextTokens: Int64?
        let windowTokens: Int64?
        let totalTokens: Int64
        let opencodeCostUsd: Double?

        var estimatedCost: String? {
            guard let amount = opencodeCostUsd, amount.isFinite, amount > 0 else { return nil }
            if amount < 0.0001 { return "< " + 0.0001.formatted(.currency(code: "USD").precision(.fractionLength(4))) }
            return amount.formatted(.currency(code: "USD").precision(.fractionLength(2...4)))
        }

        var contextPercent: Int? {
            guard let contextTokens, contextTokens >= 0, let windowTokens, windowTokens > 0 else { return nil }
            return Int((100 * min(1, Double(contextTokens) / Double(windowTokens))).rounded())
        }
    }

    static let codexReferenceBytes = "[SwarmHub turn ]\n".utf8.count + 36

    struct CodexHealth: Decodable, Sendable, Equatable {
        enum State: String, Decodable, Sendable {
            case running, reconnecting, recovered, failed
            case connectionFailed = "connection_failed"
        }

        let reference: String
        let state: State
        let attempt: [UInt32]?

        var status: HerdrTurnStatus? {
            switch state {
            case .running: nil
            case .recovered: .runtimeRecovered
            case .failed, .connectionFailed: .runtimeFailed(connection: state == .connectionFailed)
            case .reconnecting:
                .runtimeReconnecting(program: "Codex", detail: attempt.flatMap {
                    guard $0.count == 2, $0[0] > 0, $0[0] <= $0[1] else { return nil }
                    return "Attempt \($0[0]) of \($0[1])."
                })
            }
        }
    }

    struct Agent: Decodable, Sendable, Equatable {
        struct Status: Decodable, Sendable, Equatable { let state: String?; var kind: String? = nil; var msg: String? = nil }
        /// Core types the first task only once the agent reports that it is ready; a start-up prompt leaves it unsent.
        struct FirstMessage: Decodable, Sendable, Equatable { let sent: Bool? }
        let address: String; let name: String; let state: String; let createdMs: UInt64; let template: String?; let status: Status?
        var firstMessage: FirstMessage? = nil
        var bot: String? = nil
        var vaultSessionStale: Bool?
        var autoRestartPending: Bool?
        var documentReadOnly: Bool? = nil
        var launchToolReview: Bool? = nil
        var reviewedRole: BotAgentSettings.ReviewedRole? = nil
        var sessionCapCents: Int? = nil, spendRefusals: Int? = nil, spendRefusalReason: String? = nil
        var sessionUsage: SessionUsage? = nil
        var codexSessionModel: String? = nil
        var codexHealth: [CodexHealth]? = nil
        func codexStatus(for reference: String?) -> HerdrTurnStatus? {
            guard let reference else { return nil }
            return codexHealth?.first { $0.reference == reference }?.status
        }
        var codexSandbox: String?
        var codexPolicy: String?
        var codexReviewer: String?
        var codexReviewEvent: String?
        var reviewDescription: String? {
            let reviewer = switch codexReviewer {
            case "user": "This Codex session routes permission requests to you."
            case "auto_review": "This Codex session routes eligible permission requests to automatic review."
            default: ""
            }
            let event = switch codexReviewEvent {
            case "human_requested": "Codex asked for a human decision on its last permission request."
            case "auto_approved": "Automatic review approved the last request."
            case "auto_denied": "Automatic review denied the last request."
            case "auto_incomplete": "Automatic review did not complete."
            default: ""
            }
            let mode = [codexSandbox, codexPolicy].compactMap { $0 }.joined(separator: " · ")
            return [mode, reviewer, event].filter { !$0.isEmpty }.isEmpty ? nil : [mode, reviewer, event].filter { !$0.isEmpty }.joined(separator: " ")
        }
        var openCodeFirstTask: String? = nil
        var reason: String? = nil
        /// Set for a helper: the agent that started it (`HerdrHelpers.swift`). A bot's own agent has none.
        var parent: AgentRef? = nil
        /// From a bridge that starts agents ahead of their first message (`warm`). `ready` is false only while such an
        /// agent's program has not reported to Core yet: a message sent then is kept by the bridge and typed when it
        /// has. `warm` stays true until a task has reached the agent, and until then the bridge ends it at
        /// `warmEndsMs` for being idle. An older bridge sends none of them.
        var ready: Bool? = nil, warm: Bool? = nil, warmEndsMs: UInt64? = nil
        var activeHumanTask: Int? = nil
        var opencodeApi: Bool? = nil
        var taskId: Int? = nil
        /// Core says `working` only for a command that a finished turn left in the background; the turn has replied.
        /// Older workspaces send nothing.
        var backgroundOnly: Bool? = nil
        /// The shell commands a bot's agent has running in the background. They are no helpers and no work of the bot.
        var backgroundCommands: [BackgroundCommand]? = nil
        /// How messages reach a session that is not typed into ("claude_stream", "agy_acp", "codex_rpc").
        var turnTransport: String? = nil
        /// Whether a running turn takes another message (the server's `Protocol::steers`). Antigravity ACP and the
        /// Claude stream take one only when they are idle again, so for them it is the next message.
        var takesMessagesMidTurn: Bool { turnTransport != "agy_acp" && turnTransport != "claude_stream" }
        /// False for a session that runs without a terminal. Older workspaces send nothing, and theirs all have one.
        var interactive: Bool? = nil
        var hasTerminal: Bool { interactive != false }
        /// The transport in words, for a badge.
        var transportLabel: String { Self.transportLabel(turnTransport) }
        static func transportLabel(_ transport: String?) -> String {
            switch transport {
            case "claude_stream": "Claude stream (background)"
            case "agy_acp": "Antigravity ACP (background)"
            case "codex_rpc": "Codex app server (background)"
            default: "Background session"
            }
        }
        var isLive: Bool { state == "live" }
        var ref: AgentRef { AgentRef(address: address, createdMs: createdMs) }
        /// It is at a turn, not only kept `working` by a command that outlives one.
        var isInTurn: Bool { ["working", "running"].contains(status?.state ?? "") && backgroundOnly != true }
        /// Running, but its program is not ready for a task yet.
        var isStarting: Bool { isLive && ready == false && status?.state != "blocked" }
        func promptFailure(program: String?) -> Failure {
            status?.kind?.lowercased() == "auth"
                ? .signInRequired(ref, program)
                : .waitingAtPrompt
        }

        var isIdleForRollover: Bool {
            switch status?.state {
            case "idle", "done": return (!isStarting || warm == true) && firstMessage?.sent != false
            case nil: return warm == true && firstMessage == nil
            default: return false
            }
        }
    }

    struct Workspace: Decodable, Sendable {
        let core: String?; let version: String?; let agents: [Agent]; var templates: [Template]
        var terminalPreview: Bool? = nil
        /// What the workspace server says it is (`HerdrUpdates.swift`); `version` above is Herdr Core's. A server
        /// from before it said so sends none.
        var bridge: HerdrBridgeInfo? = nil
        var attachments: Bool? = nil
        var botSleep: Bool? = nil
        var taskStatuses: [TaskStatus]? = nil
        /// Only overrides are listed. An absent map means this bridge didn't report effort.
        var botReasoningEfforts: [String: String]? = nil
        var botMessageQueue: Bool? = nil
        var botChoiceReply: Bool? = nil
        var botWorkspaces: Bool? = nil
        var reviewedRolesV1: Bool? = nil
        var routineTransfers: Bool? = nil
        var workspaceRoot: String? = nil
        var endIfIdle: Bool? = nil
        var relaunchPreservesHandoffs: Bool? = nil
        /// Whether this workspace bridge honours `relaunch: true` without ending accepted hand-offs.
        /// Accepts explicit capability advertisement or bridge version 0.2.64+ (which shipped the behaviour before the flag).
        var supportsRelaunchPreservingHandoffs: Bool {
            if let explicit = relaunchPreservesHandoffs { return explicit }
            guard let version = bridge?.version else { return false }
            let core = version.split(separator: "-", maxSplits: 1).first.map(String.init) ?? version
            let parts = core.split(separator: ".").compactMap { Int($0) }
            guard parts.count >= 3 else { return false }
            return (parts[0], parts[1], parts[2]) >= (0, 2, 64)
        }
        var messageIdempotency: Bool? = nil
        var supportsMessageIdempotency: Bool { messageIdempotency == true }
        var asyncMessageIngest: Bool? = nil
        var supportsAsyncMessageIngest: Bool { asyncMessageIngest == true }

        // The person queue shipped with workspace 0.2.70, before a capability flag.
        var supportsPersonQueue: Bool {
            guard let version = bridge?.version else { return false }
            guard let release = version.split(separator: "-", maxSplits: 1).first else { return false }
            let parts = release.split(separator: ".").compactMap { Int($0) }
            return parts.count == 3 && (parts[0], parts[1], parts[2]) >= (0, 2, 70)
        }
        var helperResults: Bool? = nil
        var helperParentsQuery: Bool? = nil
        var helperSessionParents: [AgentRef]? = nil
        var archivedHelperParents: [ArchivedHelperParent]? = nil
        var includesHelperParents: Bool { helperSessionParents != nil && archivedHelperParents != nil }
        /// Addresses a phone may use for this server (`SWARMHUB_REMOTE_HOSTS`), for the pairing QR code.
        var remoteHosts: [String]? = nil
        /// The AI accounts' usage limits this server's agents reported (`AIQuota`); nil from an older server.
        var aiQuota: [AIQuota]? = nil
        /// Optional live server load telemetry (`ServerLoadSnapshot`); nil from an older server.
        var serverLoad: ServerLoadSnapshot? = nil
        var codexTurnSteer: Bool? = nil
        var terminalTurnSteer: Bool? = nil
        /// The server takes a steer into an agent's turn in progress that the app did not start (`steerCurrentTurn`).
        var currentTurnSteer: Bool? = nil
        /// A steer and a queued message with the same client ID are one message there, so queueing it after a steer
        /// whose answer was lost cannot deliver it twice.
        var steerQueueFallback: Bool? = nil
        var launchAttachments: Bool? = nil
        var groupWorkflowFile: Bool? = nil
        func launchTemplate(named name: String?) -> Template? {
            templates.first { $0.error == nil && (name == nil || $0.name == name) }
        }
        /// The server's name for the agent program `agent` runs ("Codex"); nil when its template names none.
        func program(of agent: Agent) -> String? { templates.first { $0.name == agent.template }?.programName }
    }

    /// A bot's saved profile on the bridge, with its newest sessions and what each was launched with.
    struct Profile: Decodable, Sendable {
        struct Session: Decodable, Sendable, Equatable {
            let address: String; let createdMs: UInt64
            var runtime: Template.Runtime? = nil
            var core: String? = nil
        }
        let id: Int; let runtimeName: String
        var sessions: [Session]? = nil
    }

    /// One saved row of a session: `task` (what was sent) or `reply` (what the agent's hook saved).
    /// Other kinds (files, snapshots) carry no text; they decode with an empty one and are skipped.
    /// `state` on a task says how far it got: "sent", "pending" while the bridge keeps it for an agent that is still
    /// starting, "not_sent" when it was never typed (`detail` then says why).
    struct Item: Decodable, Sendable, Equatable {
        let id: Int; let kind: String; let text: String
        var state: String? = nil, detail: String? = nil
        struct Quote: Decodable, Sendable, Equatable { let id: Int }
        struct FileRef: Decodable, Sendable, Equatable { let id: Int; let name: String; let bytes: Int }
        var answerTo: Quote?, replyTo: Quote?
        var replyToId: Int? = nil
        var replyToExcerpt: String? = nil
        var replyToIds: [Int]? = nil
        var answerId: Int? = nil
        var isUserMessage: Bool? = nil
        var clientMessageId: String? = nil
        var files: [FileRef]? = nil
        var atMs: Int64?
        var codexModel: String?, codexRerouted: Bool?
        var pageId: Int?, pageRevision: Int?
        var memoryProposal: String?
        var emailDraft: String? = nil
        /// The finished plan that belongs to this answer, or to this task when no answer came.
        var plan: TurnPlan? = nil
        enum CodingKeys: CodingKey { case plan, id, kind, text, state, detail, pageId, pageRevision, memoryProposal, emailDraft, answerTo, replyTo, replyToId, replyToExcerpt, replyToIds, answerId, isUserMessage, files, atMs, codexModel, codexRerouted, clientMessageId }
        init(id: Int, kind: String, text: String, state: String? = nil, detail: String? = nil, memoryProposal: String? = nil,
             emailDraft: String? = nil,
             replyToId: Int? = nil, replyToExcerpt: String? = nil, replyToIds: [Int]? = nil, answerId: Int? = nil,
             isUserMessage: Bool? = nil, clientMessageId: String? = nil, files: [FileRef]? = nil, atMs: Int64? = nil,
             pageId: Int? = nil, pageRevision: Int? = nil) {
            self.id = id; self.kind = kind; self.text = text; self.state = state; self.detail = detail
            self.memoryProposal = memoryProposal; self.emailDraft = emailDraft
            self.replyToId = replyToId; self.replyToExcerpt = replyToExcerpt; self.replyToIds = replyToIds; self.answerId = answerId
            self.isUserMessage = isUserMessage; self.clientMessageId = clientMessageId; self.files = files
            self.atMs = atMs; self.pageId = pageId; self.pageRevision = pageRevision
        }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(Int.self, forKey: .id); kind = try c.decode(String.self, forKey: .kind)
            text = (try? c.decodeIfPresent(String.self, forKey: .text)) ?? ""
            answerTo = try c.decodeIfPresent(Quote.self, forKey: .answerTo)
            replyTo = try c.decodeIfPresent(Quote.self, forKey: .replyTo)
            replyToId = try? c.decodeIfPresent(Int.self, forKey: .replyToId)
            replyToExcerpt = try? c.decodeIfPresent(String.self, forKey: .replyToExcerpt)
            replyToIds = try? c.decodeIfPresent([Int].self, forKey: .replyToIds)
            answerId = try? c.decodeIfPresent(Int.self, forKey: .answerId)
            isUserMessage = try? c.decodeIfPresent(Bool.self, forKey: .isUserMessage)
            clientMessageId = try? c.decodeIfPresent(String.self, forKey: .clientMessageId)
            files = try? c.decodeIfPresent([FileRef].self, forKey: .files)
            atMs = try c.decodeIfPresent(Int64.self, forKey: .atMs)
            codexModel = try c.decodeIfPresent(String.self, forKey: .codexModel)
            codexRerouted = try c.decodeIfPresent(Bool.self, forKey: .codexRerouted)
            pageId = try c.decodeIfPresent(Int.self, forKey: .pageId)
            pageRevision = try c.decodeIfPresent(Int.self, forKey: .pageRevision)
            memoryProposal = try? c.decodeIfPresent(String.self, forKey: .memoryProposal)
            emailDraft = try? c.decodeIfPresent(String.self, forKey: .emailDraft)
            plan = try? c.decodeIfPresent(TurnPlan.self, forKey: .plan)
            state = try? c.decodeIfPresent(String.self, forKey: .state); detail = try? c.decodeIfPresent(String.self, forKey: .detail)
        }
        /// A memory-suggestion placeholder row inserted by `swarmhub-herdr propose-memory`.
        var isMemoryProposal: Bool { kind == "reply" && memoryProposal != nil }
        /// An email-draft placeholder row inserted by `swarmhub-herdr propose-email`.
        var isEmailDraft: Bool { kind == "reply" && emailDraft != nil }
        /// Why a Claude turn failed, saved by the workspace as a reply row (`history::CLAUDE_ERROR_DETAIL`). It is no
        /// answer of the bot.
        static let claudeErrorDetail = "Claude Code error"
        var isClaudeError: Bool { kind == "reply" && detail == Self.claudeErrorDetail }
        /// A task that was never typed into the agent.
        var wasNotSent: Bool { kind == "task" && state == "not_sent" }
        /// The bridge tried to type the task and saw no turn start.
        var startNotObserved: Bool { kind == "task" && state == "start_not_observed" }
        /// Counts tasks that may still be answered, including those whose start the bridge could not observe.
        var reachedAgent: Bool { kind == "task" && !wasNotSent }
    }

    /// A tool call the agent's hooks reported (`tool_activity` in the bridge): `seq` only grows; `detail` is the
    /// command, file, search or address in one line.
    struct ToolCall: Decodable, Sendable, Equatable {
        let seq: UInt64
        let tool: String
        let detail: String?
        let finished: Bool
        let failed: Bool
        var startedMs: Int64? = nil
        var completedMs: Int64? = nil
    }

    /// A task on its way: the session it went to and the last saved row and tool call before it, so its reply and
    /// its tool calls are the ones after those.
    struct Turn: Sendable, Equatable {
        let core: String; let address: String; let createdMs: UInt64; let after: Int; let launched: Bool
        var steerReference: String? = nil
        var codexReference: String? = nil
        var submittedText: String? = nil
        var priorSpendRefusals: Int = 0
        var afterTool: UInt64 = 0
        /// The server's name for the agent program that answers, for the status lines; nil when it gives none.
        var program: String? = nil
        /// The bridge keeps the message for an agent that is still starting, and types it when the agent is ready.
        var queued = false
        var personQueued = false
        var allowsConcurrentPersonMessages = false
        /// The server's journal task id for the user message that started this turn, when reported.
        var taskID: Int? = nil
        var recoveredReply: Item? = nil
        /// The agent program is still starting when the turn begins: it was launched for it, or is not ready yet.
        var starting: Bool { launched || (queued && !personQueued) }
    }

    enum Failure: LocalizedError, Equatable {
        case invalidURL, unauthorized, refusedHost, http(Int, String), noTemplate, ended, silent, waitingAtPrompt, personQueueUnconfirmed, unconfirmedDelivery, startNotObserved, notDelivered(String?), agentError(String)
        case signInRequired(AgentRef, String?)
        var errorDescription: String? {
            switch self {
            case .signInRequired: "Sign in here. Your message is sent once you are signed in."
            case .invalidURL: "The server address is not valid. Use http://127.0.0.1:8787, or the port you forwarded."
            case .unauthorized: "The server did not accept the access key. Open Settings → Servers and check the connection."
            case .refusedHost: "The workspace refused the connection address. For an older workspace over SSH, free its matching local port or update the workspace."
            case .http(_, let message): message
            case .noTemplate: "This server has no AI this bot can run on. Choose one in its Details, under Model."
            case .ended: "The bot stopped before it replied. Send your message again."
            case .silent: "The bot finished without a reply. If its chat shows a terminal prompt, choose Answer here to inspect it."
            // The server's own sentence says why and what to look at; without one, the same in the app's words.
            case .notDelivered(let why): why.map { "\($0) Choose Retry in chat once the bot is ready." } ?? "The bot did not get ready. Answer any terminal prompt in this chat, then choose Retry."
            case .agentError(let detail): detail
            case .personQueueUnconfirmed: "The workspace could not confirm whether it queued this message. Check the conversation."
            case .unconfirmedDelivery: "The workspace could not confirm delivery. Check the conversation before sending the message again."
            case .startNotObserved: "The bot may not have received your message. Check its terminal or chat before retrying."
            case .waitingAtPrompt: "The bot is waiting at a terminal prompt."
            }
        }
    }

    let baseURL: URL
    let token: String
    var expectsDocumentReview = false
    var expectsToolReview = false
    var expectedReviewedRole: BotAgentSettings.ReviewedRole? = nil
    var expectedSessionCapCents: Int? = nil
    var forwardedHost: String? = nil
    var session: URLSession = .shared
    private static let deliverySession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpMaximumConnectionsPerHost = 6
        configuration.timeoutIntervalForResource = 35
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        return URLSession(configuration: TestRunGuard.guarded(configuration))
    }()
    static func withDeliveryTransport<T: Sendable>(status: @escaping @Sendable (HerdrTurnStatus) -> Void = { _ in },
                                                    operation: @Sendable () async throws -> T) async rethrows -> T {
        try await $deliveryStatus.withValue(status, operation: operation)
    }

    private static let deliveryReadSeconds: TimeInterval = 8
    private static let deliveryPostSeconds: TimeInterval = 15
    @TaskLocal private static var deliveryStatus: (@Sendable (HerdrTurnStatus) -> Void)?
    var deliveryHistory = HerdrDeliveryHistory()
    /// Dedicated URLSession for chat media previews (images and video Range requests) so multi-MB transfers
    /// never queue behind or starve control-plane API / SSE traffic on `URLSession.shared` over SSH tunnels.
    static let mediaSession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpMaximumConnectionsPerHost = 6
        configuration.timeoutIntervalForRequest = 60
        configuration.timeoutIntervalForResource = 300
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        configuration.urlCache = nil
        return URLSession(configuration: TestRunGuard.guarded(configuration))
    }()
    /// Uses an explicitly injected test session when present, otherwise the dedicated `mediaSession`.
    var effectiveMediaSession: URLSession { session === URLSession.shared ? Self.mediaSession : session }
    /// Per-server short-TTL cache & in-flight coalescer for `/api/workspace` and `/api/profiles`.
    var readCache: HerdrWorkspaceCache? = nil
    /// Between two reads of a session while waiting for its reply, and between two looks at the agent's status.
    var pollInterval: Duration = .milliseconds(400)
    var agentCheckInterval: Duration = .seconds(2)
    /// The polling fallback (`polledReply`) reads a turn every `polledReplyInterval` (one second at the default
    /// `pollInterval`) while it hears something, and backs off to three times that while the turn is quiet.
    var polledReplyInterval: Duration { pollInterval * 2.5 }
    func nextPolledReplyDelay(after current: Duration, heard: Bool) -> Duration {
        heard ? polledReplyInterval : min(current * 2, polledReplyInterval * 3)
    }
    /// Retry budget for reading a turn the workspace already accepted. Its command is never submitted again.
    var reconnectLimit: Duration = .seconds(120)
    /// Direct chat can park its unsent message in the durable queue, including during model preparation.
    @TaskLocal static var queueWhenBusy = false
    @TaskLocal static var allowsPersonQueue = false
    struct BusySession: LocalizedError {
        let core: String
        let ref: AgentRef
        var waitingForModelSwitch = false
        var errorDescription: String? { "The bot is finishing its current task." }
    }
    /// Runs before every request. A server reached over SSH opens its port forward here when it is not up
    /// (`HerdrTunnels.ensure`) and returns its current loopback port.
    var prepare: (@Sendable () async throws -> Int)? = nil
    /// Recovers a dropped connection (such as a half-dead SSH port forward) before retrying an idempotent request once.
    var recover: (@Sendable () async throws -> Int)? = nil
    var recoverTunnel: (@Sendable (Int) async throws -> Int)? = nil
    var tunnelAnswered: (@Sendable (Int) -> Void)? = nil
    /// Resolved transport route for `.ssh` servers routed through `HerdrTransportRouter` (direct HTTPS or SSH loopback).
    struct ResolvedTransport: Equatable, Sendable {
        let baseURL: URL
        let forwardedHost: String?
        var isDirectHTTPS: Bool {
            forwardedHost == nil && baseURL.scheme?.lowercased() == "https" && !HerdrClient.isLoopback(baseURL)
        }
    }
    var prepareTransport: (@Sendable () async throws -> ResolvedTransport)? = nil
    var transportFailed: (@Sendable (ResolvedTransport, Error) async throws -> ResolvedTransport?)? = nil
    var transportAnswered: (@Sendable (ResolvedTransport) -> Void)? = nil
    /// Whether the connection this server's bots share is up, so a request goes out at once. Set for `.ssh` servers.
    var isTransportConnected: (@Sendable () -> Bool)? = nil
    /// What a message that has not been posted yet is waiting for: the connection while it is being opened, otherwise
    /// only the send itself. A server with nothing to open first never says that it connects.
    var sendTransportStatus: HerdrTurnStatus {
        isTransportConnected?() ?? (prepare == nil && prepareTransport == nil) ? .sending : .connecting
    }
    /// Builds an on-demand SSH loopback tunnel client for flows requiring loopback callbacks (Google OAuth).
    var sshTunnelClient: (@Sendable (URLSession) throws -> HerdrClient)? = nil
    /// Notified whenever `/api/workspace` decodes cleanly so the store can auto-populate `directAddress`.
    var onWorkspaceLoaded: (@Sendable (Workspace) -> Void)? = nil
    /// Optional selection check for mutations initiated from a workspace-specific view.
    var beforeMutation: (@MainActor @Sendable () throws -> Void)? = nil
    /// How a turn is followed: on the bridge's event stream (`HerdrEvents.swift`), with the polling routes as the
    /// fallback when the stream cannot be opened or keeps breaking; or by polling alone.
    enum Following: Sendable { case stream, polling }
    var following = Following.stream
    /// The body of a streamed answer, chunk by chunk; nil reads it from the network (`HerdrByteStream`). Checks put a
    /// stream that fails or breaks here.
    var byteSource: (@Sendable (URLRequest) -> AsyncThrowingStream<Data, Error>)? = nil
    /// How often in a row a turn's stream may fail to open or break before the turn is polled instead.
    var streamAttempts = 3

    /// `http://127.0.0.1:8787` and the like: http or https, a host, no path beyond `/`.
    static func validatedBaseURL(_ raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let url = URL(string: trimmed.hasSuffix("/") ? String(trimmed.dropLast()) : trimmed), let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https", url.host?.isEmpty == false, url.path.isEmpty, url.query == nil else { return nil }
        return url
    }

    /// The bridge accepts 1–32 of `a-z 0-9 . - _` for an agent. `suffix` (from the bot's id) keeps one bot on one
    /// agent when the bot is renamed; the readable part is what shows in Herdr's own lists.
    static func agentName(for display: String, suffix: String) -> String {
        let tail = String(suffix.lowercased().filter { $0.isASCII && ($0.isLetter || $0.isNumber) }.prefix(6))
        var slug = ""
        for character in display.lowercased() {
            if character.isASCII, character.isLetter || character.isNumber { slug.append(character) } else if !slug.isEmpty, slug.last != "-" { slug.append("-") }
        }
        while slug.last == "-" { slug.removeLast() }
        slug = String(slug.prefix(32 - tail.count - 1))
        while slug.last == "-" { slug.removeLast() }
        return slug.isEmpty ? "agent-\(tail)" : "\(slug)-\(tail)"
    }

    static func suffix(of name: String) -> String { name.split(separator: "-").last.map(String.init) ?? name }

    // MARK: Requests

    func workspace(useCache: Bool = false) async throws -> Workspace {
        guard let readCache else { return Self.offered(try await get("/api/workspace")) }
        return try await readCache.workspace(useCache: useCache) {
            Self.offered(try await self.get("/api/workspace"))
        }
    }

    func serverLoad() async throws -> ServerLoadSnapshot {
        try await get("/api/server-load", timeout: 10)
    }

    func serverLoadAverage() async throws -> Double? {
        try await serverLoad().oneMinuteLoadAverage
    }

    /// The workspace as the app uses it: an older server still lists the retired Gemini CLI (`HerdrRetiredProgram`).
    static func offered(_ workspace: Workspace) -> Workspace {
        var workspace = workspace
        workspace.templates = HerdrRetiredProgram.offered(workspace.templates)
        return workspace
    }

    func workspaceWithHelperParents(preferLegacy: Bool) async throws -> (workspace: Workspace, prefersLegacy: Bool) {
        let generation = await readCache?.currentGeneration()
        let (workspace, prefersLegacy) = try await workspaceWithHelperParentsAsSent(preferLegacy: preferLegacy)
        let offered = Self.offered(workspace)
        if let generation {
            await readCache?.recordWorkspace(offered, ifGeneration: generation)
        }
        return (offered, prefersLegacy)
    }

    private func workspaceWithHelperParentsAsSent(preferLegacy: Bool) async throws -> (workspace: Workspace, prefersLegacy: Bool) {
        let nativePath = "/api/workspace?helper_parents=true"
        let legacyPath = "/api/workspace?codejobs=true"
        if preferLegacy {
            let legacy: Workspace = try await get(legacyPath)
            if legacy.includesHelperParents {
                // The current bridge advertises the native query even when answering its alias.
                return (legacy, legacy.helperParentsQuery != true)
            }
            return (try await get(nativePath), false)
        }
        let native: Workspace = try await get(nativePath)
        if native.includesHelperParents { return (native, false) }
        // A successful older roster silently ignores the native query and omits both arrays.
        let legacy: Workspace = try await get(legacyPath)
        return (legacy, legacy.includesHelperParents && legacy.helperParentsQuery != true)
    }
    func profiles(useCache: Bool = false) async throws -> [Profile] {
        guard let readCache else { return try await get("/api/profiles") }
        return try await readCache.profiles(useCache: useCache) {
            try await self.get("/api/profiles")
        }
    }

    struct HistoryPage: Decodable { let items: [Item]; let before: Int?; var more: Bool? = nil }
    func historyPage(core: String, address: String, createdMs: UInt64, before: Int? = nil, after: Int? = nil, limit: Int? = nil, markup: Bool? = nil) async throws -> HistoryPage {
        var query: [String] = []
        if let before { query.append("before=\(before)") }
        if let after { query.append("after=\(after)") }
        if let limit { query.append("limit=\(limit)") }
        if let markup { query.append("markup=\(markup ? 1 : 0)") }
        let suffix = query.isEmpty ? "" : "?" + query.joined(separator: "&")
        return try await get("/api/history/\(core)/\(address)/\(createdMs)\(suffix)")
    }

    struct BotJournalSession: Codable, Sendable, Equatable {
        let core: String
        let address: String
        let createdMs: UInt64
    }

    struct BotJournalPage: Decodable, Sendable {
        let session: BotJournalSession?
        let items: [Item]
        let before: Int?
        var more: Bool? = nil
    }

    func botJournal(botID: UUID, before: Int? = nil, after: Int? = nil, limit: Int = 60) async throws -> BotJournalPage {
        var query: [String] = ["limit=\(max(1, min(limit, 100)))", "markup=0"]
        if let before { query.append("before=\(before)") }
        if let after { query.append("after=\(after)") }
        let path = "/api/bots/\(botID.uuidString.lowercased())/journal?\(query.joined(separator: "&"))"
        return try await get(path)
    }

    func history(core: String, address: String, createdMs: UInt64) async throws -> [Item] {
        try await historyPage(core: core, address: address, createdMs: createdMs).items
    }

    struct Preview: Decodable, Sendable, Equatable {
        struct Draft: Decodable, Sendable, Equatable { let text: String }
        let draft: Draft?
        let tools: [ToolCall]?
        let steps: [HerdrTodoStep]?
        let plan: TurnPlan?
    }

    /// What a running turn shows before its reply is saved: the reply so far, when the template publishes one,
    /// the launch's newest tool calls, and the live checklist steps. Older bridges omit `tools`, `steps` and `plan`.
    func preview(core: String, address: String, createdMs: UInt64) async throws -> (draft: String?, tools: [ToolCall], steps: [HerdrTodoStep], plan: TurnPlan?) {
        let preview: Preview = try await get("/api/history/\(core)/\(address)/\(createdMs)/draft")
        return (preview.draft?.text, preview.tools ?? [], preview.steps ?? [], preview.plan)
    }

    /// Global fleet todos across all bots on this workspace server (`GET /api/fleet/todos`).
    func fleetTodos() async throws -> FleetTodosResponse {
        try await coreAPI.fleetTodos(as: FleetTodosResponse.self)
    }

    /// Global fleet message board (`GET /api/fleet/board`, read-only).
    func fleetBoard(
        state: String? = nil,
        channel: String? = nil,
        bot: String? = nil,
        limit: Int? = nil
    ) async throws -> FleetBoardSnapshot {
        try await coreAPI.fleetBoard(state: state, channel: channel, bot: bot, limit: limit)
    }

    /// Single fleet message board entry with full history (`GET /api/fleet/board/{id}`, read-only).
    func fleetBoardEntry(id: Int64) async throws -> FleetBoardEntryDetail {
        try await coreAPI.fleetBoardEntry(id: id)
    }

    func listPlaybooks(botID: String) async throws -> [BotPlaybook] {
        try await coreAPI.listPlaybooks(botID: botID)
    }

    func upsertPlaybook(botID: String, draft: BotPlaybookDraft) async throws -> BotPlaybook {
        try await coreAPI.upsertPlaybook(botID: botID, draft: draft)
    }

    func verifyPlaybook(botID: String, slug: String, isFleet: Bool = false) async throws -> BotPlaybook {
        try await coreAPI.verifyPlaybook(botID: botID, slug: slug, isFleet: isFleet)
    }

    func setPlaybookEnabled(botID: String, slug: String, enabled: Bool, isFleet: Bool = false) async throws -> BotPlaybook {
        try await coreAPI.setPlaybookEnabled(botID: botID, slug: slug, enabled: enabled, isFleet: isFleet)
    }

    typealias BotTodoEnvelope = SwarmHubCore.BotTodoEnvelope

    /// Creates a user-added todo for a bot (`POST /api/bots/{bot_id}/todos`).
    func createTodo(
        botID: String, title: String, status: String = "queued", eta: String? = nil,
        parentID: Int? = nil, dependsOn: [Int]? = nil, detail: String? = nil
    ) async throws -> FleetBotTodo {
        try await coreAPI.createTodo(
            botID: botID, title: title, status: status, eta: eta,
            parentID: parentID, dependsOn: dependsOn, detail: detail
        ).todo
    }

    /// Transitions a bot todo (`PATCH /api/bots/{bot_id}/todos/{id}`).
    func updateTodo(
        botID: String, todoID: Int, status: String, detail: String? = nil, eta: String? = nil, force: Bool? = nil
    ) async throws -> FleetBotTodo {
        try await updateTodoWithDependencies(
            botID: botID, todoID: todoID, status: status, detail: detail, eta: eta, force: force
        ).todo
    }

    func updateTodoWithDependencies(
        botID: String, todoID: Int, status: String, detail: String? = nil, eta: String? = nil, force: Bool? = nil
    ) async throws -> BotTodoEnvelope {
        try await coreAPI.updateTodo(
            botID: botID, todoID: todoID, status: status, detail: detail, eta: eta, force: force
        )
    }

    func renameTodo(botID: String, todoID: Int, title: String) async throws -> FleetBotTodo {
        try await coreAPI.renameTodo(botID: botID, todoID: todoID, title: title).todo
    }

    func dismissTodo(botID: String, todoID: Int, force: Bool? = nil) async throws -> BotTodoEnvelope {
        try await coreAPI.dismissTodo(botID: botID, todoID: todoID, force: force)
    }

    func teamHistory(after cursor: Int64, limit: Int = 200, includePerson: Bool = true) async throws -> TeamPage {
        try await snakeCaseCoreAPI.botHistory(after: cursor, limit: limit, includePerson: includePerson, as: TeamPage.self)
    }

    func markBotRead(_ bot: UUID, through: Int) async throws {
        try await snakeCaseCoreAPI.markBotRead(botID: bot.uuidString.lowercased(), through: through)
    }

    /// `projects`: the ids of the projects on other servers the new agent may use (`HerdrProjects.swift`). The bridge
    /// tells the agent about them in its first task itself.
    /// `task` nil starts the agent ahead of time (`"warm": true`): its program starts and waits, and its first task
    /// is the first message sent to it (`deliver`). A bridge that cannot do that refuses the launch.
    func launch(name: String, template: String, task: String?, profileID: Int?, modelID: String? = nil, projects: [Int] = [], workspaceID: UUID? = nil, files: [TaskFile] = [], expectedCore: String? = nil, turnReference: String? = nil) async throws -> Agent {
        var body: [String: Any] = ["name": name, "template": template]
        if let turnReference { body["turn_reference"] = turnReference }
        if expectsToolReview || expectedReviewedRole != nil { body["expected_tool_review"] = true }
        if let role = expectedReviewedRole {
            guard role.core == expectedCore, role.bot == workspaceID?.uuidString.lowercased(), role.template == template else {
                throw Failure.http(409, "The approved review workspace or template changed.")
            }
            body["expected_reviewed_role"] = true
        }
        if expectsDocumentReview { body["expected_document_read_only"] = true }
        if let expectedSessionCapCents { body["expected_session_cap_cents"] = expectedSessionCapCents }
        if let task { body["task"] = task } else { body["warm"] = true }
        if let profileID { body["profile_id"] = profileID }
        if let modelID { body["model_id"] = modelID }
        if !projects.isEmpty { body["projects"] = projects }
        if let workspaceID { body["workspace_id"] = workspaceID.uuidString.lowercased() }
        if expectedReviewedRole != nil || !files.isEmpty { body["expected_core"] = expectedCore }
        let agent: Agent
        if !files.isEmpty {
            agent = try await postFileTask("/api/agents/with-files", body, files: files, sendingTask: task != nil)
        } else {
            agent = try await post("/api/agents", body, sendingTask: task != nil)
        }
        if expectedReviewedRole != nil { try checkLaunchRestrictions(of: agent) }
        return agent
    }

    /// The models a template can start on: its named ones, and what the agent program lists when it can.
    struct RuntimeAccount: Decodable, Equatable, Sendable {
        enum State: String, Decodable, Sendable { case signedIn = "signed_in", signedOut = "signed_out", unreported }
        let state: State
        var billing: String? = nil
        /// The server can sign this program in from the app (`startSignIn`). An older server leaves it out.
        var signIn: Bool? = nil
        /// OpenCode is there, but no model provider is connected in it, so a bot cannot answer on it yet.
        var needsProvider: Bool? = nil
    }

    func runtimeAccount(template: String?) async throws -> RuntimeAccount {
        let path = "/api/runtime-account"
        if let template {
            guard template != ".", template != "..", template.range(of: #"\A[a-z0-9._-]{1,32}\z"#, options: .regularExpression) != nil
            else { throw Failure.invalidURL }
            return try await get(path + "/" + template, timeout: 40)
        }
        return try await get(path, timeout: 40)
    }

    /// A sign-in the server started for an AI program, in a terminal of its own (`ai_sign_in.rs`).
    struct SignInStart: Decodable, Sendable, Equatable, Identifiable {
        let agent: AgentRef
        /// The program's name, as "Codex" or "Claude Code".
        let program: String
        /// The template that signs in, to start the same sign-in again. An older server leaves it out.
        var template: String? = nil
        var id: AgentRef { agent }
    }

    /// Whether the sign-in terminal still runs, and the link and one-time code it shows.
    struct SignInStatus: Decodable, Sendable, Equatable {
        let live: Bool
        var url: String? = nil
        var code: String? = nil
        /// The program opened the page in this Mac's browser and waits for it: there is no code.
        var browser: Bool? = nil
        /// The login ended with an error. An older server does not say how it ended.
        var failed: Bool? = nil
        var exitCode: Int? = nil

        /// The link to open, only when it is a web address.
        var page: URL? {
            guard let link = url.flatMap(URL.init(string:)), link.scheme == "https", link.host != nil else { return nil }
            return link
        }
    }

    /// Starts the program of `template` (nil: the one new bots use) signing in again on the server. `localBrowser`: the
    /// server is this Mac, so a program that can (Codex) may use its browser instead of a one-time code.
    func startSignIn(template: String?, localBrowser: Bool = false) async throws -> SignInStart {
        var path = "/api/runtime-account"
        if let template {
            guard template != ".", template != "..", template.range(of: #"\A[a-z0-9._-]{1,32}\z"#, options: .regularExpression) != nil
            else { throw Failure.invalidURL }
            path += "/" + template
        }
        do {
            return try await post(path + "/sign-in", localBrowser ? ["local_browser": true] : [:], timeout: 40)
        } catch Failure.http(404, let reason) where reason == "The Herdr workspace answered HTTP 404." {
            throw Failure.http(404, "Update the SwarmHub service to sign in here, or sign in directly on the server.")
        }
    }

    func signInStatus(_ agent: AgentRef) async throws -> SignInStatus {
        guard agent.address.range(of: #"\A[A-Za-z0-9._-]{1,64}\z"#, options: .regularExpression) != nil else { throw Failure.invalidURL }
        return try await get("/api/runtime-account/sign-in/\(agent.address)/\(agent.createdMs)")
    }

    func models(for template: Template) async throws -> [Template.Model] {
        var found = template.models ?? []
        if template.discoverModels == true {
            struct Listed: Decodable { let models: [Template.Model] }
            let listed: Listed = try await post("/api/runtime-models/\(template.name)", [:])
            // Keep preset order, but prefer the installed CLI's live labels and effort metadata.
            for model in listed.models {
                if let index = found.firstIndex(where: { $0.id == model.id }) {
                    if let label = model.label, !label.isEmpty {
                        found[index].label = label
                    }
                    if model.supportedEfforts != nil || model.defaultEffort != nil {
                        found[index].supportedEfforts = model.supportedEfforts
                        found[index].defaultEffort = model.defaultEffort
                    }
                } else {
                    found.append(model)
                }
            }
        }
        found = HerdrAgentReading.normalizedModels(found, program: template.modelAgent ?? template.programName)
        HerdrModelNames.remember(found)
        return found
    }

    /// The model a bot without one of its own starts on: the first the server offers for its template. The server's
    /// list decides which that is, because the app itself names no model; nil when the server offers none.
    static func defaultModel(offered: [Template.Model]) -> String? { offered.first?.id }

    /// Closes the agent's session; its saved conversation stays in the workspace.
    func end(_ agent: Agent) async throws { try await end(agent.ref) }

    /// `relaunch`: the session is ended only to start a fresh one (the Restart button). The server then keeps the
    /// bot's open hand-offs and gives them back to the new session, instead of ending them as a Stop does.
    func end(_ agent: AgentRef, relaunch: Bool = false) async throws {
        struct Ended: Decodable {}
        let _: Ended = try await post("/api/agents/\(agent.address)/\(agent.createdMs)/end", relaunch ? ["relaunch": true] : [:])
    }

    func endIfIdle(_ agent: Agent, core: String, workspace: Workspace, unusedOnly: Bool = false, allowBusyHelpers: Bool = false) async throws {
        if workspace.endIfIdle != true {
            // Older bridges only expose the exact-session end route. Recheck the
            // launch, its helpers and any outstanding review before using it.
            let reviews = try await pendingApprovals()
            guard !reviews.contains(where: { $0.agent == agent.name }) else {
                throw Failure.notDelivered("Review the existing session’s approval before switching.")
            }
            let live = try await self.workspace(useCache: false)
            guard live.core == core, let current = liveAgent(named: agent.name, in: live),
                  current.ref == agent.ref, current.isIdleForRollover,
                  !unusedOnly || current.warm == true,
                  allowBusyHelpers || !live.agents.contains(where: { $0.isLive && $0.parent == agent.ref }) else {
                throw Failure.notDelivered("The existing session changed or is busy.")
            }
            try await end(current)
            return
        }
        struct Ended: Decodable {}
        var body: [String: Any] = ["expected_core": core, "unused_only": unusedOnly]
        if allowBusyHelpers { body["allow_busy_helpers"] = true }
        let _: Ended = try await post("/api/agents/\(agent.address)/\(agent.createdMs)/end-if-idle", body)
    }

    /// Types `text` into the agent. True when the bridge kept it instead, for an agent that was started ahead of
    /// time and is not ready yet: it is saved there, typed as soon as the agent is ready, and never typed twice.
    @discardableResult func message(_ text: String, to agent: Agent, expectedCore: String? = nil, turnReference: String? = nil) async throws -> Bool {
        try await sendMessage(text, to: agent, expectedCore: expectedCore, turnReference: turnReference).queued == true
    }

    struct DeliveryTarget: Codable, Sendable, Equatable {
        let core: String
        let agent: AgentRef

        var metadata: String? {
            (try? JSONEncoder().encode(self)).map { String(decoding: $0, as: UTF8.self) }
        }

        static func decode(_ metadata: String?) -> Self? {
            metadata.flatMap { try? JSONDecoder().decode(Self.self, from: Data($0.utf8)) }
        }
    }

    struct IdempotentDeliveryUnconfirmed: LocalizedError {
        let target: DeliveryTarget
        var errorDescription: String? { "The workspace could not confirm delivery. Choose Retry to check or resend this message." }
    }

    struct DeliveryTargetChanged: LocalizedError {
        var errorDescription: String? { "The original session is no longer available for retry. Check the conversation before sending again." }
    }

    enum ReconciledDelivery: Sendable {
        case accepted(Turn)
        case notPresent
        case uncertain(DeliveryTarget?)
    }

    private func inspectClientMessage(in target: DeliveryTarget, messageID: String, taskID: Int? = nil) async throws -> ReconciledDelivery {
        var before: Int?
        var repliesByTask: [Int: Item] = [:]
        while true {
            try Task.checkCancellation()
            let page = try await historyPage(core: target.core, address: target.agent.address,
                                             createdMs: target.agent.createdMs, before: before)
            for reply in page.items.reversed() where reply.kind == "reply" && !reply.isMemoryProposal && !reply.isEmailDraft && !reply.text.isEmpty {
                for id in reply.replyToIds ?? [] { repliesByTask[id] = reply }
                if let id = reply.answerTo?.id ?? reply.replyToId { repliesByTask[id] = reply }
            }
            if let task = page.items.last(where: {
                $0.kind == "task" && ($0.clientMessageId == messageID || (taskID != nil && $0.id == taskID))
            }) {
                let reply = repliesByTask[task.id]
                if task.state == "sent" || task.state == "pending" || task.state == "start_not_observed"
                    || (task.state != "not_sent" && reply != nil) {
                    let turn = Turn(core: target.core, address: target.agent.address, createdMs: target.agent.createdMs,
                                    after: max(0, task.id - 1), launched: false, submittedText: task.text,
                                    personQueued: task.state == "pending" && reply == nil,
                                    allowsConcurrentPersonMessages: true, taskID: task.id, recoveredReply: reply)
                    return .accepted(turn)
                }
                if task.state != "not_sent" {
                    return .uncertain(target)
                }
            }
            guard let next = page.before, before.map({ next < $0 }) ?? true else { break }
            before = next
        }
        return .notPresent
    }

    private func recoveredDelivery(to target: DeliveryTarget, messageID: String, taskID: Int? = nil) async throws -> Turn? {
        if case .accepted(let turn) = try await inspectClientMessage(in: target, messageID: messageID, taskID: taskID) {
            return turn
        }
        return nil
    }

    private static let pathSegmentAllowed = CharacterSet(
        charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_~"
    )

    /// Checks whether a message with `clientMessageID` was already accepted by the workspace
    /// (via durable bot queue receipt or session journal) after a transport timeout or drop.
    func reconcileDelivery(name: String, botID: UUID?, clientMessageID: String,
                           status: @escaping @Sendable (HerdrTurnStatus) -> Void = { _ in }) async throws -> ReconciledDelivery {
        do {
            return try await Self.withDeliveryTransport(status: status) {
                try Task.checkCancellation()
                let current = try await self.workspace(useCache: false)
                guard let core = current.core else { return .uncertain(nil) }
                let live = self.liveAgent(named: name, in: current)
                let target = live.map { DeliveryTarget(core: core, agent: $0.ref) }
                if let botID, current.botMessageQueue == true,
                   !clientMessageID.isEmpty,
                   let encodedID = clientMessageID.addingPercentEncoding(withAllowedCharacters: Self.pathSegmentAllowed) {
                    let lookup = "/api/bots/\(botID.uuidString.lowercased())/messages/by-client/\(encodedID)"
                    do {
                        let receipt: MessageDelivery = try await self.get(lookup)
                        guard let taskID = receipt.taskId else { return .uncertain(nil) }
                        let queueStatus: QueueStatus = try await self.get("/api/bots/\(botID.uuidString.lowercased())/messages/\(taskID)")
                        if !queueStatus.core.isEmpty, !queueStatus.address.isEmpty, queueStatus.createdMs != 0 {
                            let session = DeliveryTarget(core: queueStatus.core, agent: .init(address: queueStatus.address, createdMs: queueStatus.createdMs))
                            if let turn = try await self.recoveredDelivery(to: session, messageID: clientMessageID, taskID: taskID) {
                                return .accepted(turn)
                            }
                        }
                        if queueStatus.state != "not_sent" {
                            return .uncertain(nil)
                        }
                    } catch Failure.http(404, _) {
                        // Not in durable bot queue; inspect the live session journal below.
                    }
                }
                guard let target else { return .uncertain(nil) }
                switch try await self.inspectClientMessage(in: target, messageID: clientMessageID) {
                case .accepted(let turn): return .accepted(turn)
                case .uncertain: return .uncertain(current.supportsMessageIdempotency ? target : nil)
                case .notPresent: return .notPresent
                }
            }
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            try Task.checkCancellation()
            return .uncertain(nil)
        }
    }

    struct CancelResult: Decodable { let cancelled: Bool }
    struct TaskStatus: Decodable, Equatable, Sendable {
        let bot, clientId: String
        let taskId: Int
        let revision, state, text: String
        let final: Bool
        var delivery: String? = nil
        var cancellable: Bool? = nil
        var waking: Bool? = nil
        var deliveredMs: Int64? = nil

        /// True when the server reports this task as delivered (non-cancellable) and still awaiting turn start.
        func isWaking(at now: Date, timeout: TimeInterval = ChatStanding.wakingTimeout) -> Bool {
            guard !final, state == "received" else { return false }
            let active: Bool
            if let waking {
                active = waking
            } else {
                active = delivery == "sent" && cancellable != true
            }
            guard active else { return false }
            if let deliveredMs, deliveredMs > 0 {
                return now.timeIntervalSince1970 * 1000 - Double(deliveredMs) < timeout * 1000
            }
            return true
        }

        /// True while the server keeps the task and the bot's agent does not have it yet.
        var isUndelivered: Bool {
            guard !final else { return false }
            if state == "queued_behind_active_work" { return true }
            guard state == "received", waking != true else { return false }
            return cancellable ?? (delivery != "sent")
        }
    }

    struct QueueStatus: Decodable {
        var taskStatus: TaskStatus? = nil
        let core, address, state: String
        let createdMs: UInt64
        let detail: String?
    }

    struct ChoiceReplyPayload: Equatable, Sendable {
        let card: Int?
        let cardKey: String?
        let quote: String?
    }

    func enqueue(bot: UUID, id: UUID, text: String, files: [TaskFile], template: String?, model: String?,
                 replyTo: (id: Int, core: String)? = nil, choiceReply: ChoiceReplyPayload? = nil,
                 legacyTaskID: Int? = nil, legacyCreatedMs: Int64? = nil, reconcileOnly: Bool = false, queueOnly: Bool = false) async throws -> MessageDelivery {
        let path = "/api/bots/\(bot.uuidString.lowercased())/messages"
        var body: [String: Any] = ["text": text, "client_message_id": id.uuidString]
        if let replyTo { body["reply_to"] = ["id": replyTo.id, "core": replyTo.core] }
        if let choiceReply {
            var payload: [String: Any] = [:]
            if let card = choiceReply.card { payload["card"] = card }
            if let cardKey = choiceReply.cardKey, !cardKey.isEmpty { payload["card_key"] = cardKey }
            if let quote = choiceReply.quote, !quote.isEmpty { payload["quote"] = quote }
            body["choice_reply"] = payload
        }
        if queueOnly { body["queue_only"] = true }
        if reconcileOnly { body["reconcile_only"] = true }
        body["legacy_task_id"] = legacyTaskID
        body["legacy_created_ms"] = legacyCreatedMs
        if let template, !template.isEmpty { body["requested_template"] = template }
        if let model, !model.isEmpty { body["requested_model"] = model }
        if files.isEmpty { return try await post(path, body, sendingTask: true) }
        return try await postFileTask(path + "/with-files", body, files: files, sendingTask: true)
    }

    struct MessageDelivery: Decodable, Sendable {
        let queued: Bool?
        let taskId: Int?
        let priority: String?
        var acceptedAsync: Bool? = nil
    }

    func sendMessage(_ text: String, to agent: Agent, expectedCore: String? = nil, turnReference: String? = nil,
                     queueIfBusy: Bool = false, asyncAccept: Bool = false, clientMessageID: String? = nil) async throws -> MessageDelivery {
        var body: [String: Any] = ["text": text]
        body["expected_core"] = expectedCore
        body["turn_reference"] = turnReference
        body["client_message_id"] = clientMessageID
        if queueIfBusy { body["queue_if_busy"] = true }
        if asyncAccept { body["async_accept"] = true }
        let base = "/api/agents/\(agent.address)/\(agent.createdMs)"
        if clientMessageID != nil {
            do { return try await post(base + "/message", body, sendingTask: true) }
            catch Failure.http(404, "The Herdr workspace answered HTTP 404.") {
                // Older route tables use the plural spelling. A route miss occurred before delivery.
            }
        }
        return try await post(base + "/messages", body, sendingTask: true)
    }

    func interrupt(_ agent: Agent) async throws -> StopOutcome {
        struct Outcome: Decodable { let outcome: String? }
        let result: Outcome = try await post("/api/agents/\(agent.address)/\(agent.createdMs)/interrupt", [:])
        switch result.outcome {
        case "stopped", "exited": return .requested
        case "still_working": return .stillWorking
        default: return .unconfirmed
        }
    }

    // MARK: A turn

    /// The live agent for this bot: the same name, or the same id suffix after a rename. Never a helper, whose
    /// terminal is named by the agent that started it.
    func liveAgent(named name: String, in workspace: Workspace) -> Agent? {
        let live = workspace.agents.filter { $0.isLive && $0.parent == nil }
        return live.first { $0.name == name } ?? live.first { Self.suffix(of: $0.name) == Self.suffix(of: name) }
    }

    /// The Stop hook can save the last reply before Core releases the terminal. A bot ask or routine
    /// can also own it. Only poll the original session, before reading the history cursor or posting.
    func workspaceForDelivery(name: String, allowingPersonQueue: Bool = false, status: @Sendable (HerdrTurnStatus) -> Void) async throws -> Workspace {
        let initial: Workspace
        if let cached = await readCache?.freshWorkspace(), cached.core != nil, cached.supportsPersonQueue,
           let live = liveAgent(named: name, in: cached), live.status?.state != "blocked",
           allowingPersonQueue || live.status?.state != "working" {
            initial = cached
        } else {
            initial = try await workspace(useCache: false)
        }
        guard let agent = liveAgent(named: name, in: initial) else { return initial }
        if agent.status?.state == "blocked" { throw agent.promptFailure(program: initial.program(of: agent)) }
        guard agent.status?.state == "working", !(allowingPersonQueue && initial.supportsPersonQueue) else { return initial }
        return try await waitForIdle(agent, name: name, core: initial.core, status: status).workspace
    }

    private func waitForIdle(_ agent: Agent, name: String, core: String?, status: @Sendable (HerdrTurnStatus) -> Void) async throws -> (workspace: Workspace, agent: Agent) {
        status(.waitingForIdle)
        if Self.queueWhenBusy, let core { throw BusySession(core: core, ref: agent.ref) }
        while true {
            try await Task.sleep(for: agentCheckInterval)
            let current = try await workspace(useCache: false)
            guard core == current.core, let live = liveAgent(named: name, in: current), live.ref == agent.ref else {
                throw Failure.notDelivered("The workspace session changed while the message was waiting.")
            }
            switch live.status?.state {
            case "working": continue
            case "idle", "done": return (current, live)
            case "blocked": throw live.promptFailure(program: current.program(of: live))
            default: throw Failure.notDelivered("The workspace could not confirm the session was ready.")
            }
        }
    }

    /// What became of a start ahead of time.
    enum Warmed: Sendable, Equatable {
        /// The bot's agent was running already (it may still be starting): nothing was started. `program` is the
        /// server's name for its agent program.
        case running(Agent, program: String?)
        case started(Agent, program: String?)
        /// The server refused to start this agent program ahead of time: it is an older one that wants a first task,
        /// or the program must be given its first task as it starts.
        case unavailable
    }

    /// Starts this bot's agent ahead of time when none is running, exactly as its first message would (the same name,
    /// template, model and projects), but with no task: the first message then finds it running (`deliver`).
    /// Never a second agent: a running one is returned as it is.
    func checkLaunchRestrictions(of agent: Agent) throws {
        if let role = expectedReviewedRole, agent.reviewedRole != role {
            throw Failure.http(409, "This session is not the bot’s approved reviewed launch.")
        }
        if (expectsToolReview || expectedReviewedRole != nil) && agent.launchToolReview != true {
            throw Failure.http(409, "This session has no confirmed per-tool approval.")
        }
        if expectsDocumentReview && agent.documentReadOnly != true {
            throw Failure.http(409, "This session does not have read-only document access.")
        }
        if let expectedSessionCapCents, agent.sessionCapCents != expectedSessionCapCents {
            throw Failure.http(409, "This session has a different spending limit. Check the bot’s workspace before sending.")
        }
    }

    func warm(name: String, template: String?, model: String? = nil, projects: [HerdrBotProject] = [], workspaceID: UUID? = nil) async throws -> Warmed {
        let current = try await workspace(useCache: false)
        guard current.core != nil else { throw Failure.http(503, "Herdr Core is not running on the server. Start it there, then try again.") }
        if let agent = liveAgent(named: name, in: current) {
            try checkLaunchRestrictions(of: agent)
            return .running(agent, program: current.program(of: agent))
        }
        do {
            let agent = try await start(name: name, template: template, model: model, task: nil, projects: projects, workspaceID: workspaceID, in: current)
            return .started(agent, program: current.program(of: agent))
        }
        // A bridge from before this route knew `warm` refuses the body itself (422), as a newer one refuses a
        // template that cannot start without its task.
        catch Failure.http(let code, _) where code == 400 || code == 422 { return .unavailable }
    }

    /// Ends this bot's agent when it was started ahead of time and nothing has been sent to it yet, so that another
    /// can start as the bot is set up now (another agent program or model). An agent that has had a task keeps
    /// running: it holds a conversation. Returns whether one was ended.
    func endUnused(name: String) async throws -> Bool {
        let current = try await workspace(useCache: false)
        guard let core = current.core, let agent = liveAgent(named: name, in: current), agent.warm == true else { return false }
        guard try await history(core: core, address: agent.address, createdMs: agent.createdMs).allSatisfy({ $0.kind != "task" }) else { return false }
        try await endIfIdle(agent, core: core, workspace: current, unusedOnly: true)
        return true
    }

    /// A first message must fit alongside the bot’s instructions and the app’s notes. Validate the byte budget
    /// before sending so the complete message reaches the agent.
    static let messageBytes = 8_000, instructionsBytes = 7_000, notesBytes = 8_000, taskBytes = 16_000

    struct TaskFile: Sendable {
        static let maxBytes = 8 * 1024 * 1024
        let name: String
        let mime: String
        let data: Data

        var isWorkflow = false

        var uploadName: String {
            let cleaned = String(name.unicodeScalars.map { scalar in
                (scalar.isASCII && (CharacterSet.alphanumerics.contains(scalar) || " ._-".unicodeScalars.contains(scalar))) ? Character(String(scalar)) : "_"
            }.prefix(170)).trimmingCharacters(in: .whitespacesAndNewlines)
            return cleaned.isEmpty || cleaned == "." || cleaned == ".." ? "attachment" : cleaned
        }

        static func validate(_ files: [Self]) throws {
            let uploads = files.filter { !$0.isWorkflow }
            let workflows = files.filter(\.isWorkflow)
            guard workflows.count <= 1, workflows.allSatisfy({ $0.data.count <= 2 * 1024 * 1024 }) else {
                throw BackendError.unavailable("Group instructions must fit in one 2 MB text file.")
            }
            guard uploads.count <= 4, uploads.reduce(0, { $0 + $1.data.count }) <= maxBytes else {
                throw BackendError.unavailable("Attach up to four files totaling 8 MB per message.")
            }
        }
    }

    static func validateMessage(_ text: String, limit: Int = messageBytes) throws {
        if plain(text, bytes: Int.max).utf8.count > limit {
            throw BackendError.unavailable("This message exceeds the server’s \(limit)-byte limit. Shorten the message or send it as a text file.")
        }
    }

    func message(_ text: String, files: [TaskFile], to agent: Agent, core: String, turnReference: String? = nil) async throws -> Bool {
        try await sendMessage(text, files: files, to: agent, core: core, turnReference: turnReference).queued == true
    }

    func sendMessage(_ text: String, files: [TaskFile], to agent: Agent, core: String, turnReference: String? = nil,
                     queueIfBusy: Bool = false, asyncAccept: Bool = false, clientMessageID: String? = nil) async throws -> MessageDelivery {
        guard !files.isEmpty else {
            return try await sendMessage(text, to: agent, expectedCore: core, turnReference: turnReference,
                                         queueIfBusy: queueIfBusy, asyncAccept: asyncAccept, clientMessageID: clientMessageID)
        }
        let base = "/api/agents/\(agent.address)/\(agent.createdMs)"
        var body: [String: Any] = ["text": text, "expected_core": core]
        body["turn_reference"] = turnReference
        body["client_message_id"] = clientMessageID
        if queueIfBusy { body["queue_if_busy"] = true }
        if asyncAccept { body["async_accept"] = true }
        if clientMessageID != nil {
            do { return try await postFileTask(base + "/message/with-files", body, files: files, sendingTask: true) }
            catch Failure.http(404, "The Herdr workspace answered HTTP 404.") {}
        }
        return try await postFileTask(base + "/messages/with-files", body, files: files, sendingTask: true)
    }

    @TaskLocal private static var verifyingMessageReceipt = false

    /// The bridge deduplicates this exact submission and returns its original task ID.
    func sendPreparedMessage(_ text: String, files: [TaskFile], to agent: Agent, core: String, turnReference: String? = nil,
                             queueIfBusy: Bool, asyncAccept: Bool = false, clientMessageID: String?, retryingDelivery: Bool = false) async throws -> MessageDelivery {
        let retryDelays: [Duration] = [.seconds(1), .milliseconds(2500)]
        let target = DeliveryTarget(core: core, agent: agent.ref)
        for attempt in 0...retryDelays.count {
            do {
                let verifying = clientMessageID != nil && (retryingDelivery || attempt > 0)
                let result = try await Self.$verifyingMessageReceipt.withValue(verifying) {
                    try await sendMessage(text, files: files, to: agent, core: core, turnReference: turnReference,
                                          queueIfBusy: queueIfBusy, asyncAccept: asyncAccept, clientMessageID: clientMessageID)
                }
                if clientMessageID != nil, result.taskId == nil { throw IdempotentDeliveryUnconfirmed(target: target) }
                return result
            } catch {
                try Task.checkCancellation()
                guard clientMessageID != nil else { throw error }
                let ambiguous = Self.isAmbiguousDelivery(error)
                // A server-reported uncertain write must not enter transport recovery.
                if ambiguous, (error as? Failure) != .unconfirmedDelivery, attempt < retryDelays.count {
                    try await Task.sleep(for: retryDelays[attempt])
                    continue
                }
                // On an initial send, a refusal of a later POST cannot settle an earlier lost receipt.
                // An explicit retry already retains that uncertainty in the chat and can show the refusal.
                if ambiguous || (attempt > 0 && !retryingDelivery) {
                    throw IdempotentDeliveryUnconfirmed(target: target)
                }
                throw error
            }
        }
        throw IdempotentDeliveryUnconfirmed(target: target)
    }

    /// The message's own ID for the steer sent in this task. Set only for a server with `steerQueueFallback`.
    @TaskLocal static var steerClientID: UUID?

    func steer(_ turn: Turn, text: String, files: [TaskFile]) async throws {
        guard let reference = turn.steerReference else { throw BackendError.unavailable("This session cannot receive a live follow-up.") }
        struct Receipt: Decodable {
            let delivered: Bool
            let queued: Bool?
            let task_id: Int64?
        }
        let value = text.isEmpty && !files.isEmpty ? "Read the attached files." : text
        try Self.validateMessage(value)
        try TaskFile.validate(files)
        var body = ["text": Self.plain(value, bytes: Int.max), "expected_core": turn.core, "reference": reference]
        body["client_message_id"] = Self.steerClientID?.uuidString
        let path = "/api/agents/\(turn.address)/\(turn.createdMs)/steer"
        do {
            let receipt: Receipt
            if files.isEmpty { receipt = try await post(path, body) }
            else { receipt = try await postFileTask(path + "/with-files", body, files: files) }
            guard receipt.delivered || receipt.queued == true else { throw Failure.unconfirmedDelivery }
        } catch Failure.http(let code, _) where code >= 500 { throw Failure.unconfirmedDelivery }
    }

    /// Adds `text` to the turn `agent` is working on now, whoever started it: a check-in, a mission cycle, another bot.
    /// Throws when that turn ended or cannot take it; the caller then keeps the message queued.
    /// `files` go the way a normal turn's do: the server stages them in the agent's terminal and lists their paths
    /// after the text. Only for a server whose Core stages files (`Workspace.attachments`).
    @discardableResult
    func steerCurrentTurn(of agent: Agent, core: String, text: String, files: [TaskFile] = [], clientID: UUID? = nil) async throws -> Int? {
        struct Receipt: Decodable { var delivered: Bool? = nil; var queued: Bool? = nil; var taskId: Int? = nil }
        let value = text.isEmpty && !files.isEmpty ? "Read the attached files." : text
        try Self.validateMessage(value)
        try TaskFile.validate(files)
        var body: [String: Any] = ["text": Self.plain(value, bytes: Int.max), "expected_core": core, "reference": "current"]
        if let clientID {
            body["client_message_id"] = clientID.uuidString
            body["expected_human_task"] = agent.activeHumanTask
        }
        let path = "/api/agents/\(agent.address)/\(agent.createdMs)/steer"
        do {
            let receipt: Receipt = files.isEmpty ? try await post(path, body) : try await postFileTask(path + "/with-files", body, files: files)
            guard receipt.delivered == true || (receipt.queued == true && receipt.taskId != nil) else { throw Failure.unconfirmedDelivery }
            return receipt.taskId
        } catch Failure.http(let code, _) where code >= 500 { throw Failure.unconfirmedDelivery }
    }

    private func postFileTask<T: Decodable>(_ path: String, _ payload: [String: Any], files: [TaskFile], sendingTask: Bool = false) async throws -> T {
        let boundary = UUID().uuidString
        var body = Data("--\(boundary)\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\n".utf8)
        body.append(try JSONSerialization.data(withJSONObject: payload))
        for file in files {
            let mime = file.mime.range(of: #"^[A-Za-z0-9.+-]+/[A-Za-z0-9.+-]+$"#, options: .regularExpression) != nil
                ? file.mime : "application/octet-stream"
            body.append(Data("\r\n--\(boundary)\r\nContent-Disposition: form-data; name=\"\(file.isWorkflow ? "workflow" : "file")\"; filename=\"\(file.uploadName)\"\r\nContent-Type: \(mime)\r\n\r\n".utf8))
            body.append(file.data)
        }
        body.append(Data("\r\n--\(boundary)--\r\n".utf8))
        var upload = try request(path, method: "POST", body: body)
        upload.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        return try await send(upload, sendingTask: sendingTask)
    }

    /// Plain text as the bridge accepts it: no control characters except new lines and tabs, cut to `bytes` of UTF-8
    /// on a character boundary.
    static func plain(_ text: String, bytes: Int) -> String {
        var clean = String(String.UnicodeScalarView(text.replacingOccurrences(of: "\r\n", with: "\n").unicodeScalars.filter {
            $0 == "\n" || $0 == "\t" || $0.properties.generalCategory != .control
        }))
        while clean.utf8.count > max(0, bytes) { clean.removeLast() }
        return clean
    }

    /// The first task of a new agent: the bot's standing instructions (with the app's notes after them), then the
    /// message. A running agent already has them.
    private static let firstTaskPrefixHead = "Standing instructions for this whole conversation:\n"
    private static let firstTaskPrefixTail = "\n\nMy first message:\n"

    private static func firstTaskPrefix(_ instructions: String?) -> String {
        let maxRules = max(0, taskBytes - firstTaskPrefixHead.utf8.count - firstTaskPrefixTail.utf8.count)
        let rules = plain(instructions ?? "", bytes: maxRules).trimmingCharacters(in: .whitespacesAndNewlines)
        return rules.isEmpty ? "" : "\(firstTaskPrefixHead)\(rules)\(firstTaskPrefixTail)"
    }

    static func firstMessageBudget(instructions: String?, hasFiles: Bool) -> Int {
        min(messageBytes, max(0, (hasFiles ? 12 * 1024 : taskBytes) - firstTaskPrefix(instructions).utf8.count))
    }

    /// The bytes left in a first task for one more note after `instructions`, beside a message of `message` bytes and
    /// the reference a turn may add in front of it (`submitDelivery`).
    static func firstTaskRoom(after instructions: String, message: Int, hasFiles: Bool) -> Int {
        (hasFiles ? 12 * 1024 : taskBytes) - firstTaskPrefix(instructions + ".").utf8.count - message - 64
    }

    static func firstTask(_ text: String, instructions: String?) -> String {
        firstTaskPrefix(instructions) + text
    }

    /// Types `text` into this bot's running agent, or starts one from `template` (on `model`, when the template takes
    /// one) with `instructions` and `text` as its first task.
    /// A bot that ran before keeps its saved profile, so its earlier sessions stay together in the workspace.
    /// `reminder` goes in front of a message to a running agent only: a new agent reads the same words in its instructions.
    /// `once` are notes a running agent must have read once (`marker` is a phrase only that note contains): each goes in
    /// front of the message while none of the agent's saved tasks carries its marker, so an agent that started before
    /// the note applied to its bot still learns it, and one that has read it is not told again.
    /// `changing` are notes that change (`lead` is how every version starts): one goes in front of the message while
    /// the newest saved task that has its lead does not carry this version, so the agent is told each change once.
    /// `projects`: what the bot may use on other servers. A new agent is launched with their ids. A running agent is
    /// given the list first when it changed since the agent last got it (`resync`, and `synced` hears that it went
    /// through), and is told the list as it is now in front of the message, once per change (`notes`' `revised`); a
    /// list that could not be set is not announced.
    /// An agent that was started ahead of time (`warm`) and is still starting gets the message all the same: the bridge
    /// keeps it and types it once the agent is ready (`Turn.queued`). `status` reports the transport stage and any
    /// confirmed launch or warm-start wait.
    func deliver(_ text: String, name: String, template: String?, model: String? = nil, instructions: String? = nil, reminder: String? = nil,
                 once: [(marker: String, note: String)] = [], changing: [(lead: String, note: String)] = [],
                 projects: [HerdrBotProject] = [], files: [TaskFile] = [], workspaceID: UUID? = nil, resync: Bool = false, synced: @Sendable () -> Void = {},
                 clientMessageID: String? = nil, retryTarget: DeliveryTarget? = nil,
                 willSubmit: @Sendable () -> Void = {}, status: @escaping @Sendable (HerdrTurnStatus) -> Void = { _ in }) async throws -> Turn {
        do {
            return try await Self.withDeliveryTransport(status: status) {
                try await submitDelivery(text, name: name, template: template, model: model, instructions: instructions,
                                         reminder: reminder, once: once, changing: changing, projects: projects, files: files,
                                         workspaceID: workspaceID, resync: resync, synced: synced, clientMessageID: clientMessageID,
                                         retryTarget: retryTarget, willSubmit: willSubmit, status: status)
            }
        } catch {
            try Task.checkCancellation()
            if let retryTarget, !(error is DeliveryTargetChanged), Self.isAmbiguousDelivery(error) {
                throw IdempotentDeliveryUnconfirmed(target: retryTarget)
            }
            throw error
        }
    }

    private static func isAmbiguousDelivery(_ error: Error) -> Bool {
        if case Failure.http(let code, _) = error, (400..<500).contains(code) { return false }
        return TurnOutcome.classify(error: error).ambiguous
    }

    private func submitDelivery(_ text: String, name: String, template: String?, model: String?, instructions: String?, reminder: String?,
                                once: [(marker: String, note: String)], changing: [(lead: String, note: String)],
                                projects: [HerdrBotProject], files: [TaskFile], workspaceID: UUID?, resync: Bool, synced: @Sendable () -> Void,
                                clientMessageID: String?, retryTarget: DeliveryTarget?, willSubmit: @Sendable () -> Void, status: @Sendable (HerdrTurnStatus) -> Void) async throws -> Turn {
        try Self.validateMessage(text)
        try TaskFile.validate(files)
        var text = Self.plain(text, bytes: Int.max)
        // `.sending` is reported right before the message is posted: `HerdrBackend` reads it as "Stop may now stop a run".
        if sendTransportStatus == .connecting { status(.connecting) }
        let current: Workspace
        if let retryTarget {
            current = try await workspace(useCache: false)
            guard clientMessageID != nil, current.supportsMessageIdempotency, current.core == retryTarget.core,
                  liveAgent(named: name, in: current)?.ref == retryTarget.agent else {
                if current.core == retryTarget.core, let clientMessageID,
                   let recovered = try? await recoveredDelivery(to: retryTarget, messageID: clientMessageID) {
                    return recovered
                }
                try Task.checkCancellation()
                throw DeliveryTargetChanged()
            }
        } else {
            current = try await workspaceForDelivery(name: name, allowingPersonQueue: Self.allowsPersonQueue, status: status)
        }
        let messageID = current.supportsMessageIdempotency ? clientMessageID : nil
        var files = files
        if current.groupWorkflowFile != true, let index = files.firstIndex(where: \.isWorkflow) {
            files[index].isWorkflow = false
            guard (try? TaskFile.validate(files)) != nil else {
                throw BackendError.unavailable("Update this workspace to send long group instructions with all your attachments.")
            }
        }
        if !files.isEmpty, current.attachments != true {
            throw BackendError.unavailable("This server cannot receive attachments. Update its workspace and Herdr Core, then try again.")
        }
        guard let core = current.core else { throw Failure.http(503, "Herdr Core is not running on the server. Start it there, then try again.") }
        var active = liveAgent(named: name, in: current)
        let runtimeTemplate: Template?
        if let active { runtimeTemplate = current.templates.first { $0.name == active.template } }
        else { runtimeTemplate = current.launchTemplate(named: template) }
        var steerReference: String?
        var wireReference: String?
        var reservedBytes = 0
        let harness = runtimeTemplate?.runtime?.harness?.lowercased()
        if harness == "codex", current.codexTurnSteer == true {
            let reference = messageID ?? UUID().uuidString
            let marked = "[SwarmHub turn \(reference)]\n" + text
            // Keep the normal turn usable when it occupies the full first-message budget.
            let steerBudget = (active == nil || active?.warm == true)
                ? min(Self.messageBytes, Self.firstMessageBudget(instructions: instructions, hasFiles: !files.isEmpty))
                : Self.messageBytes
            if marked.utf8.count <= steerBudget {
                steerReference = reference
                if (current.bridge?.api ?? 0) >= 3 {
                    wireReference = reference
                    reservedBytes = marked.utf8.count - text.utf8.count
                } else {
                    text = marked
                }
            }
        } else if current.terminalTurnSteer == true,
                  let harness,
                  ["claude code", "claude", "antigravity cli", "antigravity", "gemini cli", "gemini"].contains(harness) {
            steerReference = messageID ?? UUID().uuidString
        }
        if active == nil, !files.isEmpty, current.launchAttachments != true {
            try Self.validateMessage(text, limit: Self.firstMessageBudget(instructions: instructions, hasFiles: true))
            let started = try await start(name: name, template: template, model: model, task: nil, projects: projects, workspaceID: workspaceID, in: current)
            if started.status?.state == "working" {
                active = try await waitForIdle(started, name: name, core: core, status: status).agent
            } else {
                active = started
            }
        }
        if let agent = active {
            try checkLaunchRestrictions(of: agent)
            if retryTarget == nil, agent.status?.state == "blocked" { throw agent.promptFailure(program: current.program(of: agent)) }
            let historySession = HerdrDeliveryHistory.Session(core: core, agent: agent.ref)
            let cache = readCache?.deliveryHistory ?? deliveryHistory
            async let livePreview = try? preview(core: core, address: agent.address, createdMs: agent.createdMs)
            let saved = try await cache.read(historySession) { before in
                try await self.historyPage(core: core, address: agent.address, createdMs: agent.createdMs, before: before)
            }
            let afterTool = await livePreview?.tools.map(\.seq).max() ?? 0
            var applied = true
            if resync {
                do { try await setAgentProjects(projects, for: agent); synced() } catch { applied = false }
            }
            let tasks = saved.tasks.filter(\.reachedAgent).map(\.text)
            let notes = Self.notes(reminder: reminder, once: once, tasks: tasks, changing: changing,
                                   revised: applied ? [(HerdrProjectNote.lead, HerdrProjectNote.note(projects), projects.isEmpty)] : [])
            // An agent that was started ahead of time and has read nothing yet (the bridge says `warm` until a task
            // has reached it): this message is its first task, and the bridge adds nothing of the app's to it, so it
            // carries what a first task carries (the bot's instructions and the notes, which `instructions` holds),
            // whole. Any later message finds that task saved, also while the bridge still keeps it, and carries none
            // of it again; a task that was never typed does not count (`Item.reachedAgent`), so the next one
            // carries it all again.
            let firstMessage = (agent.warm == true || liveAgent(named: name, in: current) == nil) && tasks.isEmpty
            let body: String
            if firstMessage, !Self.firstTaskPrefix(instructions).isEmpty {
                try Self.validateMessage(text, limit: Self.firstMessageBudget(instructions: instructions, hasFiles: !files.isEmpty))
                body = Self.firstTask(text, instructions: instructions)
            } else {
                let budget = (files.isEmpty ? Self.taskBytes : 12 * 1024) - text.utf8.count - reservedBytes - 2
                let prefix = Self.plain(notes.joined(separator: "\n\n"), bytes: min(Self.instructionsBytes, budget))
                body = prefix.isEmpty ? text : prefix + "\n\n" + text
            }
            if !files.isEmpty { try Self.validateMessage(body, limit: 12 * 1024) }
            try Task.checkCancellation()
            status(.sending)
            willSubmit()
            let priority = Self.allowsPersonQueue && current.supportsPersonQueue
            let asyncAccept = Self.allowsPersonQueue && current.supportsAsyncMessageIngest
            let sent: MessageDelivery
            do {
                sent = try await sendPreparedMessage(body, files: files, to: agent, core: core, turnReference: wireReference,
                                                     queueIfBusy: priority, asyncAccept: asyncAccept, clientMessageID: messageID,
                                                     retryingDelivery: retryTarget != nil)
            } catch {
                await cache.invalidate(historySession)
                if retryTarget != nil, agent.status?.state == "blocked",
                   case Failure.notDelivered = error {
                    throw agent.promptFailure(program: current.program(of: agent))
                }
                // A lost POST response has no task ID to reconcile. The bridge cannot deduplicate a second POST.
                if messageID == nil, (priority || asyncAccept) && TurnOutcome.classify(error: error).ambiguous { throw Failure.personQueueUnconfirmed }
                throw error
            }
            let personQueued = sent.queued == true && sent.priority == "person"
            if personQueued, sent.taskId == nil { throw Failure.personQueueUnconfirmed }
            if agent.isStarting { status(.starting(program: current.program(of: agent))) }
            let after = messageID.flatMap { _ in sent.taskId }.map { min(saved.after, max(0, $0 - 1)) } ?? saved.after
            return Turn(core: core, address: agent.address, createdMs: agent.createdMs, after: after, launched: false,
                        steerReference: personQueued ? nil : steerReference, codexReference: harness == "codex" ? steerReference : nil, submittedText: body,
                        priorSpendRefusals: agent.spendRefusals ?? 0, afterTool: afterTool, program: current.program(of: agent),
                        queued: sent.queued == true, personQueued: personQueued,
                        allowsConcurrentPersonMessages: priority || messageID != nil, taskID: sent.taskId)
        }
        try Self.validateMessage(text, limit: Self.firstMessageBudget(instructions: instructions, hasFiles: !files.isEmpty))
        let first = Self.firstTask(text, instructions: instructions)
        let agent = try await start(name: name, template: template, model: model, task: first, projects: projects,
                                    workspaceID: workspaceID, files: files, turnReference: wireReference, in: current) {
            status(.sending)
            willSubmit()
        }
        if resync { synced() }
        if agent.openCodeFirstTask == "uncertain" { throw Failure.unconfirmedDelivery }
        if agent.openCodeFirstTask == "not_sent" { throw Failure.notDelivered("OpenCode did not accept the first task.") }
        if agent.firstMessage?.sent == false { throw agent.promptFailure(program: current.program(of: agent)) }
        status(.starting(program: current.program(of: agent) ?? Self.program(template: template, in: current)))
        return Turn(core: core, address: agent.address, createdMs: agent.createdMs, after: 0, launched: true, steerReference: steerReference,
                    codexReference: harness == "codex" ? steerReference : nil, submittedText: first, program: current.program(of: agent),
                    allowsConcurrentPersonMessages: Self.allowsPersonQueue && current.supportsPersonQueue, taskID: agent.taskId)
    }

    /// Starts this bot's agent from `template` (nil: the first the server can start), on `model` when the template
    /// takes one, with `task` as its first task, or with none (ahead of time, `launch`).
    /// A bot that ran before keeps its saved profile, so its earlier sessions stay together in the workspace.
    func start(name: String, template: String?, model: String?, task: String?, projects: [HerdrBotProject], workspaceID: UUID? = nil, files: [TaskFile] = [], turnReference: String? = nil, in current: Workspace, willSubmit: () -> Void = {}) async throws -> Agent {
        guard let chosen = current.launchTemplate(named: template) else { throw HerdrRetiredProgram.missing(template, else: Failure.noTemplate) }
        if let role = expectedReviewedRole,
           current.reviewedRolesV1 != true || current.core != role.core || chosen.name != role.template
               || chosen.toolReviewProgram != role.program || chosen.toolReviewCommandSha256 != role.commandSha256 {
            throw Failure.http(409, "The approved review workspace or template changed.")
        }
        if expectsToolReview && (chosen.supportsToolReview != true || current.botWorkspaces != true || workspaceID == nil) {
            throw Failure.http(409, "This workspace cannot confirm per-tool approval for the selected runtime.")
        }
        if expectsDocumentReview && (chosen.supportsDocumentReview != true || current.botWorkspaces != true || workspaceID == nil) {
            throw Failure.http(409, "Choose an OpenCode workspace that supports read-only document review.")
        }
        if expectedSessionCapCents != nil && (chosen.supportsSessionCap != true || current.botWorkspaces != true || workspaceID == nil) {
            throw Failure.http(409, "Choose an OpenCode workspace that supports this bot’s spending limit.")
        }
        let known = try await profiles().first { $0.runtimeName == name || (expectedReviewedRole == nil && Self.suffix(of: $0.runtimeName) == Self.suffix(of: name)) }
        // A bot with no model of its own starts on the first one the server offers for the template (`defaultModel`):
        // the model the app shows for it. Only a template with no list leaves the choice to the agent program.
        var modelID = chosen.takesModel ? model.flatMap { $0.isEmpty ? nil : $0 } : nil
        if chosen.takesModel, modelID == nil || modelID == HerdrModelChoice.recommended {
            let offered = (try? await models(for: chosen)) ?? chosen.models ?? []
            modelID = modelID == HerdrModelChoice.recommended
                ? HerdrModelChoice.suggested(program: chosen.modelAgent ?? chosen.programName, offered: offered)?.id
                : Self.defaultModel(offered: offered)
        }
        let projectIDs = try await validateProjectAssignments(projects, agentName: name)
        try Task.checkCancellation()
        willSubmit()
        return try await launch(name: known?.runtimeName ?? name, template: chosen.name, task: task, profileID: known?.id, modelID: modelID, projects: projectIDs, workspaceID: current.botWorkspaces == true ? workspaceID : nil, files: files, expectedCore: current.core, turnReference: turnReference)
    }

    /// The server's name for the agent program a bot's next agent starts ("Codex"); nil when the server names none.
    static func program(template: String?, in workspace: Workspace) -> String? {
        workspace.launchTemplate(named: template)?.programName
    }

    /// What goes in front of a message to a running agent: `reminder` always, each of `once` only while no saved task
    /// has its marker, and each of `changing` while the newest saved task with its lead is not this version of it
    /// (the names of the other bots, which change). A note is never there twice.
    /// `revised` is a `changing` note about something the agent may never have had (its projects on other servers):
    /// with `onlyAfter` it goes out only when an earlier task has its lead, so an agent that never had any is not
    /// told that it has none.
    static func notes(reminder: String?, once: [(marker: String, note: String)], tasks: [String], changing: [(lead: String, note: String)] = [],
                      revised: [(lead: String, note: String, onlyAfter: Bool)] = []) -> [String] {
        var notes = reminder.map { [$0] } ?? []
        for item in once where !item.note.isEmpty && !notes.contains(item.note) && !tasks.contains(where: { $0.contains(item.marker) }) { notes.append(item.note) }
        for item in changing where !item.note.isEmpty && tasks.last(where: { $0.contains(item.lead) })?.contains(item.note) != true { notes.append(item.note) }
        for item in revised where !item.note.isEmpty {
            let last = tasks.last { $0.contains(item.lead) }
            if last?.contains(item.note) != true, !(item.onlyAfter && last == nil) { notes.append(item.note) }
        }
        return notes
    }

    /// Waits for the reply the agent's hook saves after `turn`. Meanwhile `status` hears what the turn is waiting for,
    /// as the agent reports it (`HerdrTurnStatus`),
    /// `tool` hears each tool call when it is first seen (`true`) and again when it has ended, `partial` hears the
    /// reply so far (Claude Code, Codex and OpenCode all publish one), and `live` hears the agent's helpers and
    /// whether the turn is on the event stream.
    /// The turn is followed on the bridge's event stream. A bridge without one, a bridge with all its streams taken,
    /// or a connection that keeps breaking leaves the turn to the polling routes, with everything seen so far kept,
    /// so no step is reported twice and no turn is lost (`HerdrTurnFollower` decides the same way for both).
    /// An agent that goes quiet without saving a reply (its hook was not trusted, or it stopped at a prompt) ends the
    /// wait; `quietLimit` outlasts the bridge's 30 s limit on that hook, which a busy disk on the server can use up.
    func reply(to turn: Turn, quietLimit: Duration = .seconds(45), status: @Sendable (HerdrTurnStatus) -> Void = { _ in },
               tool: @Sendable (ToolCall, _ isNew: Bool) -> Void = { _, _ in }, partial: @Sendable (String) -> Void = { _ in },
               live: @Sendable (LiveNote) -> Void = { _ in }) async throws -> String {
        try await replyWithActivity(to: turn, quietLimit: quietLimit, status: status, tool: tool, partial: partial, live: live).text
    }

    func replyWithActivity(to turn: Turn, quietLimit: Duration = .seconds(45), status: @Sendable (HerdrTurnStatus) -> Void,
                           tool: @Sendable (ToolCall, Bool) -> Void, partial: @Sendable (String) -> Void,
                           live: @Sendable (LiveNote) -> Void, published: @Sendable (HerdrPublishedResult) -> Void = { _ in },
                           steps onSteps: @Sendable ([HerdrTodoStep]) -> Void = { _ in }) async throws -> (text: String, tools: Int, ids: [Int], model: (String, RunSummary.ModelSource)?, replyToId: Int?, replyToExcerpt: String?, isClaudeError: Bool) {
        if let reply = turn.recoveredReply {
            return (reply.text, 0, [reply.id], reply.codexModel.map { ($0, reply.codexRerouted == true ? .rerouted : .configured) },
                    turn.taskID, reply.replyToExcerpt, reply.isClaudeError)
        }
        if turn.personQueued {
            let reply = try await followPersonMessage(turn, quietLimit: quietLimit, status: status)
            return (reply.text, 0, [reply.id], reply.codexModel.map { ($0, reply.codexRerouted == true ? .rerouted : .configured) },
                    turn.taskID, reply.replyToExcerpt, reply.isClaudeError)
        }
        var follower = HerdrTurnFollower(after: turn.after, afterTool: turn.afterTool, quietLimit: quietLimit,
                                        program: turn.program, starting: turn.starting, submittedText: turn.submittedText)
        follower.session = HerdrEmailDraft.Session(core: turn.core, address: turn.address, createdMs: turn.createdMs)
        follower.codexReference = turn.codexReference
        follower.priorSpendRefusals = turn.priorSpendRefusals
        if turn.allowsConcurrentPersonMessages { follower.submittedTaskID = turn.taskID }
        func emit(_ steps: [HerdrTurnFollower.Step]) {
            for step in steps {
                switch step {
                case .status(let now): status(now)
                case .tool(let call, let isNew): tool(call, isNew)
                case .checklist(let items): onSteps(items)
                case .partial(let text): partial(text)
                case .published(let result): published(result)
                }
            }
        }
        defer { live(.following(false)) }
        if following == .stream, let reply = try await streamedReply(to: turn, follower: &follower, emit: emit, live: live) {
            return (reply, follower.toolCount, follower.replyIDs, follower.replyModel, turn.taskID, nil, follower.endedInClaudeError)
        }
        live(.following(false))
        var seenByID: [Int: Item] = [:]
        let reply = try await polledReply(to: turn, follower: &follower, emit: emit) { rows in
            for row in rows where row.id > turn.after { seenByID[row.id] = row }
        }
        let matched = follower.replyIDs.compactMap { seenByID[$0] }.first { $0.replyToId != nil || $0.replyToExcerpt != nil || $0.answerTo != nil || $0.replyTo != nil }
        let replyToId = matched?.replyToId ?? matched?.answerTo?.id ?? matched?.replyTo?.id ?? turn.taskID
        let replyToExcerpt = matched?.replyToExcerpt
        return (reply, follower.toolCount, follower.replyIDs, follower.replyModel, replyToId, replyToExcerpt, follower.endedInClaudeError)
    }

    /// A busy agent's previous reply and preview can arrive after this task was queued.
    /// Follow the journal receipt by task ID and resume reads after a dropped connection.
    private func followPersonMessage(_ turn: Turn, quietLimit: Duration, status: @Sendable (HerdrTurnStatus) -> Void) async throws -> Item {
        let receipt = HerdrDeliveryReceipt(server: "", turn: turn, text: turn.submittedText ?? "")
        let clock = ContinuousClock()
        var reconnectDeadline: ContinuousClock.Instant?
        var sentAt: ContinuousClock.Instant?
        var nextRuntimeRead = clock.now
        var lastRuntimeWarning: HerdrTurnStatus?
        while true {
            try Task.checkCancellation()
            do {
                let outcome = try await receipt.read(from: self)
                let deliveryStatus: HerdrTurnStatus
                switch outcome {
                case .waiting:
                    deliveryStatus = .personQueued
                case .sent:
                    deliveryStatus = .personSent
                    if sentAt == nil {
                        sentAt = clock.now
                        if reconnectDeadline == nil { status(.personSent) }
                    }
                case .answered(let reply, _):
                    status(.personSent)
                    return reply
                case .notSent(let reason): throw Failure.notDelivered(reason)
                case .unresolved: throw Failure.personQueueUnconfirmed
                }
                if clock.now >= min(nextRuntimeRead, reconnectDeadline ?? nextRuntimeRead) {
                    nextRuntimeRead = clock.now + agentCheckInterval
                    let current = try await workspace(useCache: false)
                    // The receipt can stay readable while workspace health checks are failing.
                    if reconnectDeadline != nil {
                        reconnectDeadline = nil
                        status(deliveryStatus)
                    }
                    let agent = current.agents.first { $0.address == turn.address && $0.createdMs == turn.createdMs && $0.isLive }
                    if let core = current.core, core != turn.core || agent == nil {
                        // The original journal may have changed while the workspace was reporting the session loss.
                        let final: HerdrDeliveryReceipt.Outcome
                        do {
                            final = try await receipt.read(from: self)
                        } catch Failure.http(let code, _) where code == 404 || code == 410 {
                            final = .unresolved
                        }
                        try Task.checkCancellation()
                        switch final {
                        case .answered(let reply, _):
                            status(.personSent)
                            return reply
                        case .notSent(let reason): throw Failure.notDelivered(reason)
                        case .sent:
                            status(.personSent)
                            throw Failure.silent
                        case .waiting, .unresolved:
                            throw sentAt == nil ? Failure.personQueueUnconfirmed : Failure.silent
                        }
                    }
                    if let agent {
                        let runtime = turn.codexReference == nil ? HerdrTurnStatus.of(
                            agentState: agent.status?.state ?? "", program: turn.program,
                            detail: agent.status?.msg, began: false, starting: false)
                            : agent.codexStatus(for: turn.codexReference)
                        if let runtime {
                            switch runtime {
                            case .failing, .runtimeReconnecting, .runtimeRecovered, .runtimeFailed:
                                if lastRuntimeWarning != runtime { status(runtime); lastRuntimeWarning = runtime }
                            case .working where lastRuntimeWarning != nil && turn.codexReference == nil:
                                status(runtime)
                                lastRuntimeWarning = nil
                            default: break
                            }
                            if let failure = runtime.providerFailure { throw failure }
                        }
                    }
                    if let sentAt, clock.now - sentAt >= quietLimit,
                       agent == nil || ["idle", "done", "error"].contains(agent?.status?.state ?? "") { throw Failure.silent }
                }
                try await Task.sleep(for: polledReplyInterval)
            } catch where Self.canResumeRead(after: error) {
                try Task.checkCancellation()
                let deadline = reconnectDeadline ?? clock.now + reconnectLimit
                guard clock.now < deadline else { throw error }
                if reconnectDeadline == nil { status(.reconnecting) }
                reconnectDeadline = deadline
                try await clock.sleep(until: min(clock.now + polledReplyInterval, deadline))
            }
        }
    }

    /// What a turn tells its bot beside the reply: the agent's helpers as the stream reports them, and whether the
    /// stream is delivering (so nothing else needs to ask the bridge for them meanwhile).
    enum LiveNote: Sendable, Equatable { case helpers(Helpers?), following(Bool), plan(TurnPlan?, over: Bool) }

    /// The turn by polling: the saved rows and the reply so far every `pollInterval`, the agent every `agentCheckInterval`.
    func polledReply(to turn: Turn, follower: inout HerdrTurnFollower, emit: ([HerdrTurnFollower.Step]) -> Void, onRows: ([Item]) -> Void = { _ in }) async throws -> String {
        let clock = ContinuousClock()
        var nextAgentCheck = clock.now
        var retryUntil: ContinuousClock.Instant?
        var retryDelay = pollInterval
        // Halved so the first quiet pause is one `polledReplyInterval`.
        var pause = polledReplyInterval / 2
        while true {
            do {
                try Task.checkCancellation()
                let polledRows = try await history(core: turn.core, address: turn.address, createdMs: turn.createdMs)
                onRows(polledRows)
                follower.take(rows: polledRows)
                // The preview is a convenience: a failed read never ends the turn.
                if let seen = try? await preview(core: turn.core, address: turn.address, createdMs: turn.createdMs) { follower.take(tools: seen.tools); follower.take(draftText: seen.draft); follower.take(steps: seen.steps) }
                // A message steered into the turn is one more task. The agent may answer it within the same reply, or queue
                // it and answer it right after: then a second reply follows, and the turn's text is both.
                let saved = follower.judgeSaved(now: clock.now)
                var steps = follower.drain()
                var heard = !steps.isEmpty
                emit(steps)
                if case .reply(let text) = saved { return text }
                if case .failed(let failure) = saved { throw failure }
                if follower.wantsAgentNow { nextAgentCheck = clock.now; follower.wantsAgentNow = false }
                if clock.now >= nextAgentCheck {
                    nextAgentCheck = clock.now + agentCheckInterval
                    let agent = try await workspace(useCache: false).agents.first { $0.address == turn.address && $0.createdMs == turn.createdMs }
                    guard let agent, agent.isLive else {
                        // One more read: the hook may have saved the reply as the session closed.
                        let finalRows = try await history(core: turn.core, address: turn.address, createdMs: turn.createdMs)
                        onRows(finalRows)
                        follower.take(rows: finalRows)
                        emit(follower.drain())
                        return try follower.ended()
                    }
                    follower.take(agent: agent)
                    try await follower.checkRejectedLogin(using: self, now: clock.now)
                    let verdict = follower.judgeAgent(now: clock.now)
                    steps = follower.drain()
                    heard = heard || !steps.isEmpty
                    emit(steps)
                    if case .failed(let failure) = verdict { throw failure }
                    retryUntil = nil
                    retryDelay = pollInterval
                }
                pause = nextPolledReplyDelay(after: pause, heard: heard)
                try await Task.sleep(for: pause)
            } catch where Self.canResumeRead(after: error) {
                try Task.checkCancellation()
                let deadline = retryUntil ?? clock.now + reconnectLimit
                guard clock.now < deadline else { throw error }
                retryUntil = deadline
                follower.connectionLost()
                emit(follower.drain())
                try await clock.sleep(until: min(clock.now + retryDelay, deadline))
                retryDelay = min(retryDelay * 2, .seconds(3))
            }
        }
    }

    static func canResumeRead(after error: Error) -> Bool {
        if case Failure.http(let code, _) = error { return TransientNetwork.gatewayStatuses.contains(code) }
        if let ssh = error as? HerdrTunnel.Failure {
            switch ssh {
            case .timedOut: return true
            case .ended(let reason):
                return ["Connection refused", "Connection timed out", "Operation timed out", "Connection reset",
                        "No route to host", "Network is unreachable", "Could not resolve hostname"].contains { reason.localizedCaseInsensitiveContains($0) }
            case .notSSH: return false
            }
        }
        return TransientNetwork.isTransient(error)
    }

    // MARK: Transport

    /// `timeout`: how long the bridge may take to answer. Most routes answer at once; one that runs a program on the
    /// server (`HerdrSkills.swift`) says how long that may take, and the client waits a little longer.
    func get<T: Decodable>(_ path: String, timeout: TimeInterval = Self.requestSeconds) async throws -> T { try await send(request(path, method: "GET", body: nil, timeout: timeout)) }

    func post<T: Decodable>(_ path: String, _ body: [String: Any], timeout: TimeInterval = Self.requestSeconds, sendingTask: Bool = false) async throws -> T {
        try await send(request(path, method: "POST", body: try JSONSerialization.data(withJSONObject: body), timeout: timeout), sendingTask: sendingTask)
    }

    static let requestSeconds: TimeInterval = 100
    /// "0.7.0 (34)": the running app, as its bundle names it.
    static let appIdentity = HerdrCompatibility.appIdentity(version: Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String,
                                                            build: Bundle.main.infoDictionary?["CFBundleVersion"] as? String)

    static func isLoopback(_ url: URL) -> Bool {
        guard let host = url.host?.lowercased() else { return false }
        return host == "127.0.0.1" || host == "localhost" || host == "::1" || host == "[::1]"
    }

    func request(_ path: String, method: String, body: Data?, timeout: TimeInterval = Self.requestSeconds) throws -> URLRequest {
        guard let url = URL(string: baseURL.absoluteString + path), let host = baseURL.host else { throw Failure.invalidURL }
        let interval: TimeInterval
        if Self.deliveryStatus == nil {
            interval = timeout
        } else if method == "GET" || method == "HEAD" {
            interval = min(timeout, Self.deliveryReadSeconds)
        } else if path == "/api/agents" || path.contains("/with-files") {
            interval = min(timeout, 30)
        } else {
            interval = min(timeout, Self.deliveryPostSeconds)
        }
        var request = URLRequest(url: url, timeoutInterval: interval)
        request.httpMethod = method
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        // The bridge compares Origin with Host on every POST on loopback (its browser page sends both).
        // Direct HTTPS connections to a non-loopback remote host omit Origin so `remote_client` accepts
        // Bearer-authenticated native API requests.
        let port = baseURL.port.map { ":\($0)" } ?? ""
        let authority = forwardedHost ?? host + port
        if let forwardedHost, forwardedHost != host + port {
            // Older bridges expect this exact authority. Newer ones also handle URLSession rewriting Host.
            request.setValue(forwardedHost, forHTTPHeaderField: "Host")
            request.setValue("1", forHTTPHeaderField: "X-SwarmHub-SSH-Forward")
        }
        let isDirectRemoteHTTPS = forwardedHost == nil && baseURL.scheme?.lowercased() == "https" && !Self.isLoopback(baseURL)
        if !isDirectRemoteHTTPS {
            request.setValue("\(baseURL.scheme ?? "http")://\(authority)", forHTTPHeaderField: "Origin")
        }
        // Which app asks, and the API level it is written for (`HerdrCompatibility`).
        request.setValue(Self.appIdentity, forHTTPHeaderField: HerdrCompatibility.appHeader)
        request.setValue(String(HerdrCompatibility.level), forHTTPHeaderField: HerdrCompatibility.levelHeader)
        if let body { request.httpBody = body; request.setValue("application/json", forHTTPHeaderField: "Content-Type") }
        return request
    }

    func connectedBaseURL() async throws -> URL {
        if let prepareTransport { return try await prepareTransport().baseURL }
        guard let prepare else { return baseURL }
        let port = try await prepare()
        return try url(baseURL, onPort: port)
    }

    func prepared(_ request: URLRequest) async throws -> URLRequest {
        try await preparedWithRoute(request).0
    }

    func preparedWithRoute(_ request: URLRequest) async throws -> (URLRequest, ResolvedTransport?) {
        if let prepareTransport, request.url != nil {
            let route = try await prepareTransport()
            return (try retargeted(request, to: route), route)
        }
        guard let prepare, request.url != nil else { return (request, nil) }
        let port = try await prepare()
        return (try retargeted(request, toPort: port), nil)
    }

    func retargeted(_ request: URLRequest, to route: ResolvedTransport) throws -> URLRequest {
        guard let originalURL = request.url,
              var baseParts = URLComponents(url: route.baseURL, resolvingAgainstBaseURL: false),
              let origParts = URLComponents(url: originalURL, resolvingAgainstBaseURL: false) else {
            throw Failure.invalidURL
        }
        baseParts.percentEncodedPath = origParts.percentEncodedPath
        baseParts.percentEncodedQuery = origParts.percentEncodedQuery
        guard let targetURL = baseParts.url else { throw Failure.invalidURL }
        var next = request
        next.url = targetURL
        if route.isDirectHTTPS {
            next.setValue(nil, forHTTPHeaderField: "Origin")
            next.setValue(nil, forHTTPHeaderField: "Host")
            next.setValue(nil, forHTTPHeaderField: "X-SwarmHub-SSH-Forward")
        } else {
            let host = route.baseURL.host ?? "127.0.0.1"
            let port = route.baseURL.port.map { ":\($0)" } ?? ""
            let authority = route.forwardedHost ?? (host + port)
            if let forwardedHost = route.forwardedHost, forwardedHost != host + port {
                next.setValue(forwardedHost, forHTTPHeaderField: "Host")
                next.setValue("1", forHTTPHeaderField: "X-SwarmHub-SSH-Forward")
            } else {
                next.setValue(nil, forHTTPHeaderField: "Host")
                next.setValue(nil, forHTTPHeaderField: "X-SwarmHub-SSH-Forward")
            }
            next.setValue("\(route.baseURL.scheme ?? "http")://\(authority)", forHTTPHeaderField: "Origin")
        }
        return next
    }

    private func retargeted(_ request: URLRequest, toPort port: Int) throws -> URLRequest {
        guard let originalURL = request.url, originalURL.port != port else { return request }
        var next = request
        next.url = try url(originalURL, onPort: port)
        if let forwardedHost {
            next.setValue(forwardedHost, forHTTPHeaderField: "Host")
            next.setValue("1", forHTTPHeaderField: "X-SwarmHub-SSH-Forward")
        }
        return next
    }

    private func url(_ url: URL, onPort port: Int) throws -> URL {
        guard var parts = URLComponents(url: url, resolvingAgainstBaseURL: false) else { throw Failure.invalidURL }
        parts.port = port
        guard let connected = parts.url else { throw Failure.invalidURL }
        return connected
    }

    private static func isIdempotent(_ request: URLRequest) -> Bool {
        let method = (request.httpMethod ?? "GET").uppercased()
        return method == "GET" || method == "HEAD"
    }

    private static func isRetryableConnectionDrop(_ error: Error) -> Bool {
        if let urlError = error as? URLError {
            return urlError.code == .networkConnectionLost || urlError.code == .cannotConnectToHost
        }
        let nsError = error as NSError
        return nsError.domain == NSURLErrorDomain
            && (nsError.code == URLError.networkConnectionLost.rawValue || nsError.code == URLError.cannotConnectToHost.rawValue)
    }

    /// A request's body and status as they came, for routes whose refusals carry more than a sentence (`HerdrProjects.swift`).
    func raw(_ request: URLRequest) async throws -> (data: Data, status: Int) {
        let target = Self.deliveryStatus != nil && session === URLSession.shared ? Self.deliverySession : session
        let (data, response) = try await rawResponse(request, on: target)
        return (data, response?.statusCode ?? 0)
    }

    /// Executes an idempotent media GET/HEAD request on `effectiveMediaSession` (isolated from `URLSession.shared`).
    func rawMedia(_ request: URLRequest) async throws -> (data: Data, response: HTTPURLResponse?) {
        try await rawResponse(request, on: effectiveMediaSession)
    }

    static func checkedRange(_ response: HTTPURLResponse, start: Int64, end: Int64?) throws
        -> (start: Int64, end: Int64, total: Int64) {
        guard let range = parseContentRange(response.value(forHTTPHeaderField: "Content-Range")),
              range.start == start, start >= 0, range.end < range.total,
              range.end == min(end ?? (range.total - 1), range.total - 1),
              response.expectedContentLength < 0 || response.expectedContentLength == range.end - start + 1 else {
            throw Failure.http(206, "The server returned an invalid partial media response.")
        }
        return range
    }

    enum VideoResource {
        case published(Int)
        case linked(LinkedBotFile)

        var route: String {
            switch self {
            case .published(let id): "/api/library/files/\(id)/download?inline=1"
            case .linked(let file): file.route + "&inline=1"
            }
        }
    }

    private final class VideoNoRedirect: NSObject, URLSessionTaskDelegate, Sendable {
        func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                        newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
            completionHandler(nil)
        }
    }

    func videoBytes(_ resource: VideoResource, start: Int64, end: Int64?) async throws
        -> (URLSession.AsyncBytes, HTTPURLResponse) {
        var request = try request(resource.route, method: "GET", body: nil)
        request.setValue("bytes=\(start)-\(end.map(String.init) ?? "")", forHTTPHeaderField: "Range")
        request.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        let (preparedRequest, route) = try await preparedWithRoute(request)
        var activeRoute = route
        request = preparedRequest
        try Task.checkCancellation()
        let transfer: (URLSession.AsyncBytes, URLResponse)
        do {
            transfer = try await effectiveMediaSession.bytes(for: request, delegate: VideoNoRedirect())
        } catch where activeRoute != nil && transportFailed != nil {
            try Task.checkCancellation()
            guard let failedRoute = activeRoute, let transportFailed,
                  let replacementRoute = try await transportFailed(failedRoute, error) else { throw error }
            activeRoute = replacementRoute
            request = try retargeted(request, to: replacementRoute)
            request.setValue("close", forHTTPHeaderField: "Connection")
            try Task.checkCancellation()
            transfer = try await effectiveMediaSession.bytes(for: request, delegate: VideoNoRedirect())
        } catch where recover != nil && Self.isRetryableConnectionDrop(error) {
            try Task.checkCancellation()
            guard let recover else { throw error }
            let port = try await recover()
            activeRoute = nil
            request = try retargeted(request, toPort: port)
            request.setValue("close", forHTTPHeaderField: "Connection")
            try Task.checkCancellation()
            transfer = try await effectiveMediaSession.bytes(for: request, delegate: VideoNoRedirect())
        }
        let (bytes, response) = transfer
        guard let http = response as? HTTPURLResponse, http.statusCode == 200 || http.statusCode == 206 else {
            defer { bytes.task.cancel() }
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            if case .linked = resource {
                var body = Data()
                for try await byte in bytes.prefix(4096) { body.append(byte) }
                throw Self.linkedFileFailure(status: status, body: body)
            }
            throw Self.failure(status: status, body: Data())
        }
        if case .linked = resource, http.statusCode != 206 {
            bytes.task.cancel()
            throw Failure.http(http.statusCode, "Update SwarmHub on the bot’s server to stream this video.")
        }
        if let activeRoute { transportAnswered?(activeRoute) }
        return (bytes, http)
    }

    struct VideoMetadata: Codable, Equatable, Sendable {
        let durationMs: Int64?
        let width: Int?
        let height: Int?

        init(response: HTTPURLResponse) {
            durationMs = response.value(forHTTPHeaderField: "X-Media-Duration-Ms")
                .flatMap { Int64($0) }.flatMap { $0 >= 0 ? $0 : nil }
            width = response.value(forHTTPHeaderField: "X-Media-Width")
                .flatMap { Int($0) }.flatMap { $0 > 0 ? $0 : nil }
            height = response.value(forHTTPHeaderField: "X-Media-Height")
                .flatMap { Int($0) }.flatMap { $0 > 0 ? $0 : nil }
        }
    }

    struct VideoPoster: Codable, Sendable {
        let data: Data
        let metadata: VideoMetadata
    }

    func publishedVideoPoster(id: Int, maxPixels: Int = 840) async throws -> VideoPoster? {
        let urlRequest = try request(
            "/api/library/files/\(id)/image?thumb=1&max=\(maxPixels)", method: "GET", body: nil
        )
        let (data, response) = try await rawMedia(urlRequest)
        guard let response, response.statusCode == 200, !data.isEmpty,
              response.mimeType == "image/jpeg" else { return nil }
        return VideoPoster(data: data, metadata: VideoMetadata(response: response))
    }

    private func rawResponse(_ request: URLRequest, on targetSession: URLSession) async throws -> (data: Data, response: HTTPURLResponse?) {
        let (preparedRequest, route) = try await preparedWithRoute(request)
        try Task.checkCancellation()
        let isMutation = preparedRequest.httpMethod != nil && preparedRequest.httpMethod != "GET" && preparedRequest.httpMethod != "HEAD"
        if ["POST", "PATCH", "DELETE"].contains(preparedRequest.httpMethod ?? ""), let beforeMutation { try await beforeMutation() }
        if isMutation { await readCache?.invalidate() }
        func transfer(_ request: URLRequest, activeRoute: ResolvedTransport?) async throws -> (Data, HTTPURLResponse?) {
            let (data, response) = try await targetSession.data(for: request)
            let http = response as? HTTPURLResponse
            if http != nil {
                if let activeRoute { transportAnswered?(activeRoute) }
                else if let port = request.url?.port { tunnelAnswered?(port) }
            }
            if isMutation { await readCache?.invalidate() }
            return (data, http)
        }
        do {
            return try await transfer(preparedRequest, activeRoute: route)
        } catch {
            try Task.checkCancellation()
            let idempotent = Self.isIdempotent(preparedRequest)
            if let route, let transportFailed {
                let replacementRoute = try? await transportFailed(route, error)
                // A POST can have reached the bridge even when the response was lost.
                guard idempotent, let replacementRoute else { throw error }
                var retry = try retargeted(preparedRequest, to: replacementRoute)
                retry.setValue("close", forHTTPHeaderField: "Connection")
                try Task.checkCancellation()
                return try await transfer(retry, activeRoute: replacementRoute)
            }
            var replacement: Int?
            if let port = preparedRequest.url?.port, recoverTunnel != nil {
                replacement = await recoverTransport(after: error, on: port, restore: isMutation ? .sending : .connecting)
            } else if idempotent, let recover, Self.isRetryableConnectionDrop(error) {
                replacement = try await recover()
            }
            // A POST can have reached the bridge even when the response was lost.
            guard idempotent, let replacement else { throw error }
            var retry = try retargeted(preparedRequest, toPort: replacement)
            retry.setValue("close", forHTTPHeaderField: "Connection")
            try Task.checkCancellation()
            return try await transfer(retry, activeRoute: nil)
        }
    }

    func recoverTransport(after error: Error, on port: Int, restore: HerdrTurnStatus = .connecting) async -> Int? {
        guard !Task.isCancelled, let recoverTunnel,
              Self.isRetryableConnectionDrop(error) || (error as? URLError)?.code == .timedOut else { return nil }
        Self.deliveryStatus?(.reconnectingTunnel)
        defer { Self.deliveryStatus?(restore) }
        return try? await recoverTunnel(port)
    }

    private struct Problem: Decodable {
        let error: String?
        let outcome: String?
        let kind: String?

        var historyContention: Bool { kind == "history_busy" || kind == "history_read_capacity" }
    }

    /// What a status other than 2xx means, with the bridge's own sentence when its body carries one.
    static func failure(status code: Int, body: Data, sendingTask: Bool = false) -> Failure {
        if code == 401 { return .unauthorized }
        if code == 403 { return .refusedHost }
        let problem = try? JSONDecoder().decode(Problem.self, from: body)
        if sendingTask, let problem {
            if problem.outcome == "not_sent" { return .notDelivered(problem.error) }
            if problem.outcome == "unconfirmed" || problem.historyContention { return .unconfirmedDelivery }
            // These task routes return StoreError only before delivery. A failure to
            // record the outcome after delivery is reported separately as uncertain.
            if code == 500, problem.error == "The workspace could not access its saved history. Check the workspace server." {
                return .notDelivered(problem.error)
            }
        }
        return .http(code, problem?.error ?? "The Herdr workspace answered HTTP \(code).")
    }

    func send<T: Decodable>(_ request: URLRequest, sendingTask: Bool = false) async throws -> T {
        var (data, status) = try await raw(request)
        // Reuse the exact JSON or multipart body, including any client_message_id.
        // Admission refusals are safe even on bridges without idempotency support.
        if sendingTask, T.self == MessageDelivery.self {
            for ceiling in [250, 500, 1000, 2000] {
                guard status >= 400, let problem = try? JSONDecoder().decode(Problem.self, from: data),
                      problem.outcome == "not_sent", problem.historyContention else { break }
                // Older bridges also report not_sent when they cannot read a previous receipt.
                if Self.verifyingMessageReceipt { throw Failure.unconfirmedDelivery }
                guard status == 409 else { break }
                try await Task.sleep(for: .milliseconds(Int.random(in: (ceiling / 2)...ceiling)))
                try Task.checkCancellation()
                (data, status) = try await raw(request)
            }
        }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data, sendingTask: sendingTask) }
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let decoded = try decoder.decode(T.self, from: data.isEmpty ? Data("{}".utf8) : data)
        if let workspace = decoded as? Workspace { onWorkspaceLoaded?(workspace) }
        return decoded
    }
}

extension HerdrClient: SwarmHubHTTPTransport {
    /// Shared `SwarmHubCore` API client using default JSON keys (matching explicit snake_case `CodingKeys`).
    var coreAPI: SwarmHubAPIClient<HerdrClient> {
        SwarmHubAPIClient(transport: self, convertFromSnakeCase: false)
    }

    /// Shared `SwarmHubCore` API client using `.convertFromSnakeCase` (matching `HerdrClient.send`).
    var snakeCaseCoreAPI: SwarmHubAPIClient<HerdrClient> {
        SwarmHubAPIClient(transport: self, convertFromSnakeCase: true)
    }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let req = try request(
            endpoint.path,
            method: endpoint.method.rawValue,
            body: endpoint.body,
            timeout: endpoint.timeout ?? Self.requestSeconds
        )
        let (data, status) = try await raw(req)
        guard (200..<300).contains(status) else {
            throw Self.failure(status: status, body: data)
        }
        return SwarmHubHTTPResponse(data: data, statusCode: status)
    }

    func mapEndpointError(_ error: SwarmHubEndpointError) -> Error {
        Failure.invalidURL
    }
}

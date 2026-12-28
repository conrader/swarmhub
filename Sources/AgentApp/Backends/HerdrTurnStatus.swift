import Foundation

/// What a turn on Herdr is waiting for right now, as the chat says it under the reply until text or a tool step says
/// more. It is what the bridge reports, never a guess: the agent program is being started, the message is on its way
/// or delivered, the agent says it is working, it is waiting for the person in its terminal, or it has finished and
/// its reply is being saved. `program` is the server's name for the agent program (a template's `harness`).
/// A status travels through the chat's stream as its `code` (`AgentEvent.status`), and the reply row keeps that under
/// `TurnKey.agent` while the turn runs. Foundation only, like the rest of the Herdr client.
enum HerdrTurnStatus: Equatable, Sendable {
    /// The connection to the server, which all its bots share, is being opened (`HerdrClient.sendTransportStatus`) or
    /// opened again after it dropped. A message over a connection that is up says `sending` from the start.
    case connecting, reconnectingTunnel
    /// The message is on its way to the server.
    case sending
    case reconnecting
    case personQueued, personSent
    case runtimeReconnecting(program: String?, detail: String?)
    case runtimeRecovered
    case runtimeFailed(connection: Bool)
    case waitingForIdle
    /// The agent program is starting: this turn launched it, or it was started ahead of time and is not ready yet.
    case starting(program: String?)
    /// The agent has the message and has not said that it works on it yet.
    case delivered(program: String?)
    case working(program: String?)
    /// The agent shows a prompt in its terminal and waits there for the person.
    case blocked(program: String?)
    /// The agent says it is done; its reply is being saved.
    case finishing
    case failing(program: String?, detail: String? = nil)
    /// Before the message of a bot that came with an earlier conversation (`HerdrHandoff`): the older part of that
    /// conversation is being summarised. The summary is kept, so this is not repeated once it was made.
    case summarising
    /// The agent is reading that conversation; the person's message follows when it has.
    case readingHistory

    private static let lead = "herdr."

    static func cleanDetail(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let collapsed = raw
            .replacingOccurrences(of: "|", with: "/")
            .split(whereSeparator: \.isWhitespace)
            .joined(separator: " ")
        guard !collapsed.isEmpty else { return nil }
        return collapsed.count > 160 ? String(collapsed.prefix(159)) + "…" : collapsed
    }

    /// "herdr.starting|Codex": what the chat's stream and the reply row carry.
    var code: String {
        switch self {
        case .failing(let program, let detail) where Self.cleanDetail(detail) != nil:
            return "\(Self.lead)failing|\(program ?? "")|\(Self.cleanDetail(detail) ?? "")"
        case .runtimeReconnecting(let program, let detail):
            return "\(Self.lead)runtimeReconnecting|\(program ?? "")|\(Self.cleanDetail(detail) ?? "")"
        default: break
        }
        let (name, program): (String, String?) = switch self {
        case .waitingForIdle: ("waitingForIdle", nil)
        case .reconnecting: ("reconnecting", nil)
        case .runtimeRecovered: ("runtimeRecovered", nil)
        case .runtimeFailed(let connection): (connection ? "providerConnectionFailed" : "providerTurnFailed", nil)
        case .personQueued: ("personQueued", nil)
        case .personSent: ("personSent", nil)
        case .runtimeReconnecting(let program, _): ("runtimeReconnecting", program)
        case .connecting: ("connecting", nil)
        case .reconnectingTunnel: ("reconnectingTunnel", nil)
        case .sending: ("sending", nil)
        case .starting(let program): ("starting", program)
        case .delivered(let program): ("delivered", program)
        case .working(let program): ("working", program)
        case .blocked(let program): ("blocked", program)
        case .finishing: ("finishing", nil)
        case .failing(let program, _): ("failing", program)
        case .summarising: ("summarising", nil)
        case .readingHistory: ("reading", nil)
        }
        return Self.lead + name + (program.map { "|" + $0 } ?? "")
    }

    /// nil for any other status text a backend sends.
    init?(code: String) {
        guard code.hasPrefix(Self.lead) else { return nil }
        let body = code.dropFirst(Self.lead.count)
        let parts = body.split(separator: "|", maxSplits: 1, omittingEmptySubsequences: false)
        let program = parts.count > 1 && !parts[1].isEmpty ? String(parts[1]) : nil
        switch parts.first.map(String.init) {
        case "waitingForIdle": self = .waitingForIdle
        case "reconnecting": self = .reconnecting
        case "runtimeRecovered": self = .runtimeRecovered
        case "providerConnectionFailed": self = .runtimeFailed(connection: true)
        case "providerTurnFailed": self = .runtimeFailed(connection: false)
        case "personQueued": self = .personQueued
        case "personSent": self = .personSent
        case "connecting": self = .connecting
        case "reconnectingTunnel": self = .reconnectingTunnel
        case "sending": self = .sending
        case "starting": self = .starting(program: program)
        case "delivered": self = .delivered(program: program)
        case "working": self = .working(program: program)
        case "blocked": self = .blocked(program: program)
        case "finishing": self = .finishing
        case "failing", "runtimeReconnecting":
            let detailParts = body.split(separator: "|", maxSplits: 2, omittingEmptySubsequences: false)
            let failingProgram = detailParts.count > 1 && !detailParts[1].isEmpty ? String(detailParts[1]) : nil
            let detail = detailParts.count > 2 ? Self.cleanDetail(String(detailParts[2])) : nil
            self = parts.first == "failing" ? .failing(program: failingProgram, detail: detail)
                : .runtimeReconnecting(program: failingProgram, detail: detail)
        case "summarising": self = .summarising
        case "reading": self = .readingHistory
        default: return nil
        }
    }

    /// The live line's first words: "Starting Codex…".
    var line: String {
        switch self {
        case .waitingForIdle: "Waiting for the current workspace task to finish…"
        case .reconnecting: "Reconnecting to the workspace…"
        case .runtimeRecovered: "Codex resumed responding."
        case .runtimeFailed(true): "Codex reported a provider connection failure."
        case .runtimeFailed(false): "Codex ended the turn with an error. Provider connection status is unknown."
        case .personQueued: "Queued on the workspace"
        case .personSent: "Sent to the agent"
        case .runtimeReconnecting(let program, _): "\(program ?? "The agent") reported that it is reconnecting."
        case .connecting: "Connecting to workspace…"
        case .reconnectingTunnel: "Reconnecting tunnel…"
        case .sending: "Sending…"
        case .starting(let program): "Starting \(program ?? "the agent")…"
        case .delivered(let program): "Delivered to \(program ?? "the agent")…"
        case .working(let program): "\(program ?? "The agent") is working…"
        case .blocked(let program): "\(program ?? "The agent") needs a terminal status check"
        case .finishing: "Finishing…"
        case .failing(let program, _): "\(program ?? "The agent") reported an error"
        case .summarising: "Summarising your earlier conversation…"
        case .readingHistory: "Reading your earlier conversation…"
        }
    }

    /// What the line adds for a state that needs a word of explanation.
    var note: String? {
        switch self {
        case .starting: Self.firstReplyNote
        case .failing(_, let detail), .runtimeReconnecting(_, let detail): Self.cleanDetail(detail)
        default: nil
        }
    }

    static let firstReplyNote = "the first reply takes longer"

    /// What the chat says while the agent reads its earlier conversation, a turn the chat does not show: that it is
    /// reading, unless the agent program is still starting, waits at a prompt in its terminal, or reported an error.
    static func duringHandoff(_ status: HerdrTurnStatus) -> HerdrTurnStatus {
        switch status {
        case .connecting, .reconnectingTunnel, .starting, .blocked, .failing, .waitingForIdle, .reconnecting, .personQueued, .personSent, .runtimeReconnecting, .runtimeRecovered, .runtimeFailed: return status
        case .sending, .delivered, .working, .finishing, .summarising, .readingHistory: return .readingHistory
        }
    }

    /// The agent is not moving and only the person can change that: the line says so whatever else the reply shows
    /// (a tool step that waits for a permission is still "running").
    var needsPerson: Bool { if case .blocked = self { true } else { false } }

    var isSendTransport: Bool {
        switch self {
        case .connecting, .sending, .reconnectingTunnel: true
        default: false
        }
    }

    var isFailing: Bool { if case .failing = self { true } else { false } }

    var isCodexHealth: Bool {
        switch self {
        case .runtimeRecovered, .runtimeFailed, .runtimeReconnecting(program: "Codex", detail: _): true
        default: false
        }
    }

    var providerFailure: HerdrClient.Failure? {
        if case .runtimeFailed = self { return .agentError(line) }
        return nil
    }

    static func reportedReconnect(state: String?, program: String?, detail: String?) -> Self? {
        let signal = cleanDetail(detail)
        // The runtime may expose only the literal progress line, including its own attempt count.
        guard state == "reconnecting" || signal?.lowercased().hasPrefix("reconnecting…") == true
            || signal?.lowercased().hasPrefix("reconnecting...") == true
            || signal?.lowercased().hasPrefix("reconnecting (") == true else { return nil }
        return .runtimeReconnecting(program: program, detail: signal)
    }

    /// The status for what the agent last reported (`HerdrClient.Agent.Status.state`). `began`: the agent has shown
    /// work in this turn (it said "working", ran a tool, or wrote text). `starting`: this turn started the agent, or
    /// found it still starting. An agent that is "done" or "idle" before it began has not taken the message yet.
    static func of(agentState state: String, program: String?, detail: String? = nil, began: Bool, starting: Bool) -> HerdrTurnStatus {
        let codex = program?.lowercased() == "codex"
        if !codex, let reconnecting = reportedReconnect(state: state, program: program, detail: detail) { return reconnecting }
        return switch state {
        case "working": .working(program: program)
        case "blocked": .blocked(program: program)
        case "error": .failing(program: program, detail: codex ? nil : Self.cleanDetail(detail))
        case "done", "idle": began ? .finishing : (starting ? .starting(program: program) : .delivered(program: program))
        default: began ? .working(program: program) : (starting ? .starting(program: program) : .delivered(program: program))
        }
    }
}

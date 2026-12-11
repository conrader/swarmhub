import Foundation

enum HerdrMessageDelivery: String {
    case acknowledged, delivered, queued, sent, failed, unknown, unconfirmed

    static let key = "herdrMessageDelivery"
    static let runtimeWarningKey = "herdrRuntimeWarning"
    static let workspaceWarningKey = "herdrWorkspaceWarning"

    init?(_ message: ChatMessage) {
        guard message.role == .user, let value = message.metadata[Self.key] else { return nil }
        self.init(rawValue: value)
    }

    var line: String {
        switch self {
        case .acknowledged: "Acknowledged by the workspace"
        case .queued: "Queued on the workspace"
        case .delivered, .sent: "Sent to the agent"
        case .failed: "Message failed to send."
        case .unknown, .unconfirmed: "The workspace could not confirm delivery."
        }
    }

    var queuedTranscriptLine: String? {
        self == .queued ? "Queued behind the current turn" : nil
    }

    var blocksRetry: Bool { self == .queued || self == .sent || self == .unconfirmed }

    static func runtimeWarning(program: String?, detail: String?) -> String {
        let agent = program ?? "The agent"
        let signal = (detail ?? "").lowercased()
        if ["stream disconnected", "error connecting to", "connection reset", "connection refused"].contains(where: signal.contains),
           let detail {
            return "\(agent) reported a connection error. \(detail)"
        }
        return "\(agent) reported an error. Provider connection status is unknown."
    }
}

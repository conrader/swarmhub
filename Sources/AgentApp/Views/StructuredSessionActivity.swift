import SwiftUI

/// A session that talks over a pipe (`HerdrClient.Agent.hasTerminal` is false), as the workspace listed it.
struct StructuredSession {
    let agent: HerdrClient.Agent
    let core: String?
}

/// Stands where the terminal of a session would: what a session without one is doing, read-only. It shows the status,
/// the transport, the newest tool calls, the reply so far and the last saved messages.
struct StructuredSessionActivity: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let session: StructuredSession
    @State private var latest: HerdrClient.Agent?
    @State private var log: HerdrClient.HelperLog?
    @State private var ended = false
    @State private var problem: String?

    nonisolated static let note = "This session runs without a terminal. Read it and write to it in the chat; approvals appear in SwarmHub."
    nonisolated private static let shownTools = 12, shownMessages = 4

    /// What is followed: another server, Core run or session starts over, also when SwiftUI keeps this view for it.
    private struct Followed: Hashable {
        let server: HerdrServer.ID
        let core: String?
        let agent: HerdrClient.AgentRef
    }

    private var agent: HerdrClient.Agent { latest ?? session.agent }

    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 6) {
                    FactChip(text: Self.statusLine(agent, ended: ended), symbol: "circle.fill", tone: Self.tone(agent, ended: ended))
                    FactChip(text: agent.transportLabel, symbol: "arrow.left.arrow.right")
                }
                Label(Self.note, systemImage: "info.circle").font(.callout).foregroundStyle(AppColor.secondaryText)
                    .fixedSize(horizontal: false, vertical: true)
                if !ended, agent.status?.state == "error", let message = agent.status?.msg, !message.isEmpty {
                    ClaudeErrorNotice(title: "The session reported an error", text: message)
                }
                if let problem { Text(problem).font(.callout).foregroundStyle(AppColor.caution).textSelection(.enabled) }
                if let log {
                    part("Recent tool activity") {
                        if log.tools.isEmpty { quiet("No tool activity yet.") }
                        ForEach(Array(log.tools.suffix(Self.shownTools)), id: \.seq) { step($0) }
                    }
                    if let draft = log.draft, !draft.isEmpty {
                        part("Reply so far") {
                            Text(verbatim: draft).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    part("Recent messages") {
                        let messages = Self.recent(log, limit: Self.shownMessages)
                        if messages.isEmpty { quiet("No messages yet.") }
                        ForEach(messages, id: \.id) { message($0) }
                    }
                } else if problem == nil { ProgressView("Reading the session…") }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .accessibilityElement(children: .contain).accessibilityIdentifier("session.activity")
        .task(id: Followed(server: server.id, core: session.core, agent: session.agent.ref)) { await follow() }
    }

    private func follow() async {
        latest = nil
        log = nil
        ended = false
        problem = nil
        let ref = session.agent.ref
        while !Task.isCancelled {
            do {
                guard store.herdrServer(id: server.id) == server else {
                    problem = "The workspace connection changed."
                    return
                }
                let client = try store.herdrClient(for: server)
                let roster = try await client.workspace()
                try Task.checkCancellation()
                let live = roster.core == session.core ? roster.agents.first { $0.ref == ref && $0.isLive } : nil
                if let live { latest = live }
                ended = live == nil
                let core = session.core ?? roster.core
                if let core {
                    // An ended session is read once more. Its log may be gone by then, which is no reason to keep asking.
                    let read: HerdrClient.HelperLog?
                    if ended { read = try? await client.helperLog(core: core, helper: ref, includeScreen: false) }
                    else { read = try await client.helperLog(core: core, helper: ref, includeScreen: false) }
                    try Task.checkCancellation()
                    if let read { log = read }
                }
                problem = log == nil ? Self.unreadNote(hasCore: core != nil) : nil
                if ended { return }
            } catch {
                guard !Task.isCancelled else { return }
                problem = error.localizedDescription
            }
            do { try await Task.sleep(for: .seconds(3)) } catch { return }
        }
    }

    /// Said in place of the log when there is none to wait for.
    nonisolated static func unreadNote(hasCore: Bool) -> String {
        hasCore ? "The session has ended, and its activity could not be read."
            : "This workspace does not share the session’s activity. Read the session in the chat."
    }

    nonisolated static func statusLine(_ agent: HerdrClient.Agent, ended: Bool) -> String {
        if ended { return "Ended" }
        return switch agent.status?.state {
        case "working", "running": "Working"
        case "idle", "done": "Idle"
        case "blocked": "Waiting for you"
        case "error": "Stopped with an error"
        default: agent.isStarting ? "Starting" : "Status unavailable"
        }
    }

    nonisolated private static func tone(_ agent: HerdrClient.Agent, ended: Bool) -> FactChipTone {
        if ended { return .neutral }
        return switch agent.status?.state {
        case "working", "running": .good
        case "blocked": .caution
        case "error": .failure
        default: .neutral
        }
    }

    /// The newest saved messages of both sides, oldest first.
    nonisolated static func recent(_ log: HerdrClient.HelperLog, limit: Int) -> [HerdrClient.Item] {
        Array((log.tasks + log.replies)
            .filter { !$0.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
            .sorted { $0.id < $1.id }
            .suffix(limit))
    }

    private func part<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(WorkspaceType.row).accessibilityAddTraits(.isHeader)
            content()
        }.frame(maxWidth: .infinity, alignment: .leading)
    }

    private func quiet(_ text: String) -> some View {
        Text(text).font(WorkspaceType.detail).foregroundStyle(AppColor.secondaryText)
    }

    private func step(_ call: HerdrClient.ToolCall) -> some View {
        let running = !call.finished && !ended && agent.isInTurn
        let tool = HerdrBackend.toolName(call.tool)
        return HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: call.failed ? "xmark.circle" : call.finished ? "checkmark.circle" : running ? "circle.dotted" : "circle")
                .font(.system(size: 11)).foregroundStyle(call.failed ? AppColor.failure : AppColor.secondaryText).frame(width: 14)
            HelperStepContent(label: tool == "bash" ? (running ? "Running command" : "Command") : ActivityCopy.label(tool),
                              detail: call.detail, start: call.startedMs, end: call.completedMs, running: running)
        }.accessibilityElement(children: .combine)
    }

    @ViewBuilder private func message(_ item: HerdrClient.Item) -> some View {
        if item.isClaudeError {
            ClaudeErrorNotice(text: item.text)
        } else {
            VStack(alignment: .leading, spacing: 2) {
                Text(item.kind == "task" ? "Message to the bot" : "Reply").font(.caption).foregroundStyle(.secondary)
                Text(verbatim: item.kind == "task" ? AppStore.cleanJournalTaskText(item.text, isUserMessage: item.isUserMessage) ?? item.text : item.text)
                    .font(.callout).lineLimit(8).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

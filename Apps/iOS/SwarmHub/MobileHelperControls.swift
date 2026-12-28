import SwiftUI

// MARK: - Helper Control Outcomes & WorkspaceAPI Extensions

enum HelperInstructionOutcome: Sendable, Equatable {
    case steered
    case sent
    case queued

    var confirmationText: String {
        switch self {
        case .steered: "Guidance sent to active turn."
        case .sent: "Follow-up sent to helper."
        case .queued: "Follow-up queued for helper."
        }
    }
}

extension WorkspaceAPI {
    /// Steers a working helper agent mid-turn via `POST /api/agents/{address}/{created_ms}/steer`.
    func steerHelper(_ session: SessionRef, text: String) async throws -> SteerReceipt {
        let payload: [String: Any] = [
            "text": text,
            "expected_core": session.core,
            "reference": "current",
        ]
        return try await post(
            "/api/agents/\(Self.segment(session.address))/\(session.createdMs)/steer",
            json: payload,
            timeout: 60
        )
    }

    /// Sends a follow-up task/message to a helper agent via `POST /api/agents/{address}/{created_ms}/messages`.
    func sendHelperFollowUp(_ session: SessionRef, text: String) async throws -> MessageReceipt {
        let payload: [String: Any] = [
            "text": text,
            "expected_core": session.core,
        ]
        let body = try JSONSerialization.data(withJSONObject: payload)
        let req = request(
            "/api/agents/\(Self.segment(session.address))/\(session.createdMs)/messages",
            method: "POST",
            body: body,
            timeout: 60
        )
        return try await send(req, as: MessageReceipt.self)
    }

    /// Stops/ends a running helper session via `POST /api/agents/{address}/{created_ms}/end`.
    func stopHelper(_ session: SessionRef) async throws {
        let _: Empty = try await post(
            "/api/agents/\(Self.segment(session.address))/\(session.createdMs)/end",
            json: [String: String](),
            timeout: 20
        )
    }
}

// MARK: - MobileStore Helper Control Extensions

extension MobileStore {
    /// Looks up the latest helper record matching a transcript `SessionRef`.
    func helperRecord(for session: SessionRef) -> HelperList.Helper? {
        for list in helperLists.values where list.core == session.core {
            if let match = list.sessions.first(where: {
                $0.address == session.address && $0.createdMs == session.createdMs
            }) {
                return match
            }
        }
        return nil
    }

    /// True when the helper session is currently live on the server.
    func isHelperLive(_ session: SessionRef, in connection: UUID) -> Bool {
        guard connection == connectionID else { return false }
        if let record = helperRecord(for: session) {
            return record.isLive
        }
        if let workspace, workspace.core == session.core {
            return workspace.agents.contains {
                $0.address == session.address && $0.createdMs == session.createdMs && $0.state == "live"
            }
        }
        return false
    }

    /// True when the helper session is actively executing a turn.
    func isHelperWorking(_ session: SessionRef, in connection: UUID) -> Bool {
        guard connection == connectionID else { return false }
        if let record = helperRecord(for: session) {
            return record.isWorking
        }
        if let workspace, workspace.core == session.core {
            return workspace.agents.contains {
                $0.address == session.address
                    && $0.createdMs == session.createdMs
                    && $0.state == "live"
                    && ($0.status?.state == "working" || $0.status?.state == "running")
            }
        }
        return false
    }

    /// Active helper rows for a specific bot (live helpers + recent results).
    func activeHelpers(for bot: Bot, in connection: UUID) -> [HelperRow] {
        guard connection == connectionID, let list = helperLists[bot.id] else { return [] }
        return BotListModel.helperRows(list, now: .now)
    }

    /// Sends steering guidance if the helper is currently working (falling back to follow-up message
    /// if the turn finished right before the steer arrived), or a direct follow-up message if idle.
    func sendHelperInstruction(
        _ rawText: String,
        to session: SessionRef,
        in connection: UUID
    ) async throws -> HelperInstructionOutcome {
        let text = rawText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else {
            throw WorkspaceAPI.Failure.http(400, "Enter an instruction to send.")
        }
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        if isHelperWorking(session, in: connection) {
            do {
                let receipt = try await api.steerHelper(session, text: text)
                return receipt.queued == true ? .queued : .steered
            } catch WorkspaceAPI.Failure.http(409, _) {
                // Helper finished its active turn right before steer arrived; deliver as a follow-up message.
                let receipt = try await api.sendHelperFollowUp(session, text: text)
                return receipt.queued == true ? .queued : .sent
            }
        } else {
            let receipt = try await api.sendHelperFollowUp(session, text: text)
            return receipt.queued == true ? .queued : .sent
        }
    }

    /// Stops a running helper session and refreshes the workspace roster.
    func stopHelper(_ session: SessionRef, in connection: UUID) async throws {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        try await api.stopHelper(session)
        await refresh(in: connection)
    }
}

// MARK: - Helper Controls Bar (Steer / Follow-Up + Stop)

struct MobileHelperControlBar: View {
    @Environment(MobileStore.self) private var store

    let session: SessionRef
    let title: String
    let connection: UUID
    let onActionCompleted: () -> Void

    @State private var draft = ""
    @State private var box = ComposerBox()
    @State private var sending = false
    @State private var stopping = false
    @State private var stoppedLocally = false
    @State private var confirmingStop = false
    @State private var statusBanner: String?
    @State private var errorMessage: String?

    private var helperRecord: HelperList.Helper? {
        store.helperRecord(for: session)
    }

    private var isLive: Bool {
        !stoppedLocally && store.isHelperLive(session, in: connection)
    }

    private var isWorking: Bool {
        !stoppedLocally && store.isHelperWorking(session, in: connection)
    }

    private var trimmedDraft: String {
        draft.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        VStack(spacing: 8) {
            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle")
                    .font(.footnote)
                    .foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, alignment: .leading)
            } else if let statusBanner {
                Label(statusBanner, systemImage: "checkmark.circle.fill")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }

            if isLive {
                HStack(spacing: 8) {
                    Circle()
                        .fill(isWorking ? Color.green : Color.secondary)
                        .frame(width: 7, height: 7)
                    Text(isWorking ? L10n.tr("Working") : (helperRecord?.statusLine ?? "Live"))
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(isWorking ? .green : .secondary)
                    if let model = helperRecord?.modelLabel ?? helperRecord?.model, !model.isEmpty {
                        Text(verbatim: "· \(model)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    Spacer()
                    Button(role: .destructive) {
                        confirmingStop = true
                    } label: {
                        Label(stopping ? "Stopping…" : "Stop Helper", systemImage: "stop.circle.fill")
                            .font(.caption.weight(.semibold))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                    .disabled(stopping || sending)
                    .accessibilityIdentifier("helper.stopButton")
                }

                HStack(alignment: .bottom, spacing: 8) {
                    ComposerTextBox(
                        placeholder: isWorking ? String(localized: "Steer \(title)…") : String(localized: "Send follow-up to \(title)…"),
                        text: $draft,
                        lines: 1...4,
                        identifier: "helper.steerInput",
                        box: box
                    )
                    .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 18))
                    .disabled(stopping)

                    Button(action: sendInstruction) {
                        Image(systemName: sending ? "ellipsis.circle.fill" : "arrow.up.circle.fill")
                            .font(.system(size: 30))
                    }
                    .disabled(trimmedDraft.isEmpty || sending || stopping)
                    .accessibilityLabel(isWorking ? "Steer helper" : "Send follow-up")
                    .accessibilityIdentifier("helper.steerSend")
                }
            } else {
                HStack(spacing: 6) {
                    Image(systemName: "stop.circle")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text(stoppedLocally ? "Helper stopped." : (helperRecord?.statusLine ?? "Helper session ended."))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(.bar)
        .overlay(alignment: .top) { Divider() }
        .confirmationDialog(
            "Stop \(title)?",
            isPresented: $confirmingStop,
            titleVisibility: .visible
        ) {
            Button("Stop Helper", role: .destructive) {
                Task { await stopHelper() }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This ends the running helper session. Its saved transcript stays available.")
        }
    }

    /// Empties the box with the tap, so a second tap finds nothing to send. A refused instruction comes back into the
    /// box, before anything typed since.
    private func sendInstruction() {
        guard !sending else { return }
        if let settled = box.settle(), settled != draft { draft = settled }
        let written = draft
        let text = trimmedDraft
        guard !text.isEmpty else { return }
        sending = true
        errorMessage = nil
        statusBanner = nil
        box.clear(sent: written)
        draft = ""
        Task {
            defer { sending = false }
            do {
                let outcome = try await store.sendHelperInstruction(text, to: session, in: connection)
                statusBanner = outcome.confirmationText
                onActionCompleted()
            } catch {
                draft = trimmedDraft.isEmpty ? written : written + "\n" + draft
                errorMessage = error.localizedDescription
            }
        }
    }

    private func stopHelper() async {
        stopping = true
        errorMessage = nil
        statusBanner = nil
        defer { stopping = false }
        do {
            try await store.stopHelper(session, in: connection)
            stoppedLocally = true
            statusBanner = "Helper stopped."
            onActionCompleted()
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}

// MARK: - Active Helpers Strip & Sheet (Reachable Inside ChatView)

struct ChatActiveHelpersBanner: View {
    let helpers: [HelperRow]
    let openSheet: () -> Void

    private var workingCount: Int {
        helpers.filter(\.working).count
    }

    private var summary: String {
        if helpers.count == 1, let first = helpers.first {
            return "\(first.name) · \(first.state)"
        }
        if workingCount > 0 {
            return "\(helpers.count) helpers · \(workingCount) working"
        }
        return "\(helpers.count) helpers"
    }

    var body: some View {
        Button(action: openSheet) {
            HStack(spacing: 8) {
                Image(systemName: "terminal.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(workingCount > 0 ? .green : .secondary)
                Text(summary)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Spacer(minLength: 6)
                Text("Controls")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                Image(systemName: "chevron.right")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.tertiary)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 7)
            .background(.bar)
            .overlay(alignment: .bottom) { Divider() }
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Active helpers: \(summary)")
        .accessibilityIdentifier("chat.activeHelpersBanner")
    }
}

struct MobileActiveHelpersSheet: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    let bot: Bot
    let connection: UUID

    private var helpers: [HelperRow] {
        store.activeHelpers(for: bot, in: connection)
    }

    var body: some View {
        NavigationStack {
            List {
                if helpers.isEmpty {
                    EmptyDestination(
                        title: "No active helpers",
                        symbol: "terminal",
                        description: "When \(bot.name) delegates work to helper agents, they appear here."
                    )
                } else {
                    Section("Helper Sessions") {
                        ForEach(helpers) { helper in
                            if let session = helper.transcript {
                                NavigationLink {
                                    HelperTranscriptView(session: session, title: helper.name, connection: connection)
                                } label: {
                                    helperRowLabel(helper)
                                }
                            } else {
                                helperRowLabel(helper)
                            }
                        }
                    }
                }
            }
            .navigationTitle("\(bot.name)’s Helpers")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
            .refreshable {
                await store.refresh(in: connection)
            }
        }
    }

    private func helperRowLabel(_ helper: HelperRow) -> some View {
        HStack(spacing: 10) {
            Image(systemName: "terminal")
                .foregroundStyle(helper.working ? .green : .secondary)
            VStack(alignment: .leading, spacing: 2) {
                Text(helper.name)
                    .font(.headline)
                    .lineLimit(1)
                HStack(spacing: 5) {
                    if helper.working {
                        Circle().fill(.green).frame(width: 6, height: 6)
                    }
                    Text([helper.state, helper.model].filter { !$0.isEmpty }.joined(separator: " · "))
                        .font(.caption)
                        .foregroundStyle(helper.working ? AnyShapeStyle(.green) : AnyShapeStyle(.secondary))
                        .lineLimit(1)
                }
            }
        }
    }
}

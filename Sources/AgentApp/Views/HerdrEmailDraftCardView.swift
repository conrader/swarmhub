import SwiftUI

struct HerdrEmailDraftCardView: View {
    let serverID: String
    let journalID: Int64
    var session: HerdrEmailDraft.Session? = nil
    var initialState: HerdrEmailDraft.State? = nil

    var body: some View {
        StoreAware { relay in
            HerdrEmailDraftCardBody(
                store: relay.store,
                cache: relay.store.emailDraftCache,
                serverID: serverID,
                journalID: journalID,
                initialSession: session,
                initialState: initialState
            )
        }
    }
}

private enum EmailDraftActionInFlight: Equatable {
    case sending
    case dismissing
}

private struct HerdrEmailDraftCardBody: View {
    let store: AppStore
    @ObservedObject var cache: HerdrEmailDraftCache
    let serverID: String
    let journalID: Int64
    let initialSession: HerdrEmailDraft.Session?
    let initialState: HerdrEmailDraft.State?

    @State private var resolvedSession: HerdrEmailDraft.Session?
    @State private var suggestion: HerdrEmailDraft.Suggestion?
    @State private var selectedAccountID = ""
    @State private var loading = false
    @State private var acting: EmailDraftActionInFlight?
    @State private var statusText: String?
    @State private var errorMessage: String?
    @State private var showingEditSheet = false
    @State private var bodyExpanded = false
    @State private var reloadToken = 0

    private var server: HerdrServer? { store.herdrServer(id: serverID) }

    private var activeSuggestion: HerdrEmailDraft.Suggestion? {
        if let cached = cache.entry(serverID: serverID, message: journalID)?.suggestion {
            if let local = suggestion, local.revision > cached.revision { return local }
            return cached
        }
        return suggestion
    }

    private var activeSession: HerdrEmailDraft.Session? {
        resolvedSession ?? cache.entry(serverID: serverID, message: journalID)?.session ?? initialSession
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if loading && activeSuggestion == nil {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text("Loading email draft…").font(.caption).foregroundStyle(.secondary)
                }
            } else if let current = activeSuggestion {
                cardContent(current)
            } else if let statusText {
                Text(statusText).font(.caption).foregroundStyle(.secondary)
            } else if let errorMessage {
                HStack(spacing: 8) {
                    Text(errorMessage).font(.caption).foregroundStyle(AppColor.caution)
                    Button("Retry") { reloadToken += 1 }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                }
            } else if let initialState {
                HStack(spacing: 6) {
                    Image(systemName: "envelope").foregroundStyle(.secondary)
                    Text("Email draft").font(.callout.weight(.semibold))
                    Spacer(minLength: 0)
                    EmailDraftStatusBadge(state: initialState, text: initialState.badgeLabel)
                }
            }
        }
        .padding(10)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(AppColor.separator, lineWidth: 1))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("chat.emailDraft")
        .task(id: reloadToken) {
            await loadDraft()
        }
        .sheet(isPresented: $showingEditSheet) {
            if let current = activeSuggestion, let session = activeSession, let server {
                HerdrEmailDraftEditSheet(
                    store: store,
                    server: server,
                    session: session,
                    message: journalID,
                    suggestion: current,
                    initialAccountID: selectedAccountID
                ) { updated in
                    applyUpdated(updated, session: session)
                } onRefresh: {
                    await refreshDraft(session: session)
                }
            }
        }
    }

    @ViewBuilder private func cardContent(_ current: HerdrEmailDraft.Suggestion) -> some View {
        HStack(spacing: 6) {
            Image(systemName: iconName(for: current.state))
                .foregroundStyle(iconColor(for: current.state))
            Text("Email draft").font(.callout.weight(.semibold))
            Spacer(minLength: 0)
            EmailDraftStatusBadge(state: current.state, text: current.statusBadgeText)
        }

        if current.state == .dismissed {
            Text("This email draft was dismissed.")
                .font(.caption)
                .foregroundStyle(.secondary)
        } else {
            if current.state.isActionable {
                fromRow(accounts: current.gmailAccounts)
            }
            if let draft = current.draft {
                EmailDraftFieldsView(
                    to: draft.to,
                    subject: draft.subject,
                    bodyText: draft.body,
                    expanded: $bodyExpanded
                )
            }
            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }
            actionFooter(for: current)
        }
    }

    @ViewBuilder private func fromRow(accounts: [HerdrEmailDraft.Account]) -> some View {
        HStack(spacing: 6) {
            Text("From")
                .font(.caption.weight(.medium))
                .foregroundStyle(AppColor.secondaryText)
                .frame(width: 48, alignment: .leading)
            if accounts.count > 1 {
                Picker("From", selection: $selectedAccountID) {
                    ForEach(accounts) { account in
                        Text(account.displayName).tag(account.id)
                    }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .controlSize(.small)
                .disabled(acting != nil)
            } else if let account = accounts.first {
                Text(account.displayName)
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2)
                    .background(AppColor.separator.opacity(0.45), in: Capsule())
                    .foregroundStyle(.primary)
            } else {
                Label("Connect Gmail to send", systemImage: "exclamationmark.circle")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }
            Spacer(minLength: 0)
        }
    }

    @ViewBuilder private func actionFooter(for current: HerdrEmailDraft.Suggestion) -> some View {
        switch current.state {
        case .suggested, .reviewed:
            HStack(spacing: 8) {
                Button {
                    Task { await sendDirectly(current) }
                } label: {
                    if acting == .sending {
                        HStack(spacing: 4) {
                            ProgressView().controlSize(.small)
                            Text("Sending…")
                        }
                    } else {
                        Text("Send")
                    }
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .disabled(acting != nil || current.gmailAccounts.isEmpty || activeSession == nil)

                Button("Edit & Send") {
                    syncAccountSelection(from: current)
                    showingEditSheet = true
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .disabled(acting != nil || activeSession == nil)

                Button {
                    Task { await dismissDraft(current) }
                } label: {
                    if acting == .dismissing {
                        ProgressView().controlSize(.small)
                    } else {
                        Text("Dismiss")
                    }
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(acting != nil || activeSession == nil)
            }
        case .sending:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Sending via Gmail…").font(.caption).foregroundStyle(.secondary)
                Spacer(minLength: 0)
                Button("Refresh") { reloadToken += 1 }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        case .uncertain:
            HStack(spacing: 8) {
                Text("Delivery could not be confirmed. Check Gmail Sent before resending.")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
                Spacer(minLength: 0)
                Button("Refresh") { reloadToken += 1 }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        case .sent, .dismissed:
            EmptyView()
        }
    }

    private func iconName(for state: HerdrEmailDraft.State) -> String {
        switch state {
        case .suggested, .reviewed: "envelope"
        case .sending: "paperplane"
        case .sent: "checkmark.circle.fill"
        case .uncertain: "exclamationmark.triangle.fill"
        case .dismissed: "xmark.circle"
        }
    }

    private func iconColor(for state: HerdrEmailDraft.State) -> Color {
        switch state {
        case .suggested, .reviewed, .sending: Color.accentColor
        case .sent: AppColor.good
        case .uncertain: AppColor.caution
        case .dismissed: AppColor.secondaryText
        }
    }

    private func syncAccountSelection(from loaded: HerdrEmailDraft.Suggestion) {
        if !selectedAccountID.isEmpty, loaded.gmailAccounts.contains(where: { $0.id == selectedAccountID }) {
            return
        }
        selectedAccountID = loaded.preferredAccountID ?? ""
    }

    private func applyUpdated(_ updated: HerdrEmailDraft.Suggestion, session: HerdrEmailDraft.Session) {
        let previousRevision = activeSuggestion?.revision
        resolvedSession = session
        suggestion = updated
        errorMessage = nil
        syncAccountSelection(from: updated)
        cache.store(serverID: serverID, message: journalID, session: session, suggestion: updated)
        if !updated.state.isActionable {
            if let previousRevision {
                store.markEmailDraftResolved(serverID: serverID, message: journalID, revision: previousRevision)
            }
            store.markEmailDraftResolved(serverID: serverID, message: journalID, revision: updated.revision)
        }
    }

    private func loadDraft() async {
        errorMessage = nil
        statusText = nil
        if let cached = cache.entry(serverID: serverID, message: journalID) {
            resolvedSession = cached.session
            suggestion = cached.suggestion
            syncAccountSelection(from: cached.suggestion)
            if reloadToken == 0,
               initialState == nil || cached.suggestion.state == initialState || !cached.suggestion.state.isActionable {
                return
            }
        }
        guard let server else {
            statusText = "Email draft (server unavailable)."
            return
        }
        loading = true
        defer { loading = false }
        do {
            if let session = activeSession {
                let client = try store.herdrClient(for: server)
                let loaded = try await client.emailDraft(session: session, message: journalID)
                applyUpdated(loaded, session: session)
            } else if let found = try await store.resolveEmailDraftSession(server: server, message: journalID) {
                applyUpdated(found.suggestion, session: found.session)
            } else {
                statusText = "Email draft is no longer available on this workspace."
            }
        } catch HerdrClient.Failure.http(404, _) {
            statusText = "Update this workspace server to review email drafts inline."
        } catch is CancellationError {
            return
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func refreshDraft(session: HerdrEmailDraft.Session) async {
        guard let server else { return }
        do {
            let client = try store.herdrClient(for: server)
            let loaded = try await client.emailDraft(session: session, message: journalID)
            applyUpdated(loaded, session: session)
        } catch {
            // Keep existing inline error if refresh fails.
        }
    }

    private func sendDirectly(_ current: HerdrEmailDraft.Suggestion) async {
        guard let server, let session = activeSession else { return }
        acting = .sending
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let chosenAccount = selectedAccountID.isEmpty ? current.preferredAccountID : selectedAccountID
            let updated = try await client.sendEmailDraft(
                session: session,
                message: journalID,
                revision: current.revision,
                accountId: chosenAccount
            )
            applyUpdated(updated, session: session)
        } catch {
            errorMessage = error.localizedDescription
            await refreshDraft(session: session)
        }
    }

    private func dismissDraft(_ current: HerdrEmailDraft.Suggestion) async {
        guard let server, let session = activeSession else { return }
        acting = .dismissing
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let updated = try await client.dismissEmailDraft(
                session: session,
                message: journalID,
                revision: current.revision
            )
            applyUpdated(updated, session: session)
        } catch {
            errorMessage = error.localizedDescription
            await refreshDraft(session: session)
        }
    }
}

struct EmailDraftStatusBadge: View {
    let state: HerdrEmailDraft.State
    let text: String

    private var foreground: Color {
        switch state {
        case .suggested, .reviewed: Color.accentColor
        case .sending: AppColor.secondaryText
        case .sent: AppColor.good
        case .uncertain: AppColor.caution
        case .dismissed: AppColor.secondaryText
        }
    }

    private var background: Color {
        switch state {
        case .suggested, .reviewed: Color.accentColor.opacity(0.14)
        case .sending: AppColor.separator.opacity(0.45)
        case .sent: AppColor.good.opacity(0.14)
        case .uncertain: AppColor.caution.opacity(0.16)
        case .dismissed: AppColor.separator.opacity(0.4)
        }
    }

    var body: some View {
        Text(text)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(background, in: Capsule())
            .foregroundStyle(foreground)
            .lineLimit(1)
    }
}

private struct EmailDraftFieldsView: View {
    let to: String
    let subject: String
    let bodyText: String
    @Binding var expanded: Bool

    private var isLongBody: Bool {
        bodyText.count > 280 || bodyText.components(separatedBy: .newlines).count > 6
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if !to.isEmpty {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text("To")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 48, alignment: .leading)
                    Text(verbatim: to)
                        .font(.callout)
                        .textSelection(.enabled)
                        .lineLimit(2)
                }
            }
            if !subject.isEmpty {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text("Subject")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 48, alignment: .leading)
                    Text(verbatim: subject)
                        .font(.callout.weight(.medium))
                        .textSelection(.enabled)
                        .lineLimit(2)
                }
            }
            if !bodyText.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(verbatim: bodyText)
                        .font(.callout)
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                        .lineLimit(expanded ? nil : 6)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if isLongBody {
                        Button(expanded ? "Show less" : "Show full message") {
                            expanded.toggle()
                        }
                        .buttonStyle(.link)
                        .font(.caption)
                    }
                }
                .padding(8)
                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(AppColor.separator.opacity(0.6), lineWidth: 0.75))
            }
        }
    }
}

struct HerdrEmailDraftEditSheet: View {
    let store: AppStore
    let server: HerdrServer
    let session: HerdrEmailDraft.Session
    let message: Int64
    let suggestion: HerdrEmailDraft.Suggestion
    let onSent: (HerdrEmailDraft.Suggestion) -> Void
    let onRefresh: () async -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var selectedAccountID: String
    @State private var toText: String
    @State private var subjectText: String
    @State private var bodyText: String
    @State private var currentRevision: Int64
    @State private var accounts: [HerdrEmailDraft.Account]
    @State private var sending = false
    @State private var errorMessage: String?
    @FocusState private var bodyFocused: Bool

    init(
        store: AppStore,
        server: HerdrServer,
        session: HerdrEmailDraft.Session,
        message: Int64,
        suggestion: HerdrEmailDraft.Suggestion,
        initialAccountID: String = "",
        onSent: @escaping (HerdrEmailDraft.Suggestion) -> Void,
        onRefresh: @escaping () async -> Void
    ) {
        self.store = store
        self.server = server
        self.session = session
        self.message = message
        self.suggestion = suggestion
        self.onSent = onSent
        self.onRefresh = onRefresh
        let fallbackAccount = suggestion.preferredAccountID ?? ""
        let resolvedInitial = suggestion.gmailAccounts.contains(where: { $0.id == initialAccountID })
            ? initialAccountID : fallbackAccount
        _selectedAccountID = State(initialValue: resolvedInitial)
        _toText = State(initialValue: suggestion.draft?.to ?? "")
        _subjectText = State(initialValue: suggestion.draft?.subject ?? "")
        _bodyText = State(initialValue: suggestion.draft?.body ?? "")
        _currentRevision = State(initialValue: suggestion.revision)
        _accounts = State(initialValue: suggestion.gmailAccounts)
    }

    private var recipients: [String] {
        HerdrEmailDraft.parseRecipients(toText)
    }

    private var canSubmit: Bool {
        !sending
            && !accounts.isEmpty
            && !recipients.isEmpty
            && !subjectText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !bodyText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Label("Edit & Send Email", systemImage: "envelope.badge")
                    .font(.headline)
                Spacer()
            }

            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Text("From")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 58, alignment: .leading)
                    if accounts.count > 1 {
                        Picker("From", selection: $selectedAccountID) {
                            ForEach(accounts) { account in
                                Text(account.displayName).tag(account.id)
                            }
                        }
                        .labelsHidden()
                        .pickerStyle(.menu)
                        .disabled(sending)
                    } else if let account = accounts.first {
                        Text(account.displayName)
                            .font(.callout.weight(.medium))
                            .padding(.horizontal, 9)
                            .padding(.vertical, 3)
                            .background(AppColor.separator.opacity(0.45), in: Capsule())
                    } else {
                        Label("Connect Gmail to send", systemImage: "exclamationmark.circle")
                            .font(.callout)
                            .foregroundStyle(AppColor.caution)
                    }
                    Spacer(minLength: 0)
                }

                HStack(spacing: 8) {
                    Text("To")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 58, alignment: .leading)
                    TextField("recipient@example.com, other@example.com", text: $toText)
                        .textFieldStyle(.roundedBorder)
                        .disabled(sending)
                }

                HStack(spacing: 8) {
                    Text("Subject")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 58, alignment: .leading)
                    TextField("Subject", text: $subjectText)
                        .textFieldStyle(.roundedBorder)
                        .disabled(sending)
                }

                VStack(alignment: .leading, spacing: 4) {
                    Text("Body")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                    TextEditor(text: $bodyText)
                        .focused($bodyFocused)
                        .font(.callout)
                        .scrollContentBackground(.hidden)
                        .padding(6)
                        .disabled(sending)
                        .frame(minHeight: 160, maxHeight: 280)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .editorOutline(focused: bodyFocused, corner: 8)
                }
            }

            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .buttonStyle(.appleSecondary)
                    .keyboardShortcut(.cancelAction)
                    .disabled(sending)
                Button {
                    Task { await submitSend() }
                } label: {
                    if sending {
                        HStack(spacing: 5) {
                            ProgressView().controlSize(.small)
                            Text("Sending…")
                        }
                    } else {
                        Text("Send")
                    }
                }
                .buttonStyle(.appleProminent)
                .disabled(!canSubmit)
            }
        }
        .padding(18)
        .frame(minWidth: 480, idealWidth: 540, minHeight: 400)
        .accessibilityIdentifier("emailDraft.editSheet")
    }

    private func submitSend() async {
        sending = true
        errorMessage = nil
        defer { sending = false }
        do {
            let client = try store.herdrClient(for: server)
            let chosenAccount = selectedAccountID.isEmpty ? accounts.first?.id : selectedAccountID
            let updated = try await client.sendEmailDraft(
                session: session,
                message: message,
                revision: currentRevision,
                accountId: chosenAccount,
                to: recipients,
                subject: subjectText.trimmingCharacters(in: .whitespacesAndNewlines),
                body: bodyText
            )
            onSent(updated)
            dismiss()
        } catch {
            errorMessage = error.localizedDescription
            await onRefresh()
            if let latest = store.emailDraftCache.entry(serverID: server.id, message: message)?.suggestion {
                currentRevision = latest.revision
                accounts = latest.gmailAccounts
                if !latest.state.isActionable {
                    onSent(latest)
                    dismiss()
                }
            }
        }
    }
}

/// Interactive pending email draft card shown inside Needs Attention alongside choices and approvals.
struct WorkspacePendingEmailDraftCard: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let draft: HerdrEmailDraft.Pending
    let openBotChat: ((Bot) -> Void)?

    @State private var selectedAccountID = ""
    @State private var acting: EmailDraftActionInFlight?
    @State private var errorMessage: String?
    @State private var showingEditSheet = false
    @State private var bodyExpanded = false

    private var bot: Bot? {
        store.bots.first {
            $0.id == UUID(uuidString: draft.botId) && $0.backend == .herdr && store.herdrServer(for: $0) == server
        }
    }

    private var effectiveAccountID: String {
        if !selectedAccountID.isEmpty, draft.gmailAccounts.contains(where: { $0.id == selectedAccountID }) {
            return selectedAccountID
        }
        return draft.gmailAccounts.first?.id ?? ""
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if let bot {
                    BotAvatar(bot: bot, size: 22)
                } else {
                    Image(systemName: "envelope")
                        .foregroundStyle(Color.accentColor)
                }
                Text(verbatim: bot?.name ?? draft.botName)
                    .font(.callout.weight(.semibold))
                EmailDraftStatusBadge(state: draft.state, text: draft.state.badgeLabel)
                Spacer(minLength: 4)
                if let bot, let openBotChat {
                    Button("Open chat") { openBotChat(bot) }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                }
            }

            HStack(spacing: 6) {
                Text("From")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(AppColor.secondaryText)
                    .frame(width: 48, alignment: .leading)
                if draft.gmailAccounts.count > 1 {
                    Picker("From", selection: Binding(
                        get: { effectiveAccountID },
                        set: { selectedAccountID = $0 }
                    )) {
                        ForEach(draft.gmailAccounts) { account in
                            Text(account.displayName).tag(account.id)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .controlSize(.small)
                    .disabled(acting != nil)
                } else if let account = draft.gmailAccounts.first {
                    Text(account.displayName)
                        .font(.caption.weight(.medium))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2)
                        .background(AppColor.separator.opacity(0.45), in: Capsule())
                } else {
                    Label("Connect Gmail to send", systemImage: "exclamationmark.circle")
                        .font(.caption)
                        .foregroundStyle(AppColor.caution)
                }
                Spacer(minLength: 0)
            }

            EmailDraftFieldsView(
                to: draft.toCSV,
                subject: draft.subject,
                bodyText: bodyExpanded ? draft.body : (draft.bodyPreview.isEmpty ? draft.body : draft.bodyPreview),
                expanded: $bodyExpanded
            )

            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }

            HStack(spacing: 8) {
                Button {
                    Task { await sendDirectly() }
                } label: {
                    if acting == .sending {
                        HStack(spacing: 4) {
                            ProgressView().controlSize(.small)
                            Text("Sending…")
                        }
                    } else {
                        Text("Send")
                    }
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .disabled(acting != nil || draft.gmailAccounts.isEmpty)

                Button("Edit & Send") {
                    showingEditSheet = true
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .disabled(acting != nil)

                Button {
                    Task { await dismissDraft() }
                } label: {
                    if acting == .dismissing {
                        ProgressView().controlSize(.small)
                    } else {
                        Text("Dismiss")
                    }
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(acting != nil)
            }
        }
        .modifier(PendingEmailCardSurface(bot: bot))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("workspace.attention.emailDraft")
        .sheet(isPresented: $showingEditSheet) {
            HerdrEmailDraftEditSheet(
                store: store,
                server: server,
                session: draft.session,
                message: draft.message,
                suggestion: draft.asSuggestion,
                initialAccountID: effectiveAccountID
            ) { updated in
                recordOutcome(updated)
            } onRefresh: {
                await refreshFromServer()
            }
        }
    }

    private func recordOutcome(_ updated: HerdrEmailDraft.Suggestion) {
        store.emailDraftCache.store(
            serverID: server.id,
            message: draft.message,
            session: draft.session,
            suggestion: updated
        )
        if !updated.state.isActionable {
            store.markEmailDraftResolved(serverID: server.id, message: draft.message, revision: draft.revision)
            store.markEmailDraftResolved(serverID: server.id, message: draft.message, revision: updated.revision)
        }
    }

    private func refreshFromServer() async {
        do {
            let client = try store.herdrClient(for: server)
            let latest = try await client.emailDraft(session: draft.session, message: draft.message)
            recordOutcome(latest)
        } catch {
            // Keep existing inline error if refresh fails.
        }
    }

    private func sendDirectly() async {
        acting = .sending
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let account = effectiveAccountID.isEmpty ? nil : effectiveAccountID
            let updated = try await client.sendEmailDraft(
                session: draft.session,
                message: draft.message,
                revision: draft.revision,
                accountId: account
            )
            recordOutcome(updated)
        } catch {
            errorMessage = error.localizedDescription
            await refreshFromServer()
        }
    }

    private func dismissDraft() async {
        acting = .dismissing
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let updated = try await client.dismissEmailDraft(
                session: draft.session,
                message: draft.message,
                revision: draft.revision
            )
            recordOutcome(updated)
        } catch {
            errorMessage = error.localizedDescription
            await refreshFromServer()
        }
    }
}

private struct PendingEmailCardSurface: ViewModifier {
    let bot: Bot?

    func body(content: Content) -> some View {
        if let bot {
            content.reviewCard(inInbox: true, tint: bot.colours)
        } else {
            let shape = RoundedRectangle(cornerRadius: 8, style: .continuous)
            content
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(12)
                .background(AppColor.card)
                .overlay { shape.strokeBorder(AppColor.separator) }
                .clipShape(shape)
                .padding(.vertical, 3)
        }
    }
}

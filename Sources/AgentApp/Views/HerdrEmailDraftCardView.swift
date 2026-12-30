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
    case saving
    case dismissing

    init(_ action: EmailDraftGmailAction) {
        self = action == .send ? .sending : .saving
    }
}

/// Save as draft in Gmail and Send, each on only when the chosen account allows it.
private struct EmailDraftGmailButtons: View {
    let account: HerdrEmailDraft.Account?
    let acting: EmailDraftActionInFlight?
    var saveEnabled = true
    var sendEnabled = true
    let run: (EmailDraftGmailAction) -> Void

    var body: some View {
        button(.saveDraft, title: "Save as draft in Gmail", busy: "Saving…", enabled: saveEnabled)
            .buttonStyle(.appleSecondary)
        button(.send, title: "Send", busy: "Sending…", enabled: sendEnabled)
            .buttonStyle(.appleProminent)
    }

    private func button(_ action: EmailDraftGmailAction, title: String, busy: String, enabled: Bool) -> some View {
        Button {
            run(action)
        } label: {
            if acting == EmailDraftActionInFlight(action) {
                HStack(spacing: 4) {
                    ProgressView().controlSize(.small)
                    Text(busy)
                }
            } else {
                Text(title)
            }
        }
        .disabled(acting != nil || !enabled || account?.allows(action) != true)
        .help(account?.blockedReason(for: action) ?? "")
    }
}

/// Says why one of the Gmail buttons is off.
private struct EmailDraftBlockedReason: View {
    let account: HerdrEmailDraft.Account?

    var body: some View {
        if let reason = account?.blockedReason {
            Text(reason).font(.caption).foregroundStyle(.secondary)
        }
    }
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
    @State private var hasExplicitAccountSelection = false
    @State private var loading = false
    @State private var acting: EmailDraftActionInFlight?
    @State private var statusText: String?
    @State private var errorMessage: String?
    @State private var showingEditSheet = false
    @State private var bodyExpanded = false
    @State private var reloadToken = 0

    private var server: HerdrServer? { store.herdrServer(id: serverID) }

    private var activeSession: HerdrEmailDraft.Session? {
        resolvedSession ?? initialSession
    }

    private var cachedEntry: HerdrEmailDraftCache.Entry? {
        guard let session = activeSession else { return nil }
        return cache.entry(serverID: serverID, session: session, message: journalID)
    }

    private var activeSuggestion: HerdrEmailDraft.Suggestion? {
        if let cached = cachedEntry?.suggestion {
            if let local = suggestion, local.revision > cached.revision { return local }
            return cached
        }
        return suggestion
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
                    initialAccountID: effectiveAccountID(for: current)
                ) { updated in
                    applyUpdated(updated, session: session)
                } onRefresh: {
                    await refreshDraft(session: session, clearError: false)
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
                fromRow(for: current)
            }
            if let draft = current.draft {
                EmailDraftFieldsView(
                    to: draft.to,
                    subject: draft.subject,
                    bodyText: draft.body,
                    draft: draft,
                    expanded: $bodyExpanded
                )
            }
            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }
            if current.state.isActionable {
                EmailDraftBlockedReason(account: current.gmailAccounts.first { $0.id == effectiveAccountID(for: current) })
            }
            actionFooter(for: current)
        }
    }

    @ViewBuilder private func fromRow(for current: HerdrEmailDraft.Suggestion) -> some View {
        let accounts = current.gmailAccounts
        HStack(spacing: 6) {
            Text("From")
                .font(.caption.weight(.medium))
                .foregroundStyle(AppColor.secondaryText)
                .frame(width: 48, alignment: .leading)
            if accounts.count > 1 {
                Picker("From", selection: Binding(
                    get: { effectiveAccountID(for: current) },
                    set: {
                        selectedAccountID = $0
                        hasExplicitAccountSelection = true
                    }
                )) {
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
                EmailDraftGmailButtons(
                    account: current.gmailAccounts.first { $0.id == effectiveAccountID(for: current) },
                    acting: acting,
                    saveEnabled: activeSession != nil,
                    sendEnabled: activeSession != nil
                ) { action in
                    Task { await perform(action, on: current) }
                }
                .controlSize(.small)

                Button("Edit") {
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
        case .saving:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Saving in Gmail…").font(.caption).foregroundStyle(.secondary)
                Spacer(minLength: 0)
                Button("Refresh") { reloadToken += 1 }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        case .sent, .savedDraft, .dismissed:
            EmptyView()
        }
    }

    private func iconName(for state: HerdrEmailDraft.State) -> String {
        switch state {
        case .suggested, .reviewed: "envelope"
        case .sending: "paperplane"
        case .saving: "tray.and.arrow.down"
        case .sent, .savedDraft: "checkmark.circle.fill"
        case .uncertain: "exclamationmark.triangle.fill"
        case .dismissed: "xmark.circle"
        }
    }

    private func iconColor(for state: HerdrEmailDraft.State) -> Color {
        switch state {
        case .suggested, .reviewed, .sending, .saving: Color.accentColor
        case .sent, .savedDraft: AppColor.good
        case .uncertain: AppColor.caution
        case .dismissed: AppColor.secondaryText
        }
    }

    private func effectiveAccountID(for current: HerdrEmailDraft.Suggestion) -> String {
        if hasExplicitAccountSelection {
            return current.validatedAccountID(selectedAccountID) ?? ""
        }
        return current.preferredAccountID ?? ""
    }

    private func syncAccountSelection(from loaded: HerdrEmailDraft.Suggestion) {
        if hasExplicitAccountSelection,
           !selectedAccountID.isEmpty,
           loaded.gmailAccounts.contains(where: { $0.id == selectedAccountID }) {
            return
        }
        hasExplicitAccountSelection = false
        selectedAccountID = loaded.preferredAccountID ?? ""
    }

    private func applyUpdated(
        _ updated: HerdrEmailDraft.Suggestion,
        session: HerdrEmailDraft.Session,
        clearError: Bool = true,
        isFullSuggestion: Bool = true
    ) {
        let previousRevision = activeSuggestion?.revision
        resolvedSession = session
        suggestion = updated
        if clearError || !updated.state.isActionable {
            errorMessage = nil
        }
        syncAccountSelection(from: updated)
        cache.store(
            serverID: serverID,
            message: journalID,
            session: session,
            suggestion: updated,
            isFullSuggestion: isFullSuggestion
        )
        if updated.state.isResolved {
            if let previousRevision {
                store.markEmailDraftResolved(serverID: serverID, session: session, message: journalID, revision: previousRevision)
            }
            store.markEmailDraftResolved(serverID: serverID, session: session, message: journalID, revision: updated.revision)
        }
    }

    private func loadDraft() async {
        errorMessage = nil
        statusText = nil
        if let session = activeSession,
           let cached = cache.entry(serverID: serverID, session: session, message: journalID) {
            resolvedSession = session
            suggestion = cached.suggestion
            syncAccountSelection(from: cached.suggestion)
            if reloadToken == 0,
               cached.isFullSuggestion,
               initialState == nil || cached.suggestion.state == initialState || cached.suggestion.state.isResolved {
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
                applyUpdated(found.suggestion, session: found.session, isFullSuggestion: found.isFullSuggestion)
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

    private func refreshDraft(session: HerdrEmailDraft.Session, clearError: Bool = true) async {
        guard let server else { return }
        do {
            let client = try store.herdrClient(for: server)
            let loaded = try await client.emailDraft(session: session, message: journalID)
            applyUpdated(loaded, session: session, clearError: clearError)
        } catch {
            // Keep existing inline error if refresh fails.
        }
    }

    private func perform(_ action: EmailDraftGmailAction, on current: HerdrEmailDraft.Suggestion) async {
        guard let server, let session = activeSession else { return }
        acting = EmailDraftActionInFlight(action)
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let resolvedAccount = effectiveAccountID(for: current)
            let chosenAccount = resolvedAccount.isEmpty ? nil : resolvedAccount
            let updated = try await client.sendEmailDraft(
                session: session,
                message: journalID,
                revision: current.revision,
                accountId: chosenAccount,
                copies: current.draft?.shownCopies,
                action: action
            )
            applyUpdated(updated, session: session)
        } catch {
            errorMessage = error.localizedDescription
            await refreshDraft(session: session, clearError: false)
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
            await refreshDraft(session: session, clearError: false)
        }
    }
}

struct EmailDraftStatusBadge: View {
    let state: HerdrEmailDraft.State
    let text: String

    private var foreground: Color {
        switch state {
        case .suggested, .reviewed: Color.accentColor
        case .sending, .saving: AppColor.secondaryText
        case .sent, .savedDraft: AppColor.good
        case .uncertain: AppColor.caution
        case .dismissed: AppColor.secondaryText
        }
    }

    private var background: Color {
        switch state {
        case .suggested, .reviewed: Color.accentColor.opacity(0.14)
        case .sending, .saving: AppColor.separator.opacity(0.45)
        case .sent, .savedDraft: AppColor.good.opacity(0.14)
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

struct EmailDraftFieldsView: View {
    let to: String
    let subject: String
    let bodyText: String
    var previewText: String? = nil
    var draft: HerdrEmailDraft.Draft? = nil
    @Binding var expanded: Bool

    struct ExtraRow: Identifiable, Equatable {
        let label: String
        let value: String
        var id: String { label }
    }

    /// Copies and the thread come from the bot, so the person must see them before pressing a button.
    static func extraRows(_ draft: HerdrEmailDraft.Draft?) -> [ExtraRow] {
        guard let draft else { return [] }
        var rows: [ExtraRow] = []
        if let cc = draft.cc, !cc.isEmpty { rows.append(ExtraRow(label: "Cc", value: cc)) }
        if let bcc = draft.bcc, !bcc.isEmpty { rows.append(ExtraRow(label: "Bcc", value: bcc)) }
        if draft.isReply { rows.append(ExtraRow(label: "Reply", value: "Stays in its email thread")) }
        return rows
    }

    private var collapsedBodyText: String {
        if let previewText, !previewText.isEmpty {
            return previewText
        }
        return bodyText
    }

    private var displayedBodyText: String {
        expanded ? bodyText : collapsedBodyText
    }

    private var canExpand: Bool {
        Self.canExpandBody(bodyText: bodyText, previewText: previewText)
    }

    static func canExpandBody(bodyText: String, previewText: String? = nil) -> Bool {
        if let previewText, !previewText.isEmpty, previewText != bodyText {
            return true
        }
        return bodyText.count > 280 || bodyText.components(separatedBy: .newlines).count > 6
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
            ForEach(Self.extraRows(draft)) { row in
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(row.label)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 48, alignment: .leading)
                    Text(verbatim: row.value)
                        .font(.callout)
                        .textSelection(.enabled)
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
            if !displayedBodyText.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(verbatim: displayedBodyText)
                        .font(.callout)
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                        .lineLimit(expanded ? nil : 6)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if canExpand {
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
    @State private var currentState: HerdrEmailDraft.State
    @State private var accounts: [HerdrEmailDraft.Account]
    @State private var preferredFrom: String?
    @State private var preferredAccountId: String?
    @State private var draftFrom: String?
    @State private var verifiedFrom: String?
    @State private var acting: EmailDraftActionInFlight?
    @State private var refreshing = false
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
        let resolvedInitial = suggestion.validatedAccountID(initialAccountID) ?? ""
        _selectedAccountID = State(initialValue: resolvedInitial)
        _toText = State(initialValue: suggestion.draft?.to ?? "")
        _subjectText = State(initialValue: suggestion.draft?.subject ?? "")
        _bodyText = State(initialValue: suggestion.draft?.body ?? "")
        _currentRevision = State(initialValue: suggestion.revision)
        _currentState = State(initialValue: suggestion.state)
        _accounts = State(initialValue: suggestion.gmailAccounts)
        _preferredFrom = State(initialValue: suggestion.preferredFrom)
        _preferredAccountId = State(initialValue: suggestion.preferredAccountId)
        _draftFrom = State(initialValue: suggestion.draft?.from)
        _verifiedFrom = State(initialValue: suggestion.verifiedFrom)
    }

    private var recipients: [String] {
        HerdrEmailDraft.parseRecipients(toText)
    }

    private var effectiveAccountID: String {
        if !selectedAccountID.isEmpty, accounts.contains(where: { $0.id == selectedAccountID }) {
            return selectedAccountID
        }
        return accounts.preferredAccountID(
            preferredAccountId: preferredAccountId,
            preferredFrom: preferredFrom,
            draftFrom: draftFrom,
            verifiedFrom: verifiedFrom
        ) ?? ""
    }

    private var selectedAccount: HerdrEmailDraft.Account? {
        accounts.first { $0.id == effectiveAccountID }
    }

    private var inputsDisabled: Bool {
        acting != nil || !currentState.isActionable
    }

    private var hasBody: Bool {
        !bodyText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    /// A draft may still lack its recipients or subject. A sent email may not.
    private var canSend: Bool {
        hasBody && !recipients.isEmpty && !subjectText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Label("Edit Email", systemImage: "envelope.badge")
                    .font(.headline)
                Spacer()
                if !currentState.isActionable {
                    EmailDraftStatusBadge(state: currentState, text: currentState.badgeLabel)
                }
            }

            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Text("From")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 58, alignment: .leading)
                    if accounts.count > 1 {
                        Picker("From", selection: Binding(
                            get: { effectiveAccountID },
                            set: { selectedAccountID = $0 }
                        )) {
                            ForEach(accounts) { account in
                                Text(account.displayName).tag(account.id)
                            }
                        }
                        .labelsHidden()
                        .pickerStyle(.menu)
                        .disabled(inputsDisabled)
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
                        .disabled(inputsDisabled)
                }

                HStack(spacing: 8) {
                    Text("Subject")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 58, alignment: .leading)
                    TextField("Subject", text: $subjectText)
                        .textFieldStyle(.roundedBorder)
                        .disabled(inputsDisabled)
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
                        .disabled(inputsDisabled)
                        .frame(minHeight: 160, maxHeight: 280)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .editorOutline(focused: bodyFocused, corner: 8)
                }
            }

            if currentState == .uncertain {
                Label(
                    "Delivery could not be confirmed. Check Gmail Sent before resending.",
                    systemImage: "exclamationmark.triangle.fill"
                )
                .font(.caption.weight(.medium))
                .foregroundStyle(AppColor.caution)
            } else if currentState == .sending {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text("Sending via Gmail…")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }

            if currentState.isActionable {
                ForEach(EmailDraftFieldsView.extraRows(suggestion.draft)) { row in
                    Text(verbatim: "\(row.label): \(row.value)").font(.caption).foregroundStyle(.secondary)
                }
                EmailDraftBlockedReason(account: selectedAccount)
            }

            HStack {
                Spacer()
                Button(currentState.isActionable ? "Cancel" : "Close") { dismiss() }
                    .buttonStyle(.appleSecondary)
                    .keyboardShortcut(.cancelAction)
                    .disabled(acting != nil)
                if currentState.isActionable {
                    EmailDraftGmailButtons(
                        account: selectedAccount,
                        acting: acting,
                        saveEnabled: hasBody,
                        sendEnabled: canSend
                    ) { action in
                        Task { await submit(action) }
                    }
                } else {
                    Button {
                        Task { await refreshState() }
                    } label: {
                        if refreshing {
                            ProgressView().controlSize(.small)
                        } else {
                            Text("Refresh")
                        }
                    }
                    .buttonStyle(.bordered)
                    .disabled(refreshing)
                }
            }
        }
        .padding(18)
        .frame(minWidth: 480, idealWidth: 540, minHeight: 400)
        .accessibilityIdentifier("emailDraft.editSheet")
    }

    private func applyLatest(_ latest: HerdrEmailDraft.Suggestion) {
        currentRevision = latest.revision
        currentState = latest.state
        accounts = latest.gmailAccounts
        preferredFrom = latest.preferredFrom
        preferredAccountId = latest.preferredAccountId
        draftFrom = latest.draft?.from
        verifiedFrom = latest.verifiedFrom
        if !accounts.contains(where: { $0.id == selectedAccountID }) {
            selectedAccountID = latest.preferredAccountID ?? ""
        }
    }

    private func refreshState() async {
        refreshing = true
        defer { refreshing = false }
        await onRefresh()
        if let latest = store.emailDraftCache.entry(serverID: server.id, session: session, message: message)?.suggestion {
            applyLatest(latest)
            onSent(latest)
            if latest.state.isResolved {
                dismiss()
            }
        }
    }

    private func submit(_ action: EmailDraftGmailAction) async {
        acting = EmailDraftActionInFlight(action)
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let resolvedAccount = effectiveAccountID
            let chosenAccount = resolvedAccount.isEmpty ? nil : resolvedAccount
            let updated = try await client.sendEmailDraft(
                session: session,
                message: message,
                revision: currentRevision,
                accountId: chosenAccount,
                to: recipients,
                subject: subjectText.trimmingCharacters(in: .whitespacesAndNewlines),
                body: bodyText,
                copies: suggestion.draft?.shownCopies,
                action: action
            )
            applyLatest(updated)
            onSent(updated)
            if updated.state.isResolved {
                dismiss()
            }
        } catch {
            errorMessage = error.localizedDescription
            await onRefresh()
            if let latest = store.emailDraftCache.entry(serverID: server.id, session: session, message: message)?.suggestion {
                applyLatest(latest)
                if latest.state.isResolved {
                    onSent(latest)
                    dismiss()
                } else if !latest.state.isActionable {
                    onSent(latest)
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

    var body: some View {
        WorkspacePendingEmailDraftCardBody(
            store: store,
            cache: store.emailDraftCache,
            server: server,
            draft: draft,
            openBotChat: openBotChat
        )
    }
}

private struct WorkspacePendingEmailDraftCardBody: View {
    let store: AppStore
    @ObservedObject var cache: HerdrEmailDraftCache
    let server: HerdrServer
    let draft: HerdrEmailDraft.Pending
    let openBotChat: ((Bot) -> Void)?

    @State private var selectedAccountID = ""
    @State private var hasExplicitAccountSelection = false
    @State private var acting: EmailDraftActionInFlight?
    @State private var errorMessage: String?
    @State private var showingEditSheet = false
    @State private var bodyExpanded = false

    private var bot: Bot? {
        store.bots.first {
            $0.id == UUID(uuidString: draft.botId) && $0.backend == .herdr && store.herdrServer(for: $0) == server
        }
    }

    private var currentSuggestion: HerdrEmailDraft.Suggestion {
        if let cached = cache.entry(serverID: server.id, session: draft.session, message: draft.message)?.suggestion,
           cached.revision >= draft.revision {
            return cached
        }
        return draft.asSuggestion
    }

    private var effectiveAccountID: String {
        if hasExplicitAccountSelection {
            return currentSuggestion.validatedAccountID(selectedAccountID) ?? ""
        }
        return currentSuggestion.preferredAccountID ?? ""
    }

    var body: some View {
        let current = currentSuggestion
        let accounts = current.gmailAccounts
        let displayTo = current.draft?.to ?? draft.toCSV
        let displaySubject = current.draft?.subject ?? draft.subject
        let displayBody = current.draft?.body ?? draft.body
        let displayPreview = (displayBody == draft.body && !draft.bodyPreview.isEmpty) ? draft.bodyPreview : nil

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
                EmailDraftStatusBadge(state: current.state, text: current.statusBadgeText)
                Spacer(minLength: 4)
                if let bot, let openBotChat {
                    Button("Open chat") { openBotChat(bot) }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                }
            }

            if current.state.isActionable {
                HStack(spacing: 6) {
                    Text("From")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 48, alignment: .leading)
                    if accounts.count > 1 {
                        Picker("From", selection: Binding(
                            get: { effectiveAccountID },
                            set: {
                                selectedAccountID = $0
                                hasExplicitAccountSelection = true
                            }
                        )) {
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
                    } else {
                        Label("Connect Gmail to send", systemImage: "exclamationmark.circle")
                            .font(.caption)
                            .foregroundStyle(AppColor.caution)
                    }
                    Spacer(minLength: 0)
                }
            }

            EmailDraftFieldsView(
                to: displayTo,
                subject: displaySubject,
                bodyText: displayBody,
                previewText: displayPreview,
                draft: current.draft,
                expanded: $bodyExpanded
            )

            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.caution)
            }

            if current.state.isActionable {
                EmailDraftBlockedReason(account: accounts.first { $0.id == effectiveAccountID })
            }
            actionFooter(for: current)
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
                suggestion: currentSuggestion,
                initialAccountID: effectiveAccountID
            ) { updated in
                recordOutcome(updated)
            } onRefresh: {
                await refreshFromServer(clearError: false)
            }
        }
    }

    @ViewBuilder private func actionFooter(for current: HerdrEmailDraft.Suggestion) -> some View {
        switch current.state {
        case .suggested, .reviewed:
            HStack(spacing: 8) {
                EmailDraftGmailButtons(
                    account: current.gmailAccounts.first { $0.id == effectiveAccountID },
                    acting: acting
                ) { action in
                    Task { await perform(action, on: current) }
                }
                .controlSize(.small)

                Button("Edit") {
                    showingEditSheet = true
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .disabled(acting != nil)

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
                .disabled(acting != nil)
            }
        case .sending:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Sending via Gmail…")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
                Button("Refresh") { Task { await refreshFromServer() } }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        case .uncertain:
            HStack(spacing: 8) {
                Label(
                    "Delivery could not be confirmed. Check Gmail Sent before resending.",
                    systemImage: "exclamationmark.triangle.fill"
                )
                .font(.caption)
                .foregroundStyle(AppColor.caution)
                Spacer(minLength: 0)
                Button("Refresh") { Task { await refreshFromServer() } }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        case .saving:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Saving in Gmail…").font(.caption).foregroundStyle(.secondary)
                Spacer(minLength: 0)
                Button("Refresh") { Task { await refreshFromServer() } }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        case .sent, .savedDraft, .dismissed:
            EmptyView()
        }
    }

    private func recordOutcome(_ updated: HerdrEmailDraft.Suggestion, clearError: Bool = true) {
        let previousRevision = currentSuggestion.revision
        if clearError || !updated.state.isActionable {
            errorMessage = nil
        }
        store.emailDraftCache.store(
            serverID: server.id,
            message: draft.message,
            session: draft.session,
            suggestion: updated,
            isFullSuggestion: true
        )
        if updated.state.isResolved {
            store.markEmailDraftResolved(serverID: server.id, session: draft.session, message: draft.message, revision: draft.revision)
            store.markEmailDraftResolved(serverID: server.id, session: draft.session, message: draft.message, revision: previousRevision)
            store.markEmailDraftResolved(serverID: server.id, session: draft.session, message: draft.message, revision: updated.revision)
        }
    }

    private func refreshFromServer(clearError: Bool = true) async {
        do {
            let client = try store.herdrClient(for: server)
            let latest = try await client.emailDraft(session: draft.session, message: draft.message)
            recordOutcome(latest, clearError: clearError)
        } catch {
            // Keep existing inline error if refresh fails.
        }
    }

    private func perform(_ action: EmailDraftGmailAction, on current: HerdrEmailDraft.Suggestion) async {
        acting = EmailDraftActionInFlight(action)
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let resolvedAccount = hasExplicitAccountSelection
                ? current.validatedAccountID(selectedAccountID)
                : current.preferredAccountID
            let updated = try await client.sendEmailDraft(
                session: draft.session,
                message: draft.message,
                revision: current.revision,
                accountId: resolvedAccount,
                copies: current.draft?.shownCopies,
                action: action
            )
            recordOutcome(updated)
        } catch {
            errorMessage = error.localizedDescription
            await refreshFromServer(clearError: false)
        }
    }

    private func dismissDraft(_ current: HerdrEmailDraft.Suggestion) async {
        acting = .dismissing
        errorMessage = nil
        defer { acting = nil }
        do {
            let client = try store.herdrClient(for: server)
            let updated = try await client.dismissEmailDraft(
                session: draft.session,
                message: draft.message,
                revision: current.revision
            )
            recordOutcome(updated)
        } catch {
            errorMessage = error.localizedDescription
            await refreshFromServer(clearError: false)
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

import SwiftUI
import UIKit

/// Inline server-backed email draft card rendered in `ChatView` when a history item has `email_draft`.
struct EmailDraftCardView: View {
    let session: SessionRef?
    let messageID: Int64
    let initialState: String
    let connection: UUID?

    @Environment(MobileStore.self) private var store: MobileStore?

    private struct LoadTaskID: Equatable {
        let connection: UUID?
        let draftKey: MobileStore.EmailDraftKey?
    }

    private var draftKey: MobileStore.EmailDraftKey? {
        session.map { MobileStore.EmailDraftKey(session: $0, message: messageID) }
    }

    private var suggestion: EmailDraftSuggestion? {
        guard let draftKey else { return nil }
        return store?.emailDraftSuggestions[draftKey]
    }

    private var isLoading: Bool {
        guard let draftKey else { return false }
        return store?.emailDraftLoading.contains(draftKey) == true
    }

    private var activeAction: EmailDraftActionKind? {
        guard let draftKey else { return nil }
        return store?.emailDraftActing[draftKey]
    }

    private var errorMessage: String? {
        guard let draftKey else { return nil }
        return store?.emailDraftErrors[draftKey]
    }

    var body: some View {
        let rawState = suggestion?.state ?? initialState
        let effectiveState = EmailDraftState.parse(rawState)
        EmailDraftCardContent(
            botName: nil,
            state: effectiveState,
            rawState: rawState,
            revision: suggestion?.revision ?? 0,
            toDisplay: suggestion?.draft?.to ?? "",
            subject: suggestion?.draft?.subject ?? "",
            bodyText: suggestion?.draft?.body ?? "",
            hasDraftContent: suggestion?.draft != nil,
            draft: suggestion?.draft,
            savedAccount: suggestion?.savedAccount,
            isStaged: suggestion?.hasStaged == true,
            verifiedFrom: suggestion?.verifiedFrom,
            preferredFrom: suggestion?.preferredFrom,
            preferredAccountId: suggestion?.preferredAccountId,
            draftFrom: suggestion?.draft?.from,
            sentAccount: suggestion?.sentAccount,
            sentAtMs: suggestion?.sentAtMs,
            gmailAccounts: suggestion?.gmailAccounts ?? [],
            isLoading: isLoading && suggestion == nil,
            activeAction: activeAction,
            errorMessage: errorMessage,
            onRetry: {
                guard let session, let connection else { return }
                Task { await store?.loadEmailDraft(session: session, message: messageID, in: connection, force: true) }
            },
            onSend: { action, accountID, to, subject, body in
                guard let session, let connection, let store, let revision = suggestion?.revision else {
                    return .failure(WorkspaceAPI.Failure.unreachable("Email draft details are not loaded yet."))
                }
                return await store.sendEmailDraft(
                    session: session,
                    message: messageID,
                    revision: revision,
                    accountID: accountID,
                    to: to,
                    subject: subject,
                    body: body,
                    action: action,
                    in: connection
                )
            },
            onDismiss: {
                guard let session, let connection, let store, let revision = suggestion?.revision else { return }
                Task {
                    _ = await store.dismissEmailDraft(
                        session: session,
                        message: messageID,
                        revision: revision,
                        in: connection
                    )
                }
            },
            onHideUncertain: nil
        )
        .task(id: LoadTaskID(connection: connection, draftKey: draftKey)) {
            guard let session, let connection else { return }
            await store?.loadEmailDraft(session: session, message: messageID, in: connection)
        }
        .onChange(of: initialState) { _, next in
            guard let session, let connection else { return }
            if suggestion?.state != next {
                Task { await store?.loadEmailDraft(session: session, message: messageID, in: connection, force: true) }
            }
        }
    }
}

/// Pending email draft card rendered in `ApprovalsView` from `GET /api/email-drafts/pending`.
struct PendingEmailDraftCardView: View {
    let draft: PendingEmailDraft
    let connection: UUID
    var onHideUncertain: (() -> Void)? = nil

    @Environment(MobileStore.self) private var store

    private var draftKey: MobileStore.EmailDraftKey {
        MobileStore.EmailDraftKey(session: draft.session, message: draft.message)
    }

    private var suggestion: EmailDraftSuggestion? {
        store.emailDraftSuggestions[draftKey]
    }

    private var activeAction: EmailDraftActionKind? {
        store.emailDraftActing[draftKey]
    }

    private var errorMessage: String? {
        store.emailDraftErrors[draftKey]
    }

    var body: some View {
        let rawState = suggestion?.state ?? draft.state
        let effectiveState = EmailDraftState.parse(rawState)
        let effectiveRevision = suggestion?.revision ?? draft.revision
        let effectiveTo = suggestion?.draft?.to ?? draft.toDisplay
        let effectiveSubject = suggestion?.draft?.subject ?? draft.subject
        let effectiveBody = suggestion?.draft?.body ?? (draft.body.isEmpty ? draft.bodyPreview : draft.body)
        let effectiveAccounts = (suggestion?.gmailAccounts.isEmpty == false ? suggestion?.gmailAccounts : nil) ?? draft.gmailAccounts

        EmailDraftCardContent(
            botName: draft.botName,
            state: effectiveState,
            rawState: rawState,
            revision: effectiveRevision,
            toDisplay: effectiveTo,
            subject: effectiveSubject,
            bodyText: effectiveBody,
            hasDraftContent: !effectiveTo.isEmpty || !effectiveSubject.isEmpty || !effectiveBody.isEmpty,
            draft: suggestion?.draft ?? draft.payload,
            savedAccount: suggestion?.savedAccount,
            isStaged: suggestion?.hasStaged == true,
            verifiedFrom: suggestion?.verifiedFrom,
            preferredFrom: suggestion?.preferredFrom ?? draft.preferredFrom,
            preferredAccountId: suggestion?.preferredAccountId ?? draft.preferredAccountId,
            draftFrom: suggestion?.draft?.from ?? draft.from,
            sentAccount: suggestion?.sentAccount,
            sentAtMs: suggestion?.sentAtMs,
            gmailAccounts: effectiveAccounts,
            isLoading: false,
            activeAction: activeAction,
            errorMessage: errorMessage,
            onRetry: nil,
            onSend: { action, accountID, to, subject, body in
                await store.sendEmailDraft(
                    session: draft.session,
                    message: draft.message,
                    revision: effectiveRevision,
                    accountID: accountID,
                    to: to,
                    subject: subject,
                    body: body,
                    action: action,
                    in: connection
                )
            },
            onDismiss: {
                Task {
                    _ = await store.dismissEmailDraft(
                        session: draft.session,
                        message: draft.message,
                        revision: effectiveRevision,
                        in: connection
                    )
                }
            },
            onHideUncertain: onHideUncertain ?? {
                store.clearUncertainPendingEmailDraft(session: draft.session, message: draft.message)
            }
        )
    }
}

/// Shared native card presentation for both inline chat email drafts and Approvals email drafts.
struct EmailDraftCardContent: View {
    let botName: String?
    let state: EmailDraftState?
    let rawState: String
    let revision: Int64
    let toDisplay: String
    let subject: String
    let bodyText: String
    let hasDraftContent: Bool
    /// For Cc, Bcc and the thread, which the bot set and the person must see.
    var draft: EmailDraftPayload? = nil
    var savedAccount: String? = nil
    let isStaged: Bool
    let verifiedFrom: String?
    var preferredFrom: String? = nil
    var preferredAccountId: String? = nil
    var draftFrom: String? = nil
    let sentAccount: String?
    let sentAtMs: Int64?
    let gmailAccounts: [EmailDraftAccount]
    let isLoading: Bool
    let activeAction: EmailDraftActionKind?
    let errorMessage: String?
    let onRetry: (() -> Void)?
    let onSend: (_ action: EmailDraftGmailAction, _ accountID: String?, _ to: [String]?, _ subject: String?, _ body: String?) async -> Result<EmailDraftSuggestion, Error>
    let onDismiss: () -> Void
    let onHideUncertain: (() -> Void)?

    @Environment(\.colorScheme) private var colorScheme
    @State private var selectedAccountID: String?
    @State private var showsEditSheet = false
    @State private var bodyExpanded = false
    @State private var copied = false

    private var activeState: EmailDraftState? {
        switch activeAction {
        case .sending: .sending
        case .saving: .saving
        case .dismissing, nil: nil
        }
    }

    private var isActing: Bool {
        activeAction != nil
    }

    private var brand: ChannelBrand {
        let senderHint = sentAccount ?? selectedAccount?.email ?? preferredFrom ?? draftFrom ?? verifiedFrom
        if !gmailAccounts.isEmpty {
            return .gmail
        }
        return ChannelBrand.detect(channel: "Email", from: senderHint, isEmail: true)
    }

    private var defaultAccountID: String? {
        gmailAccounts.preferredAccountID(
            preferredAccountId: preferredAccountId,
            preferredFrom: preferredFrom,
            draftFrom: draftFrom,
            verifiedFrom: verifiedFrom
        )
    }

    private var resolvedAccountID: String? {
        if let selectedAccountID, gmailAccounts.contains(where: { $0.id == selectedAccountID }) {
            return selectedAccountID
        }
        return defaultAccountID
    }

    private var selectedAccount: EmailDraftAccount? {
        guard let id = resolvedAccountID else { return nil }
        return gmailAccounts.first(where: { $0.id == id })
    }

    private var isActionable: Bool {
        (state?.isActionable ?? false) && !isStaged
    }

    private var accentBarColor: Color {
        switch state {
        case .dismissed: Color(.separator)
        case .uncertain: .orange
        default: brand.accentColor
        }
    }

    private var cardBorderColor: Color {
        switch state {
        case .dismissed: Color(.separator)
        case .uncertain: Color.orange.opacity(0.55)
        default: brand.borderColor(for: colorScheme)
        }
    }

    private var shouldCollapseBody: Bool {
        bodyText.count > 320 || bodyText.components(separatedBy: .newlines).count > 7
    }

    private var copyText: String {
        var parts: [String] = []
        if let from = sentAccount ?? selectedAccount?.email ?? preferredFrom ?? draftFrom ?? verifiedFrom {
            parts.append("From: \(from)")
        }
        if !toDisplay.isEmpty { parts.append("To: \(toDisplay)") }
        if !subject.isEmpty { parts.append("Subject: \(subject)") }
        if !bodyText.isEmpty { parts.append(bodyText) }
        return parts.joined(separator: "\n")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            headerBar

            if isLoading {
                Divider()
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Loading email draft…")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
            } else if state == .dismissed && !hasDraftContent {
                Divider()
                Text("This email draft was dismissed.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
            } else if hasDraftContent {
                Divider()
                metadataSection

                if !bodyText.isEmpty {
                    Divider()
                    VStack(alignment: .leading, spacing: 6) {
                        Text(bodyText)
                            .font(.subheadline)
                            .lineLimit(shouldCollapseBody && !bodyExpanded ? 6 : nil)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if shouldCollapseBody {
                            Button(bodyExpanded ? "Show less" : "Show full email") {
                                bodyExpanded.toggle()
                            }
                            .font(.caption.weight(.medium))
                            .buttonStyle(.plain)
                            .foregroundStyle(Color.accentColor)
                        }
                    }
                    .padding(12)
                }
            }

            footerSection
        }
        .background(Color(.secondarySystemGroupedBackground))
        .overlay(alignment: .leading) {
            Rectangle()
                .fill(accentBarColor)
                .frame(width: 3.5)
        }
        .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(
                    cardBorderColor,
                    lineWidth: 1
                )
        )
        .opacity(state == .dismissed ? 0.78 : 1)
        .sheet(isPresented: $showsEditSheet) {
            EmailDraftEditSheet(
                initialAccountID: resolvedAccountID,
                gmailAccounts: gmailAccounts,
                initialTo: toDisplay,
                initialSubject: subject,
                initialBody: bodyText,
                onSend: { action, accountID, recipients, editedSubject, editedBody in
                    await onSend(action, accountID, recipients, editedSubject, editedBody)
                }
            )
        }
    }

    private var headerBar: some View {
        HStack(spacing: 10) {
            ChannelBadge(brand: brand, size: 24)
            VStack(alignment: .leading, spacing: 1) {
                Text(brand == .gmail ? "Gmail draft" : "Email draft")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(state == .dismissed ? .secondary : brand.accentColor)
                if let botName, !botName.isEmpty {
                    Text(botName)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 6)
            EmailDraftStatusBadge(
                state: activeState ?? state,
                rawState: activeState?.rawValue ?? rawState
            )
            if hasDraftContent {
                Button {
                    UIPasteboard.general.string = copyText
                    copied = true
                    Task {
                        try? await Task.sleep(for: .seconds(1.5))
                        copied = false
                    }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                        .font(.caption)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                .accessibilityLabel("Copy email draft")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(state == .dismissed ? Color(.secondarySystemFill).opacity(0.4) : brand.headerTint(for: colorScheme))
    }

    private var metadataSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 6) {
                Text("From")
                    .foregroundStyle(.secondary)
                    .frame(width: 52, alignment: .leading)
                fromControl
            }
            if !toDisplay.isEmpty {
                metadataRow("To", value: toDisplay, bold: false)
            }
            if let cc = draft?.cc, !cc.isEmpty {
                metadataRow("Cc", value: cc, bold: false)
            }
            if let bcc = draft?.bcc, !bcc.isEmpty {
                metadataRow("Bcc", value: bcc, bold: false)
            }
            if draft?.isReply == true {
                metadataRow("Reply", value: "Stays in its email thread", bold: false)
            }
            if !subject.isEmpty {
                metadataRow("Subject", value: subject, bold: true)
            }
        }
        .font(.caption)
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
    }

    @ViewBuilder
    private var fromControl: some View {
        if state == .sent, let sentAccount, !sentAccount.isEmpty {
            fromPill(sentAccount, showChevron: false)
        } else if state == .savedDraft, let savedAccount, !savedAccount.isEmpty {
            fromPill(savedAccount, showChevron: false)
        } else if isActionable && gmailAccounts.count > 1 {
            Menu {
                ForEach(gmailAccounts) { account in
                    Button {
                        selectedAccountID = account.id
                    } label: {
                        if account.id == resolvedAccountID {
                            Label(account.displayName, systemImage: "checkmark")
                        } else {
                            Text(account.displayName)
                        }
                    }
                }
            } label: {
                fromPill(selectedAccount?.displayName ?? gmailAccounts[0].displayName, showChevron: true)
            }
            .disabled(isActing)
            .accessibilityIdentifier("emailDraft.fromPicker")
        } else if let account = selectedAccount {
            fromPill(account.displayName, showChevron: false)
        } else if let fallbackFrom = preferredFrom ?? draftFrom ?? verifiedFrom, !fallbackFrom.isEmpty {
            fromPill(fallbackFrom, showChevron: false)
        } else {
            Text("No Gmail account connected")
                .foregroundStyle(.secondary)
        }
    }

    private func fromPill(_ text: String, showChevron: Bool) -> some View {
        HStack(spacing: 4) {
            Text(text)
                .font(.caption.weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(1)
            if showChevron {
                Image(systemName: "chevron.up.chevron.down")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(Color(.tertiarySystemFill), in: Capsule())
    }

    private func metadataRow(_ label: String, value: String, bold: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(label)
                .foregroundStyle(.secondary)
                .frame(width: 52, alignment: .leading)
            Text(value)
                .fontWeight(bold ? .semibold : .regular)
                .foregroundStyle(.primary)
                .textSelection(.enabled)
        }
    }

    @ViewBuilder
    private var footerSection: some View {
        let showsSentDetails = state == .sent && (sentAccount != nil || sentAtMs != nil)
        let showsUncertainWarning = state == .uncertain
        let showsStagedNote = isStaged && (state?.isActionable ?? false)
        let showsNoAccountNote = isActionable && hasDraftContent && gmailAccounts.isEmpty
        let showsActions = isActionable && hasDraftContent
        let showsError = errorMessage != nil && !errorMessage!.isEmpty

        if showsSentDetails || showsUncertainWarning || showsStagedNote || showsNoAccountNote || showsActions || showsError {
            Divider()
            VStack(alignment: .leading, spacing: 8) {
                if showsSentDetails {
                    let timestamp = sentAtMs.map { ms in
                        Date(timeIntervalSince1970: TimeInterval(ms) / 1000)
                            .formatted(date: .abbreviated, time: .shortened)
                    }
                    let summary: String = {
                        switch (sentAccount, timestamp) {
                        case let (account?, time?): return "Sent via \(account) · \(time)"
                        case let (account?, nil): return "Sent via \(account)"
                        case let (nil, time?): return "Sent · \(time)"
                        case (nil, nil): return "Sent"
                        }
                    }()
                    Label(summary, systemImage: "checkmark.circle.fill")
                        .font(.caption)
                        .foregroundStyle(.green)
                }

                if showsUncertainWarning {
                    HStack(alignment: .center, spacing: 8) {
                        Label("Delivery could not be confirmed. Check Gmail Sent before resending.", systemImage: "exclamationmark.triangle.fill")
                            .font(.caption)
                            .foregroundStyle(.orange)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if let onHideUncertain {
                            Button("Hide", action: onHideUncertain)
                                .font(.caption.weight(.medium))
                                .buttonStyle(.bordered)
                                .controlSize(.mini)
                                .accessibilityIdentifier("emailDraft.hideUncertain")
                        }
                    }
                }

                if showsStagedNote {
                    Text("This draft is staged for approval in Approvals.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                if showsNoAccountNote {
                    Text("Connect a Gmail account in SwarmHub on Mac to send directly.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                if let errorMessage, !errorMessage.isEmpty {
                    HStack(alignment: .top, spacing: 8) {
                        Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                            .font(.caption)
                            .foregroundStyle(.red)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if let onRetry, !hasDraftContent {
                            Button("Retry", action: onRetry)
                                .font(.caption.weight(.medium))
                                .buttonStyle(.bordered)
                                .controlSize(.mini)
                        }
                    }
                }

                if showsActions {
                    if let reason = selectedAccount?.blockedReason {
                        Text(reason)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    HStack(spacing: 8) {
                        gmailButton(.saveDraft, title: "Save as draft in Gmail", busy: "Saving…")
                            .buttonStyle(.bordered)
                            .accessibilityIdentifier("emailDraft.saveDraft")
                        gmailButton(.send, title: "Send", busy: "Sending…")
                            .buttonStyle(.borderedProminent)
                            .accessibilityIdentifier("emailDraft.send")
                    }
                    HStack(spacing: 8) {
                        Button("Edit & Send") {
                            showsEditSheet = true
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(isActing)
                        .accessibilityIdentifier("emailDraft.editAndSend")

                        Spacer(minLength: 0)

                        Button(role: .destructive) {
                            onDismiss()
                        } label: {
                            if activeAction == .dismissing {
                                HStack(spacing: 6) {
                                    ProgressView().controlSize(.mini)
                                    Text("Dismissing…")
                                }
                            } else {
                                Text("Dismiss")
                            }
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(isActing)
                        .accessibilityIdentifier("emailDraft.dismiss")
                    }
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
        }
    }
}

private extension EmailDraftCardContent {
    func gmailButton(_ action: EmailDraftGmailAction, title: LocalizedStringKey, busy: LocalizedStringKey) -> some View {
        Button {
            Task { _ = await onSend(action, resolvedAccountID, nil, nil, nil) }
        } label: {
            if activeState == (action == .send ? EmailDraftState.sending : EmailDraftState.saving) {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.mini)
                    Text(busy)
                }
            } else {
                Text(title)
            }
        }
        .controlSize(.small)
        .disabled(isActing || selectedAccount?.allows(action) != true)
    }
}

/// Compact status pill for known email draft lifecycle states and fail-closed unknown states.
struct EmailDraftStatusBadge: View {
    let state: EmailDraftState?
    let rawState: String

    init(state: EmailDraftState?, rawState: String? = nil) {
        self.state = state
        self.rawState = rawState ?? state?.rawValue ?? ""
    }

    private var tint: Color {
        switch state {
        case .suggested, .reviewed: .accentColor
        case .sending, .saving: .secondary
        case .sent, .savedDraft: .green
        case .uncertain: .orange
        case .dismissed, nil: .secondary
        }
    }

    private var label: String {
        state?.badgeLabel ?? EmailDraftState.displayLabel(for: rawState)
    }

    private var accessibilityStateID: String {
        if let state { return state.rawValue }
        let normalized = rawState.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return normalized.isEmpty ? "unknown" : normalized
    }

    var body: some View {
        HStack(spacing: 4) {
            switch state {
            case .sending, .saving:
                ProgressView()
                    .controlSize(.mini)
            case .sent, .savedDraft:
                Image(systemName: "checkmark.circle.fill")
                    .font(.caption2)
            case .uncertain:
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.caption2)
            case .suggested, .reviewed, .dismissed, nil:
                EmptyView()
            }
            Text(label)
                .font(.caption2.weight(.semibold))
        }
        .foregroundStyle(tint)
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(tint.opacity(0.14), in: Capsule())
        .accessibilityIdentifier("emailDraft.status.\(accessibilityStateID)")
    }
}

/// Modal sheet for editing recipients, sender account, subject, and body before sending an email draft.
struct EmailDraftEditSheet: View {
    let gmailAccounts: [EmailDraftAccount]
    let onSend: (_ action: EmailDraftGmailAction, _ accountID: String?, _ to: [String], _ subject: String, _ body: String) async -> Result<EmailDraftSuggestion, Error>

    @Environment(\.dismiss) private var dismiss
    @State private var selectedAccountID: String?
    @State private var toText: String
    @State private var subjectText: String
    @State private var bodyText: String
    @State private var isSending = false
    @State private var errorMessage: String?

    init(
        initialAccountID: String?,
        gmailAccounts: [EmailDraftAccount],
        initialTo: String,
        initialSubject: String,
        initialBody: String,
        onSend: @escaping (_ action: EmailDraftGmailAction, _ accountID: String?, _ to: [String], _ subject: String, _ body: String) async -> Result<EmailDraftSuggestion, Error>
    ) {
        self.gmailAccounts = gmailAccounts
        self.onSend = onSend
        _selectedAccountID = State(initialValue: initialAccountID ?? gmailAccounts.first?.id)
        _toText = State(initialValue: initialTo)
        _subjectText = State(initialValue: initialSubject)
        _bodyText = State(initialValue: initialBody)
    }

    private var parsedRecipients: [String] {
        EmailDraftPayload.parseRecipients(toText)
    }

    private var trimmedSubject: String {
        subjectText.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// A draft may still lack its recipients or subject. A sent email may not.
    private func canSubmit(_ action: EmailDraftGmailAction) -> Bool {
        !isSending
            && gmailAccounts.first(where: { $0.id == selectedAccountID })?.allows(action) == true
            && (action == .saveDraft || (!parsedRecipients.isEmpty && !trimmedSubject.isEmpty))
            && !bodyText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        NavigationStack {
            Form {
                if let errorMessage {
                    Section {
                        Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                    }
                }

                if !gmailAccounts.isEmpty {
                    Section("From") {
                        Picker("Gmail account", selection: $selectedAccountID) {
                            ForEach(gmailAccounts) { account in
                                Text(account.displayName).tag(Optional(account.id))
                            }
                        }
                    }
                } else {
                    Section("From") {
                        Text("Connect a Gmail account in SwarmHub on Mac to send.")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }

                Section("Email") {
                    TextField("To (comma-separated)", text: $toText)
                        .textInputAutocapitalization(.never)
                        .keyboardType(.emailAddress)
                        .autocorrectionDisabled()
                    TextField("Subject", text: $subjectText)
                }

                Section("Body") {
                    TextEditor(text: $bodyText)
                        .frame(minHeight: 200)
                }

                Section {
                    Button("Save as draft in Gmail") { Task { await submit(.saveDraft) } }
                        .disabled(!canSubmit(.saveDraft))
                        .accessibilityIdentifier("emailDraft.sheet.saveDraft")
                } footer: {
                    if let reason = gmailAccounts.first(where: { $0.id == selectedAccountID })?.blockedReason {
                        Text(reason)
                    }
                }
            }
            .navigationTitle("Edit & Send")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .disabled(isSending)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button {
                        Task { await submit(.send) }
                    } label: {
                        if isSending {
                            ProgressView().controlSize(.small)
                        } else {
                            Text("Send").fontWeight(.semibold)
                        }
                    }
                    .disabled(!canSubmit(.send))
                }
            }
            .interactiveDismissDisabled(isSending)
        }
    }

    private func submit(_ action: EmailDraftGmailAction) async {
        guard canSubmit(action) else { return }
        isSending = true
        errorMessage = nil
        let result = await onSend(action, selectedAccountID, parsedRecipients, trimmedSubject, bodyText)
        isSending = false
        switch result {
        case .success:
            dismiss()
        case .failure(let error):
            errorMessage = error.localizedDescription
        }
    }
}

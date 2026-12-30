import SwarmHubCore
import SwiftUI

#if os(iOS)
import UIKit
#else
import AppKit
#endif

// MARK: - Sign-In Sheet

/// Signs in to GitHub with a code typed there, or with a pasted token. Used on the iPhone and the Mac.
public struct GitHubSignInSheet: View {
    private let model: GitHubSignInModel
    private let appReady: Bool
    private let installURL: URL?
    private let tokenAccountID: String?
    private let l10n: IntegrationsLocalizer

    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL
    @State private var usesToken: Bool
    @State private var token = ""
    @State private var label = ""
    @State private var copied = false

    /// `tokenAccountID`: the token account whose token is replaced. Its bots keep their rights.
    public init(
        model: GitHubSignInModel,
        appReady: Bool,
        installURL: URL?,
        tokenAccountID: String? = nil,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer()
    ) {
        self.model = model
        self.appReady = appReady
        self.installURL = installURL
        self.tokenAccountID = tokenAccountID
        self.l10n = l10n
        _usesToken = State(initialValue: !appReady || tokenAccountID != nil)
    }

    public var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if model.phase == .connected {
                        status("checkmark.circle.fill", .green, l10n.tr("GitHub is connected. Choose what each bot may do next."))
                    } else if usesToken {
                        tokenForm
                    } else {
                        deviceContent
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(20)
            }
            .navigationTitle(l10n.trString("Connect %@", "GitHub"))
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                if isSignedIn {
                    ToolbarItem(placement: .confirmationAction) { Button(l10n.tr("Done")) { dismiss() } }
                } else {
                    ToolbarItem(placement: .cancellationAction) { Button(l10n.tr("Cancel")) { dismiss() } }
                }
            }
        }
        #if os(macOS)
        .frame(width: 460, height: 420)
        #endif
        .onAppear {
            model.resetForPresentation()
            if !usesToken, model.phase == .idle { model.start() }
        }
        .onDisappear { model.cancel() }
    }

    private var isSignedIn: Bool {
        switch model.phase {
        case .connected, .needsRepositories, .repositoriesPending: true
        case .idle, .starting, .waiting, .failed: false
        }
    }

    // MARK: Code

    @ViewBuilder private var deviceContent: some View {
        switch model.phase {
        case .idle, .starting:
            HStack(spacing: 10) {
                ProgressView().controlSize(.small)
                Text(l10n.tr("Asking GitHub for a code…")).foregroundStyle(.secondary)
            }
        case .waiting(let attempt):
            waiting(attempt)
        case .needsRepositories:
            status("folder.badge.questionmark", .orange, l10n.tr("Signed in. Now choose which repositories SwarmHub may see on GitHub."))
            chooseRepositories
            waitingRow(l10n.tr("Waiting for your choice on GitHub…"))
        case .repositoriesPending(let accountID):
            status("checkmark.circle.fill", .green, l10n.tr("Connected. Finish choosing repositories on GitHub, then tap Check repositories."))
            chooseRepositories
            if accountID != nil {
                Button {
                    Task { await model.checkRepositories() }
                } label: {
                    HStack(spacing: 8) {
                        if model.isCheckingRepositories { ProgressView().controlSize(.small) }
                        Text(l10n.tr("Check repositories"))
                    }
                    .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(model.isCheckingRepositories)
                .accessibilityIdentifier("integrations.github.checkRepositories")
            }
            if let problem = model.repositoriesProblem {
                status("exclamationmark.triangle.fill", .orange, problem)
            }
        case .failed(let message):
            status("exclamationmark.triangle.fill", .orange, message)
            Button(l10n.tr("Try again")) { model.start() }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("integrations.github.retry")
            tokenLink
        case .connected:
            EmptyView()
        }
    }

    @ViewBuilder private var chooseRepositories: some View {
        if let installURL {
            Button {
                openURL(installURL)
            } label: {
                Label(l10n.tr("Choose repositories"), systemImage: "arrow.up.right.square")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("integrations.github.chooseRepositories")
        }
    }

    @ViewBuilder private func waiting(_ attempt: GitHubDeviceAttempt) -> some View {
        Text(l10n.tr("Enter this code on GitHub to connect your account:"))
            .fixedSize(horizontal: false, vertical: true)
        HStack(spacing: 12) {
            Text(attempt.userCode)
                .font(.system(.title, design: .monospaced).weight(.semibold))
                .textSelection(.enabled)
                .lineLimit(1)
                .minimumScaleFactor(0.6)
                .accessibilityLabel(attempt.userCode.map(String.init).joined(separator: " "))
                .accessibilityIdentifier("integrations.github.userCode")
            Spacer(minLength: 8)
            Button {
                copy(attempt.userCode)
            } label: {
                Label(l10n.tr(copied ? "Copied" : "Copy code"), systemImage: copied ? "checkmark" : "doc.on.doc")
            }
            .buttonStyle(.bordered)
        }
        .padding(14)
        .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        if let url = attempt.verificationURL {
            Button {
                copy(attempt.userCode)
                openURL(url)
            } label: {
                Label(l10n.tr("Copy code and open GitHub"), systemImage: "arrow.up.right.square")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("integrations.github.open")
        }
        waitingRow(l10n.tr("Waiting for GitHub…"))
        tokenLink
    }

    private var tokenLink: some View {
        Button(l10n.tr("Use a token instead")) {
            model.cancel()
            usesToken = true
        }
        .buttonStyle(.plain)
        .font(.footnote)
        .foregroundStyle(.tint)
        .accessibilityIdentifier("integrations.github.useToken")
    }

    // MARK: Token

    @ViewBuilder private var tokenForm: some View {
        if !appReady, tokenAccountID == nil {
            note(l10n.tr("Signing in with a code is not set up on this server. Use a token."))
        }
        Text(l10n.tr("Paste a fine-grained personal access token. It is saved in the server’s Vault and never shown again."))
            .fixedSize(horizontal: false, vertical: true)
        SecureField(l10n.tr("Fine-grained token"), text: $token)
            .textFieldStyle(.roundedBorder)
            .autocorrectionDisabled()
            #if os(iOS)
            .textInputAutocapitalization(.never)
            #endif
            .accessibilityIdentifier("integrations.github.token")
        if tokenAccountID == nil {
            TextField(l10n.tr("Name (optional)"), text: $label)
                .textFieldStyle(.roundedBorder)
        }
        if let error = model.tokenError {
            status("exclamationmark.triangle.fill", .orange, error)
        }
        Button {
            let entered = token
            Task {
                if await model.connect(token: entered, label: label, accountID: tokenAccountID) { token = "" }
            }
        } label: {
            HStack(spacing: 8) {
                if model.isSavingToken { ProgressView().controlSize(.small) }
                Text(l10n.tr("Connect"))
            }
            .frame(maxWidth: .infinity)
        }
        .buttonStyle(.borderedProminent)
        .disabled(model.isSavingToken || token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        .accessibilityIdentifier("integrations.github.saveToken")
        GitHubTokenLimitsNote(l10n: l10n)
        if appReady, tokenAccountID == nil {
            Button(l10n.tr("Sign in with a code instead")) {
                token = ""
                usesToken = false
                model.start()
            }
            .buttonStyle(.plain)
            .font(.footnote)
            .foregroundStyle(.tint)
        }
    }

    // MARK: Parts

    private func waitingRow(_ text: String) -> some View {
        HStack(spacing: 8) {
            ProgressView().controlSize(.small)
            Text(text).font(.footnote).foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
    }

    private func note(_ text: String) -> some View {
        Text(text).font(.footnote).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }

    private func status(_ icon: String, _ tint: Color, _ text: String) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: icon).foregroundStyle(tint).accessibilityHidden(true)
            Text(text).fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(tint.opacity(0.10), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }

    private func copy(_ text: String) {
        #if os(iOS)
        UIPasteboard.general.string = text
        #else
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        #endif
        copied = true
    }
}

/// What a pasted token cannot do, said before the person relies on it.
public struct GitHubTokenLimitsNote: View {
    private let l10n: IntegrationsLocalizer

    public init(l10n: IntegrationsLocalizer = IntegrationsLocalizer()) { self.l10n = l10n }

    public var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            line(l10n.tr("One token covers one owner: a person or an organization. Add an account for each."))
            line(l10n.tr("An organization may have to approve the token first."))
            line(l10n.tr("Tokens cannot read check runs, so CI results are partial."))
            line(l10n.tr("Repositories where you are an outside collaborator are not supported."))
        }
        .font(.footnote)
        .foregroundStyle(.secondary)
    }

    private func line(_ text: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(verbatim: "•").accessibilityHidden(true)
            Text(text).fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// These rights cover SwarmHub's tools only. Saying so keeps "Off" from promising too much.
public struct GitHubRightsNote: View {
    private let l10n: IntegrationsLocalizer

    public init(l10n: IntegrationsLocalizer = IntegrationsLocalizer()) { self.l10n = l10n }

    public var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(l10n.tr("Nothing is posted on GitHub until you approve it."))
            Text(l10n.tr("These rights cover SwarmHub’s GitHub tools. A bot with a shell can still use gh or Git where that computer is signed in."))
        }
        .font(.footnote)
        .foregroundStyle(.secondary)
        .fixedSize(horizontal: false, vertical: true)
    }
}

// MARK: - Repositories

/// The repositories of a bot's grant in one line.
public struct GitHubRepoSummary: View {
    private let grant: MobileIntegrationBotGrant
    private let l10n: IntegrationsLocalizer

    public init(grant: MobileIntegrationBotGrant, l10n: IntegrationsLocalizer = IntegrationsLocalizer()) {
        self.grant = grant
        self.l10n = l10n
    }

    public static func text(_ grant: MobileIntegrationBotGrant, l10n: IntegrationsLocalizer = IntegrationsLocalizer()) -> String {
        if grant.repoScope == .all { return l10n.tr("All repositories") }
        switch grant.repos.count {
        case 0: return l10n.tr("No repositories")
        case 1, 2: return grant.repos.map(\.fullName).joined(separator: ", ")
        default: return l10n.trCount("%lld repositories", Int64(grant.repos.count))
        }
    }

    public var body: some View {
        Label(Self.text(grant, l10n: l10n), systemImage: "folder")
            .font(.footnote)
            .foregroundStyle(grant.needsRepositories ? Color.orange : Color.secondary)
            .lineLimit(2)
    }
}

/// Public or private, so nobody approves a post without knowing who can read it.
public struct GitHubVisibilityBadge: View {
    private let isPrivate: Bool
    private let l10n: IntegrationsLocalizer

    public init(isPrivate: Bool, l10n: IntegrationsLocalizer = IntegrationsLocalizer()) {
        self.isPrivate = isPrivate
        self.l10n = l10n
    }

    public var body: some View {
        Label(l10n.tr(isPrivate ? "Private" : "Public"), systemImage: isPrivate ? "lock.fill" : "globe")
            .font(.caption2.weight(.semibold))
            .foregroundStyle(isPrivate ? Color.secondary : Color.orange)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background((isPrivate ? Color.primary : Color.orange).opacity(0.10), in: Capsule())
    }
}

/// Chooses the repositories one bot may use through one account.
public struct GitHubRepoPickerSheet: View {
    private let botName: String
    private let installURL: URL?
    private let l10n: IntegrationsLocalizer
    private let load: @MainActor () async throws -> GitHubRepoListing
    private let save: @MainActor (GitHubRepoChoice) async -> String?

    @Environment(\.dismiss) private var dismiss
    @State private var selection: GitHubRepoSelection
    @State private var listing: GitHubRepoListing?
    @State private var query = ""
    @State private var error: String?
    @State private var isSaving = false

    /// `save` returns what went wrong, or nil once the server accepted the list.
    public init(
        botName: String,
        grant: MobileIntegrationBotGrant,
        installURL: URL? = nil,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        load: @escaping @MainActor () async throws -> GitHubRepoListing,
        save: @escaping @MainActor (GitHubRepoChoice) async -> String?
    ) {
        self.botName = botName
        self.installURL = installURL
        self.l10n = l10n
        self.load = load
        self.save = save
        _selection = State(initialValue: GitHubRepoSelection(grant: grant))
    }

    public var body: some View {
        NavigationStack {
            List {
                Section {
                    Picker(l10n.tr("Repositories"), selection: $selection.scope) {
                        Text(l10n.tr("Selected repositories")).tag(MobileIntegrationRepoScope.selected)
                        Text(l10n.tr("All repositories")).tag(MobileIntegrationRepoScope.all)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    if let error {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                } footer: {
                    if selection.scope == .all {
                        Text(l10n.tr("Includes every repository this account can use, also ones added later."))
                    }
                }
                if selection.scope == .selected { repositories }
            }
            .navigationTitle(l10n.trString("Repositories for %@", botName))
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button(l10n.tr("Cancel")) { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button(l10n.tr("Save")) { submit() }
                        .disabled(isSaving || selection.choice(in: listing?.repos ?? []) == nil)
                        .accessibilityIdentifier("integrations.github.saveRepositories")
                }
            }
        }
        #if os(macOS)
        .frame(width: 480, height: 520)
        #endif
        .interactiveDismissDisabled(isSaving)
        .task { await reload() }
    }

    private var repositories: some View {
        let rows = selection.rows(in: listing?.repos ?? [], query: query)
        return Section {
            TextField(l10n.tr("Search repositories…"), text: $query)
                .autocorrectionDisabled()
                .accessibilityIdentifier("integrations.github.searchRepositories")
            if listing == nil, error == nil {
                ProgressView().controlSize(.small)
            } else if rows.isEmpty {
                Text(l10n.tr("No repositories found.")).foregroundStyle(.secondary)
            }
            ForEach(rows) { row in
                Toggle(isOn: Binding(get: { selection.contains(row.id) }, set: { _ in selection.toggle(row.id) })) {
                    HStack(spacing: 8) {
                        Text(row.fullName).lineLimit(1).truncationMode(.middle)
                        Spacer(minLength: 4)
                        if let isPrivate = row.isPrivate {
                            GitHubVisibilityBadge(isPrivate: isPrivate, l10n: l10n)
                        } else if listing != nil {
                            Text(l10n.tr("Not listed now")).font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                }
            }
        } footer: {
            VStack(alignment: .leading, spacing: 6) {
                if listing?.truncated == true {
                    Text(l10n.tr("GitHub has more repositories than are shown here."))
                }
                if let installURL {
                    Link(l10n.tr("Add repositories on GitHub"), destination: installURL)
                }
            }
        }
    }

    private func reload() async {
        do {
            listing = try await load()
        } catch is CancellationError {
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func submit() {
        guard let choice = selection.choice(in: listing?.repos ?? []) else { return }
        isSaving = true
        error = nil
        Task {
            let failure = await save(choice)
            isSaving = false
            if let failure { error = failure } else { dismiss() }
        }
    }
}

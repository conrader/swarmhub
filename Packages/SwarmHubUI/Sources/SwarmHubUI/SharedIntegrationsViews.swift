import SwarmHubCore
import SwiftUI

// MARK: - Localization Hook

/// Supplies localized strings from the hosting app bundle (iOS `L10n` or `SwarmHubL10n` in tests).
public struct IntegrationsLocalizer: Sendable {
    public let tr: @Sendable (String) -> String
    public let trCount: @Sendable (String, Int64) -> String
    public let trPairCount: @Sendable (String, Int64, Int64) -> String
    public let trString: @Sendable (String, String) -> String

    public init(
        tr: @escaping @Sendable (String) -> String = { SwarmHubL10n.tr($0) },
        trCount: @escaping @Sendable (String, Int64) -> String = { SwarmHubL10n.tr($0, $1) },
        trPairCount: @escaping @Sendable (String, Int64, Int64) -> String = { SwarmHubL10n.tr($0, $1, $2) },
        trString: @escaping @Sendable (String, String) -> String = { SwarmHubL10n.tr($0, $1) }
    ) {
        self.tr = tr
        self.trCount = trCount
        self.trPairCount = trPairCount
        self.trString = trString
    }
}

// MARK: - Shared Account Status & Access Styling

public enum IntegrationPresentation {
    public static func stateColor(_ state: MobileIntegrationAccountState) -> Color {
        switch state {
        case .connected: return .green
        case .needsReconnect, .needsRepositories: return .orange
        case .off: return .secondary
        case .pairing: return .blue
        case .error: return .red
        }
    }

    public static func accessColor(_ access: MobileIntegrationAccess) -> Color {
        switch access {
        case .none: return .secondary
        case .read: return .blue
        case .draftOnly, .readDraft, .comment: return .indigo
        case .sendOnly, .readSend, .readWrite, .write: return .orange
        }
    }
}

// MARK: - Integrations List Content (Cross-Platform for iOS + macOS Snapshot Rendering)

public struct MobileIntegrationsListContent: View {
    @Bindable public var viewModel: IntegrationsViewModel
    public let l10n: IntegrationsLocalizer
    public let onSelectAccount: (MobileIntegrationAccount) -> Void
    public let onConnectGoogle: (MobileIntegrationProvider, Bool) -> Void

    @Environment(\.colorScheme) private var colorScheme
    @State private var addsWhatsApp = false
    @State private var addsGitHub = false

    public init(
        viewModel: IntegrationsViewModel,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        onSelectAccount: @escaping (MobileIntegrationAccount) -> Void,
        onConnectGoogle: @escaping (MobileIntegrationProvider, Bool) -> Void
    ) {
        self.viewModel = viewModel
        self.l10n = l10n
        self.onSelectAccount = onSelectAccount
        self.onConnectGoogle = onConnectGoogle
    }

    public var body: some View {
        Group {
            switch viewModel.loadState {
            case .idle, .loading:
                VStack(spacing: 12) {
                    ProgressView()
                    Text(l10n.tr("Loading integrations…"))
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(32)
                .accessibilityElement(children: .combine)

            case .offline(let message):
                ContentUnavailableView {
                    Label(l10n.tr("Cannot reach workspace"), systemImage: "wifi.exclamationmark")
                } description: {
                    Text(message)
                } actions: {
                    Button(l10n.tr("Try again")) {
                        Task { await viewModel.loadAll() }
                    }
                    .buttonStyle(.borderedProminent)
                }

            case .olderServer:
                ContentUnavailableView {
                    Label(l10n.tr("Update workspace server"), systemImage: "arrow.triangle.2.circlepath.circle")
                } description: {
                    Text(l10n.tr("This workspace server does not support Integrations yet. Update the server to manage connected accounts on iPhone."))
                } actions: {
                    Button(l10n.tr("Try again")) {
                        Task { await viewModel.loadAll() }
                    }
                    .buttonStyle(.bordered)
                }

            case .loaded:
                loadedContent
            }
        }
    }

    private var loadedContent: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 20) {
                if let banner = viewModel.bannerMessage, !banner.isEmpty {
                    bannerView(message: banner, isError: viewModel.bannerIsError)
                }
                if let revokeURL = viewModel.gitHubRevokeURL {
                    Link(l10n.tr("Also revoke access on GitHub"), destination: revokeURL)
                        .font(.footnote.weight(.semibold))
                        .accessibilityIdentifier("integrations.github.revoke")
                }

                if viewModel.allAccounts.isEmpty {
                    emptyBanner
                } else {
                    sectionHeader(l10n.tr("Connected Accounts"))
                    VStack(spacing: 10) {
                        ForEach(viewModel.allAccounts) { account in
                            Button {
                                onSelectAccount(account)
                            } label: {
                                MobileIntegrationAccountRow(account: account, l10n: l10n)
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("integrations.account.\(account.provider.rawValue).\(account.id)")
                        }
                    }
                }

                sectionHeader(l10n.tr("Services"))
                VStack(spacing: 10) {
                    ForEach(MobileIntegrationProvider.allCases) { provider in
                        providerRow(provider)
                    }
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 14)
        }
        .sheet(isPresented: $addsWhatsApp) {
            WhatsAppSetupSheet(viewModel: viewModel, l10n: l10n)
        }
        .sheet(isPresented: $addsGitHub) {
            if let signIn = viewModel.gitHubSignIn {
                GitHubSignInSheet(
                    model: signIn,
                    appReady: viewModel.listings[.github]?.gitHubAppReady == true,
                    installURL: viewModel.gitHubInstallURL,
                    l10n: l10n
                )
            }
        }
    }

    private var emptyBanner: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(l10n.tr("No accounts connected yet"), systemImage: "link.badge.plus")
                .font(.headline)
            Text(l10n.tr("Connect Gmail, Google Drive, or Google Calendar right from your iPhone, or manage accounts connected on your Mac."))
                .font(.footnote)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
        )
    }

    private func bannerView(message: String, isError: Bool) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: isError ? "exclamationmark.triangle.fill" : "checkmark.circle.fill")
                .foregroundStyle(isError ? Color.orange : Color.green)
                .accessibilityHidden(true)
            Text(message)
                .font(.footnote)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            Button {
                viewModel.clearBanner()
            } label: {
                Image(systemName: "xmark")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .accessibilityLabel(l10n.tr("Dismiss"))
        }
        .padding(12)
        .background((isError ? Color.orange : Color.green).opacity(0.12), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }

    private func sectionHeader(_ title: String) -> some View {
        Text(title)
            .font(.footnote.weight(.semibold))
            .foregroundStyle(.secondary)
            .textCase(.uppercase)
            .padding(.horizontal, 4)
    }

    private func providerRow(_ provider: MobileIntegrationProvider) -> some View {
        let listing = viewModel.listings[provider]
        let accounts = listing?.accounts ?? []
        let isStarting = viewModel.activeOAuthProvider == provider

        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 12) {
                SharedIntegrationLogo(provider: provider, size: 40)
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 6) {
                        Text(provider.displayName)
                            .font(.headline)
                            .foregroundStyle(.primary)
                        if !accounts.isEmpty {
                            Text("\(accounts.count)")
                                .font(.caption.weight(.semibold).monospacedDigit())
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 7)
                                .padding(.vertical, 2)
                                .background(Color.primary.opacity(0.08), in: Capsule())
                        }
                    }
                    Text(l10n.tr(provider.summaryKey))
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 8)
                if provider.isGoogle {
                    Button {
                        onConnectGoogle(provider, provider == .gmail)
                    } label: {
                        if isStarting {
                            ProgressView().controlSize(.small)
                        } else {
                            Text(l10n.tr("Connect"))
                                .font(.subheadline.weight(.semibold))
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(
                        viewModel.isBusy
                        || listing?.unsupportedByServer == true
                        || listing?.ready == false
                        || listing?.vaultReady == false
                    )
                    .accessibilityLabel(l10n.trString("Connect %@", provider.displayName))
                    .accessibilityIdentifier("integrations.connect.\(provider.rawValue)")
                } else if provider == .whatsapp, viewModel.whatsAppBackend != nil {
                    Button {
                        addsWhatsApp = true
                    } label: {
                        Text(l10n.tr("Add"))
                            .font(.subheadline.weight(.semibold))
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(viewModel.isBusy || listing?.ready != true)
                    .accessibilityLabel(l10n.tr("Add WhatsApp number"))
                    .accessibilityIdentifier("integrations.connect.\(provider.rawValue)")
                } else if provider == .github, viewModel.gitHubSignIn != nil {
                    Button {
                        viewModel.clearBanner()
                        addsGitHub = true
                    } label: {
                        Text(l10n.tr("Connect"))
                            .font(.subheadline.weight(.semibold))
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(viewModel.isBusy || listing?.ready != true || listing?.vaultReady == false)
                    .accessibilityLabel(l10n.trString("Connect %@", provider.displayName))
                    .accessibilityIdentifier("integrations.connect.\(provider.rawValue)")
                }
            }

            if listing?.unsupportedByServer == true {
                noteRow(icon: "arrow.triangle.2.circlepath", text: l10n.tr("Update the workspace server to use this integration."))
            } else if let loadError = listing?.loadError {
                noteRow(icon: "exclamationmark.triangle", text: loadError, tint: .orange)
            } else if provider.isGoogle, let listing, (!listing.vaultReady || !listing.ready) {
                noteRow(
                    icon: "info.circle",
                    text: !listing.vaultReady
                        ? l10n.tr("The Vault is not set up on the workspace server yet. Set it up there before connecting.")
                        : l10n.tr("Google sign-in is not set up on this server yet. Set it up in SwarmHub for Mac.")
                )
            } else if provider == .github, listing?.vaultReady == false {
                noteRow(
                    icon: "info.circle",
                    text: l10n.tr("The Vault is not set up on the workspace server yet. Set it up there before connecting.")
                )
            } else if provider == .whatsapp, listing?.ready == false {
                noteRow(icon: "info.circle", text: listing?.bridgeHint ?? l10n.tr("WhatsApp is not set up on this server yet."))
            } else if let macNoteKey = provider.macOnlyConnectReasonKey {
                noteRow(icon: "laptopcomputer", text: l10n.tr(macNoteKey))
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
        )
    }

    private func noteRow(icon: String, text: String, tint: Color = .secondary) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: icon)
                .font(.caption)
                .foregroundStyle(tint)
                .padding(.top, 2)
                .accessibilityHidden(true)
            Text(text)
                .font(.caption)
                .foregroundStyle(tint == .secondary ? Color.secondary : tint)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

public struct MobileIntegrationAccountRow: View {
    public let account: MobileIntegrationAccount
    public let l10n: IntegrationsLocalizer
    @Environment(\.colorScheme) private var colorScheme

    public init(account: MobileIntegrationAccount, l10n: IntegrationsLocalizer = IntegrationsLocalizer()) {
        self.account = account
        self.l10n = l10n
    }

    public var body: some View {
        let state = account.state
        let stateColor = IntegrationPresentation.stateColor(state)

        HStack(alignment: .top, spacing: 12) {
            SharedIntegrationLogo(provider: account.provider, size: 42)
            VStack(alignment: .leading, spacing: 5) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(account.name)
                        .font(.headline)
                        .foregroundStyle(.primary)
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Image(systemName: "chevron.right")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.tertiary)
                        .accessibilityHidden(true)
                }

                Text(account.provider.displayName)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)

                if let owner = account.whatsApp?.ownerBotName {
                    Label(l10n.trString("Belongs to %@", owner), systemImage: "person.crop.circle.badge.checkmark")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.primary)
                }

                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 8) {
                        statusPill(state: state, color: stateColor)
                        accessBadge
                        botsBadge
                    }
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 8) {
                            statusPill(state: state, color: stateColor)
                            accessBadge
                        }
                        botsBadge
                    }
                }

                if let detail = state.detailMessage, !detail.isEmpty {
                    Text(detail)
                        .font(.caption)
                        .foregroundStyle(stateColor)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
        )
        .accessibilityElement(children: .combine)
        .accessibilityLabel(accessibilitySummary)
    }

    private func statusPill(state: MobileIntegrationAccountState, color: Color) -> some View {
        HStack(spacing: 5) {
            Circle()
                .fill(color)
                .frame(width: 7, height: 7)
                .accessibilityHidden(true)
            Text(l10n.tr(state.badgeKey))
                .font(.caption.weight(.semibold))
                .foregroundStyle(color)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(color.opacity(0.12), in: Capsule())
    }

    private var accessBadge: some View {
        Text(l10n.tr(account.accessLevelBadgeKey))
            .font(.caption.weight(.medium))
            .foregroundStyle(.secondary)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(Color.primary.opacity(0.07), in: Capsule())
    }

    private var botsBadge: some View {
        let count = account.grantedBotCount
        let text = count == 0
            ? l10n.tr("No bots")
            : (count == 1 ? l10n.tr("1 bot") : l10n.trCount("%lld bots", Int64(count)))
        return Text(text)
            .font(.caption.monospacedDigit())
            .foregroundStyle(.secondary)
    }

    private var accessibilitySummary: String {
        var parts = [
            account.provider.displayName,
            account.name,
            l10n.tr(account.state.badgeKey),
            l10n.tr(account.accessLevelBadgeKey),
        ]
        if let owner = account.whatsApp?.ownerBotName {
            parts.append(l10n.trString("Belongs to %@", owner))
        }
        if let detail = account.state.detailMessage, !detail.isEmpty {
            parts.append(detail)
        }
        return parts.joined(separator: ", ")
    }
}

// MARK: - Account Detail View (Cross-Platform for iOS + macOS Snapshot Rendering)

public struct MobileIntegrationDetailContent: View {
    @Bindable public var viewModel: IntegrationsViewModel
    public let provider: MobileIntegrationProvider
    public let accountID: String
    public let l10n: IntegrationsLocalizer
    public let onReconnectGoogle: (MobileIntegrationAccount, Bool) -> Void
    public let onManageBotAccess: (MobileIntegrationAccount) -> Void
    public let onAccountRemoved: () -> Void

    @Environment(\.colorScheme) private var colorScheme
    @State private var confirmsDisconnect = false
    @State private var confirmsRemove = false
    @State private var showsDefaultsEditor = false
    @State private var linksWhatsApp = false
    @State private var signsInToGitHub = false

    public init(
        viewModel: IntegrationsViewModel,
        provider: MobileIntegrationProvider,
        accountID: String,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        onReconnectGoogle: @escaping (MobileIntegrationAccount, Bool) -> Void,
        onManageBotAccess: @escaping (MobileIntegrationAccount) -> Void,
        onAccountRemoved: @escaping () -> Void = {}
    ) {
        self.viewModel = viewModel
        self.provider = provider
        self.accountID = accountID
        self.l10n = l10n
        self.onReconnectGoogle = onReconnectGoogle
        self.onManageBotAccess = onManageBotAccess
        self.onAccountRemoved = onAccountRemoved
    }

    private var account: MobileIntegrationAccount? {
        viewModel.account(provider: provider, id: accountID)
    }

    public var body: some View {
        if let account {
            detailBody(account)
        } else {
            ContentUnavailableView {
                Label(l10n.tr("Account unavailable"), systemImage: "link.badge.plus")
            } description: {
                Text(l10n.tr("This account was disconnected or removed."))
            }
        }
    }

    private func detailBody(_ account: MobileIntegrationAccount) -> some View {
        let state = account.state
        let stateColor = IntegrationPresentation.stateColor(state)
        let bots = viewModel.botNames(for: provider, account: account)
        let counts = MobileBotAccessPlan.counts(for: bots, in: account)

        return ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                // Header card
                VStack(alignment: .leading, spacing: 12) {
                    HStack(alignment: .center, spacing: 12) {
                        SharedIntegrationLogo(provider: account.provider, size: 48)
                        VStack(alignment: .leading, spacing: 4) {
                            Text(account.name)
                                .font(.title3.weight(.semibold))
                                .fixedSize(horizontal: false, vertical: true)
                            HStack(spacing: 8) {
                                Text(account.provider.displayName)
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                Text(l10n.tr(account.accessLevelBadgeKey))
                                    .font(.caption.weight(.semibold))
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 2)
                                    .background(Color.primary.opacity(0.08), in: Capsule())
                            }
                        }
                        Spacer(minLength: 0)
                    }

                    if let owner = account.whatsApp?.ownerBotName {
                        Label(l10n.trString("Belongs to %@", owner), systemImage: "person.crop.circle.badge.checkmark")
                            .font(.subheadline.weight(.semibold))
                    }

                    HStack(spacing: 8) {
                        Circle().fill(stateColor).frame(width: 8, height: 8).accessibilityHidden(true)
                        Text(l10n.tr(state.badgeKey))
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(stateColor)
                        if let chats = account.chatCount, let messages = account.messageCount {
                            Text("·")
                                .foregroundStyle(.secondary)
                            Text(l10n.trPairCount("%lld chats · %lld messages", chats, messages))
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                    }

                    if let issue = state.detailMessage, !issue.isEmpty {
                        HStack(alignment: .top, spacing: 8) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(stateColor)
                                .accessibilityHidden(true)
                            Text(issue)
                                .font(.footnote)
                                .foregroundStyle(.primary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(stateColor.opacity(0.10), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }

                    if let feedback = viewModel.accountFeedback[account.id], !feedback.isEmpty {
                        let isErr = viewModel.accountFeedbackIsError[account.id] == true
                        HStack(alignment: .top, spacing: 8) {
                            Image(systemName: isErr ? "exclamationmark.circle.fill" : "checkmark.circle.fill")
                                .foregroundStyle(isErr ? Color.orange : Color.green)
                                .accessibilityHidden(true)
                            Text(feedback)
                                .font(.footnote)
                                .foregroundStyle(.primary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background((isErr ? Color.orange : Color.green).opacity(0.10), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }
                }
                .padding(16)
                .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
                )

                // Primary actions card
                VStack(alignment: .leading, spacing: 12) {
                    Text(l10n.tr("Connection"))
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .textCase(.uppercase)

                    if account.provider == .github { gitHubActions(account) }

                    if account.isGoogle {
                        // Gmail reconnect grants reading, sending & drafts by default.
                        let reconnectElevated = account.provider == .gmail ? true : account.elevatedAccess
                        Button {
                            onReconnectGoogle(account, reconnectElevated)
                        } label: {
                            HStack {
                                if viewModel.activeOAuthProvider == account.provider {
                                    ProgressView().controlSize(.small)
                                } else {
                                    Image(systemName: "arrow.triangle.2.circlepath")
                                }
                                Text(l10n.tr("Reconnect"))
                                Spacer()
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(state == .connected ? .accentColor : .orange)
                        .disabled(viewModel.isBusy)
                        .accessibilityIdentifier("integrations.detail.reconnect")

                        if account.provider == .gmail {
                            Text(l10n.tr("Reconnecting Gmail grants reading, sending, and drafts in place without losing bot access."))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        } else if !account.elevatedAccess {
                            Button {
                                onReconnectGoogle(account, true)
                            } label: {
                                Label(l10n.tr("Authorize write access"), systemImage: "lock.open")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .buttonStyle(.bordered)
                            .disabled(viewModel.isBusy)
                        }
                    } else {
                        if linksOnPhone(account) {
                            linkWhatsAppButton(account)
                        } else if !account.isConnected && account.macOnlyReconnectReasonKey == nil {
                            Button {
                                Task { await viewModel.connectMessagingAccount(account) }
                            } label: {
                                Label(l10n.tr("Reconnect"), systemImage: "arrow.triangle.2.circlepath")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(viewModel.isBusy)
                        }
                        if account.canSync {
                            Button {
                                Task { await viewModel.syncMessagingAccount(account) }
                            } label: {
                                Label(l10n.tr("Sync Now"), systemImage: "arrow.clockwise")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .buttonStyle(.bordered)
                            .disabled(viewModel.isBusy)
                        }
                        if let macNoteKey = account.macOnlyReconnectReasonKey {
                            Label(l10n.tr(macNoteKey), systemImage: "laptopcomputer")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }

                    Button {
                        Task { await viewModel.testAccount(account) }
                    } label: {
                        HStack {
                            Image(systemName: "checkmark.shield")
                            Text(l10n.tr("Test Connection"))
                            Spacer()
                            if viewModel.isBusy && viewModel.activeOAuthProvider == nil {
                                ProgressView().controlSize(.small)
                            }
                        }
                    }
                    .buttonStyle(.bordered)
                    .disabled(viewModel.isBusy || account.isLoggedOut)
                    .accessibilityIdentifier("integrations.detail.test")

                    Divider()

                    // Non-optimistic server-confirmed toggle
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(l10n.tr("Enabled"))
                                .font(.body)
                            Text(account.enabled ? l10n.tr("Bots with access can use this account.") : l10n.tr("Account is turned off."))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Toggle(
                            l10n.tr("Enabled"),
                            isOn: Binding(
                                get: { account.enabled },
                                set: { next in
                                    Task { await viewModel.setEnabled(account, enabled: next) }
                                }
                            )
                        )
                        .labelsHidden()
                        .disabled(viewModel.isBusy || account.isLoggedOut)
                        .accessibilityIdentifier("integrations.detail.enabled")
                    }

                    if !account.isGoogle && account.provider != .github && !account.isLoggedOut {
                        Toggle(
                            l10n.tr("Include group chats"),
                            isOn: Binding(
                                get: { account.ingestGroups },
                                set: { next in
                                    Task { await viewModel.setIngestGroups(account, enabled: next) }
                                }
                            )
                        )
                        .disabled(viewModel.isBusy)

                        if let selfChat = account.selfChatDrafts {
                            Toggle(
                                l10n.tr("Show drafts in my own chat"),
                                isOn: Binding(
                                    get: { selfChat },
                                    set: { next in
                                        Task { await viewModel.setWhatsAppSelfChatDrafts(account, enabled: next) }
                                    }
                                )
                            )
                            .disabled(viewModel.isBusy)
                        }
                    }

                    if account.defaults != nil {
                        Button {
                            showsDefaultsEditor = true
                        } label: {
                            HStack {
                                Label(l10n.tr("Edit Defaults"), systemImage: "slider.horizontal.3")
                                Spacer()
                                Image(systemName: "chevron.right")
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.tertiary)
                            }
                        }
                        .buttonStyle(.plain)
                        .disabled(viewModel.isBusy)
                    }
                }
                .padding(16)
                .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
                )

                whatsAppSections(account)

                // Bot access card
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        Text(l10n.tr("Bot Access"))
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .textCase(.uppercase)
                        Spacer()
                        Text(l10n.trPairCount("%lld of %lld granted", Int64(counts.granted), Int64(counts.total)))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }

                    let grantedList = bots.filter { account.access(for: $0) != .none }
                    if grantedList.isEmpty {
                        Text(l10n.tr("No bots have access to this account yet."))
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                    } else {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(grantedList.prefix(5), id: \.self) { bot in
                                let level = account.access(for: bot)
                                HStack {
                                    Text(bot)
                                        .font(.subheadline.weight(.medium))
                                    Spacer()
                                    Text(l10n.tr(level.labelKey(for: account.provider)))
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(IntegrationPresentation.accessColor(level))
                                }
                            }
                            if grantedList.count > 5 {
                                Text(l10n.trCount("+%lld more", Int64(grantedList.count - 5)))
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }

                    Button {
                        onManageBotAccess(account)
                    } label: {
                        HStack {
                            Label(l10n.tr("Manage Bot Access"), systemImage: "person.2.badge.key")
                            Spacer()
                            Image(systemName: "chevron.right")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.tertiary)
                        }
                    }
                    .buttonStyle(.bordered)
                    .disabled(viewModel.isBusy || bots.isEmpty)
                    .accessibilityIdentifier("integrations.detail.botAccess")
                }
                .padding(16)
                .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
                )

                // Destructive actions card
                VStack(alignment: .leading, spacing: 10) {
                    if account.isGoogle || account.provider == .github {
                        Button(role: .destructive) {
                            confirmsDisconnect = true
                        } label: {
                            Label(l10n.tr("Disconnect Account"), systemImage: "trash")
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .buttonStyle(.bordered)
                        .disabled(viewModel.isBusy)
                        .accessibilityIdentifier("integrations.detail.disconnect")
                    } else if account.provider == .whatsapp {
                        if account.canPause {
                            Button(role: .destructive) {
                                confirmsDisconnect = true
                            } label: {
                                Label(l10n.tr("Disconnect"), systemImage: "pause.circle")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .buttonStyle(.bordered)
                            .disabled(viewModel.isBusy)
                        }
                        Button(role: .destructive) {
                            confirmsRemove = true
                        } label: {
                            Label(l10n.tr("Log Out & Remove"), systemImage: "trash")
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .buttonStyle(.bordered)
                        .disabled(viewModel.isBusy)
                    } else {
                        if account.isConnected || account.requiresTakeControl {
                            Button(role: .destructive) {
                                confirmsDisconnect = true
                            } label: {
                                Label(l10n.tr("Disconnect"), systemImage: "pause.circle")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .buttonStyle(.bordered)
                            .disabled(viewModel.isBusy)
                        }
                        Button(role: .destructive) {
                            confirmsRemove = true
                        } label: {
                            Label(l10n.tr("Remove Account"), systemImage: "trash")
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .buttonStyle(.bordered)
                        .disabled(viewModel.isBusy)
                    }
                }
                .padding(16)
                .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
                )
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 14)
        }
        .confirmationDialog(
            l10n.tr("Disconnect account?"),
            isPresented: $confirmsDisconnect,
            titleVisibility: .visible
        ) {
            Button(l10n.tr("Disconnect"), role: .destructive) {
                Task {
                    let ok = await viewModel.disconnectAccount(account)
                    if ok && (account.isGoogle || account.provider == .github) {
                        onAccountRemoved()
                    }
                }
            }
            Button(l10n.tr("Cancel"), role: .cancel) {}
        } message: {
            Text(
                account.isGoogle || account.provider == .github
                    ? l10n.trString("Bots will lose access to %@ until you connect it again.", account.name)
                    : l10n.tr("Disconnect temporarily while keeping this account saved so you can reconnect later.")
            )
        }
        .confirmationDialog(
            l10n.tr("Remove account?"),
            isPresented: $confirmsRemove,
            titleVisibility: .visible
        ) {
            Button(
                account.provider == .whatsapp ? l10n.tr("Log Out & Remove") : l10n.tr("Remove"),
                role: .destructive
            ) {
                Task {
                    // Logging out keeps a bot's number and its history. Here the person asked to remove it.
                    let ok = account.provider == .whatsapp && account.whatsApp?.isBotOwned != true
                        ? await viewModel.logoutWhatsApp(account)
                        : await viewModel.removeAccount(account)
                    if ok {
                        onAccountRemoved()
                    }
                }
            }
            Button(l10n.tr("Cancel"), role: .cancel) {}
        } message: {
            Text(l10n.trString("Bots will lose access to %@, and its stored credentials and synced messages will be removed.", account.name))
        }
        .sheet(isPresented: $showsDefaultsEditor) {
            if let defaults = account.defaults {
                MobileDefaultsEditorSheet(
                    account: account,
                    defaults: defaults,
                    l10n: l10n,
                    onSave: { edited in
                        if await viewModel.setDefaults(account, defaults: edited) { return nil }
                        return viewModel.accountFeedback[account.id] ?? ""
                    }
                )
            }
        }
        .sheet(isPresented: $linksWhatsApp) {
            WhatsAppSetupSheet(viewModel: viewModel, relinking: account, l10n: l10n)
        }
        .sheet(isPresented: $signsInToGitHub) {
            if let signIn = viewModel.gitHubSignIn {
                GitHubSignInSheet(
                    model: signIn,
                    appReady: viewModel.listings[.github]?.gitHubAppReady == true,
                    installURL: viewModel.gitHubInstallURL,
                    tokenAccountID: account.gitHubAuth == .pat ? account.id : nil,
                    l10n: l10n
                )
            }
        }
    }

    /// Choosing repositories at GitHub, and signing in again. Both keep the bots' rights.
    @ViewBuilder private func gitHubActions(_ account: MobileIntegrationAccount) -> some View {
        if account.gitHubAuth == .app, let installURL = viewModel.gitHubInstallURL {
            if account.state == .needsRepositories {
                Text(l10n.tr("Signed in. Now choose which repositories SwarmHub may see on GitHub."))
                    .font(.footnote)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Link(destination: installURL) {
                Label(l10n.tr("Choose repositories"), systemImage: "folder.badge.gearshape")
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .buttonStyle(.bordered)
            .accessibilityIdentifier("integrations.detail.chooseRepositories")
        }
        Button {
            signsInToGitHub = true
        } label: {
            Label(
                l10n.tr(account.gitHubAuth == .pat ? "Replace token" : "Reconnect"),
                systemImage: "arrow.triangle.2.circlepath"
            )
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .buttonStyle(.bordered)
        .disabled(viewModel.isBusy)
        .accessibilityIdentifier("integrations.detail.reconnect")
        if account.gitHubAuth == .pat { GitHubTokenLimitsNote(l10n: l10n) }
    }

    /// A WhatsApp number no phone is linked to: this screen shows the QR code or the code to type.
    private func linksOnPhone(_ account: MobileIntegrationAccount) -> Bool {
        account.provider == .whatsapp && viewModel.whatsAppBackend != nil && !account.isLoggedOut
            && (account.isUnlinked || account.whatsApp?.needsRelink == true || account.whatsApp?.status == "pairing")
    }

    private func linkWhatsAppButton(_ account: MobileIntegrationAccount) -> some View {
        Button {
            linksWhatsApp = true
        } label: {
            Label(
                l10n.tr(account.isUnlinked ? "Link this number" : "Link again"),
                systemImage: "qrcode"
            )
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .buttonStyle(.borderedProminent)
        .disabled(viewModel.isBusy)
        .accessibilityIdentifier("integrations.detail.linkWhatsApp")
    }

    @ViewBuilder private func whatsAppSections(_ account: MobileIntegrationAccount) -> some View {
        if let number = account.whatsApp, number.isBotOwned {
            whatsAppCard("Bot’s number") {
                WhatsAppNumberSettings(
                    account: number,
                    bots: viewModel.listings[.whatsapp]?.bots ?? [],
                    numbers: viewModel.accounts(for: .whatsapp).compactMap(\.whatsApp),
                    l10n: l10n,
                    save: { change in Task { await viewModel.updateWhatsApp(account, change) } }
                )
                .disabled(viewModel.isBusy)
            }
            if let backend = viewModel.whatsAppBackend {
                whatsAppCard("Contacts") {
                    WhatsAppContactsView(
                        backend: backend,
                        accountID: account.id,
                        requests: number.contactRequests,
                        l10n: l10n,
                        onChanged: { Task { await viewModel.refresh(provider: .whatsapp) } }
                    )
                    .id(account.id)
                    .buttonStyle(.bordered)
                }
            }
        } else if account.provider == .whatsapp {
            WhatsAppCoverageNote(l10n: l10n)
                .padding(.horizontal, 4)
        }
    }

    private func whatsAppCard(_ titleKey: String, @ViewBuilder _ content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(l10n.tr(titleKey))
                .font(.footnote.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(.uppercase)
            content()
        }
        .padding(16)
        .background(SwarmHubPalette.card.color(for: colorScheme), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .strokeBorder(SwarmHubPalette.separator.color(for: colorScheme), lineWidth: 0.75)
        )
    }
}

// MARK: - Searchable Per-Bot Access Manager (~50+ bots)

public struct MobileBotAccessContent: View {
    @Bindable public var viewModel: IntegrationsViewModel
    public let provider: MobileIntegrationProvider
    public let accountID: String
    public let l10n: IntegrationsLocalizer

    @State private var searchQuery = ""
    @State private var filter: MobileBotAccessFilter = .all
    @State private var confirmsRevokeAll = false
    @State private var repoTarget: RepoTarget?

    /// The bot whose repositories are being chosen, and the tier to save with them.
    private struct RepoTarget: Identifiable {
        let bot: String
        let access: MobileIntegrationAccess
        var id: String { bot }
    }

    public init(
        viewModel: IntegrationsViewModel,
        provider: MobileIntegrationProvider,
        accountID: String,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer()
    ) {
        self.viewModel = viewModel
        self.provider = provider
        self.accountID = accountID
        self.l10n = l10n
    }

    public var body: some View {
        if let account = viewModel.account(provider: provider, id: accountID) {
            content(for: account)
        } else {
            ContentUnavailableView(
                l10n.tr("Account unavailable"),
                systemImage: "person.2.slash"
            )
        }
    }

    private func content(for account: MobileIntegrationAccount) -> some View {
        let allBots = viewModel.botNames(for: provider, account: account)
        let counts = MobileBotAccessPlan.counts(for: allBots, in: account)
        let visible = MobileBotAccessPlan.filteredBots(allBots, in: account, filter: filter, query: searchQuery)
        let revokeUpdates = MobileBotAccessPlan.setAccess(.none, for: visible, in: account)

        return List {
            Section {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                    TextField(l10n.tr("Search bots…"), text: $searchQuery)
                        .accessibilityIdentifier("integrations.botAccess.search")
                    if !searchQuery.isEmpty {
                        Button {
                            searchQuery = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(l10n.tr("Clear search"))
                    }
                }

                Picker(l10n.tr("Filter bots"), selection: $filter) {
                    Text(l10n.trCount("All (%lld)", Int64(counts.total))).tag(MobileBotAccessFilter.all)
                    Text(l10n.trCount("Granted (%lld)", Int64(counts.granted))).tag(MobileBotAccessFilter.granted)
                    Text(l10n.trCount("No access (%lld)", Int64(counts.noAccess))).tag(MobileBotAccessFilter.noAccess)
                }
                .pickerStyle(.segmented)

                if let feedback = viewModel.accountFeedback[account.id], !feedback.isEmpty {
                    let isErr = viewModel.accountFeedbackIsError[account.id] == true
                    Label(feedback, systemImage: isErr ? "exclamationmark.triangle" : "checkmark.circle")
                        .font(.footnote)
                        .foregroundStyle(isErr ? Color.orange : Color.green)
                }
                if provider == .github { GitHubRightsNote(l10n: l10n) }
            }

            if !visible.isEmpty {
                Section {
                    if !revokeUpdates.isEmpty {
                        Button(role: .destructive) {
                            confirmsRevokeAll = true
                        } label: {
                            Label(l10n.tr("Revoke matching access"), systemImage: "xmark.shield")
                        }
                        .disabled(viewModel.isBusy)
                    }
                }
            }

            Section {
                if visible.isEmpty {
                    Text(l10n.tr("No bots match your search."))
                        .font(.callout)
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(visible, id: \.self) { bot in
                        botRow(bot: bot, account: account)
                    }
                }
            } header: {
                Text(l10n.trPairCount("%lld of %lld granted", Int64(counts.granted), Int64(counts.total)))
            }
        }
        .confirmationDialog(
            l10n.tr("Revoke bot access?"),
            isPresented: $confirmsRevokeAll,
            titleVisibility: .visible
        ) {
            Button(l10n.tr("Revoke"), role: .destructive) {
                Task { await viewModel.applyBulkBotAccess(account: account, updates: revokeUpdates) }
            }
            Button(l10n.tr("Cancel"), role: .cancel) {}
        } message: {
            Text(l10n.trCount("This removes access for %lld matching bots.", Int64(revokeUpdates.count)))
        }
        .sheet(item: $repoTarget) { target in
            GitHubRepoPickerSheet(
                botName: target.bot,
                grant: account.grant(for: target.bot),
                installURL: account.gitHubAuth == .app ? viewModel.gitHubInstallURL : nil,
                l10n: l10n,
                load: { [viewModel] in
                    guard let backend = viewModel.gitHubBackend else { throw IntegrationsAPIError.olderServer }
                    return try await backend.listGitHubRepos(accountID: account.id)
                },
                save: { [viewModel] repos in
                    await viewModel.setGitHubAccess(
                        account: account, botName: target.bot, access: target.access, repos: repos
                    )
                }
            )
        }
    }

    private func botRow(bot: String, account: MobileIntegrationAccount) -> some View {
        let current = account.access(for: bot)
        let choices = account.provider.accessChoices(for: account, current: current)
        let isUpdating = viewModel.pendingBotNames.contains(bot)

        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Text(bot)
                    .font(.body.weight(.medium))
                    .lineLimit(2)
                Spacer(minLength: 8)
                if isUpdating {
                    ProgressView().controlSize(.small)
                }
                Picker(
                    bot,
                    selection: Binding(
                        get: { current },
                        set: { next in
                            guard next != current else { return }
                            if account.asksForRepositories(botName: bot, access: next) {
                                repoTarget = RepoTarget(bot: bot, access: next)
                                return
                            }
                            Task { await viewModel.setBotAccess(account: account, botName: bot, access: next) }
                        }
                    )
                ) {
                    ForEach(choices) { choice in
                        Text(l10n.tr(choice.labelKey(for: account.provider))).tag(choice)
                    }
                }
                .labelsHidden()
                .disabled(viewModel.isBusy || isUpdating)
            }

            if account.provider == .github && current != .none {
                Button {
                    repoTarget = RepoTarget(bot: bot, access: current)
                } label: {
                    HStack(spacing: 6) {
                        GitHubRepoSummary(grant: account.grant(for: bot), l10n: l10n)
                        Spacer(minLength: 4)
                        Text(l10n.tr("Edit")).font(.footnote).foregroundStyle(.tint)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(viewModel.isBusy || isUpdating)
                .accessibilityIdentifier("integrations.botAccess.repositories.\(bot)")
            }

            if account.ingestGroups && current != .none {
                Toggle(
                    l10n.tr("Allow group chats"),
                    isOn: Binding(
                        get: { account.allowGroups(for: bot) },
                        set: { allow in
                            Task {
                                await viewModel.setBotAccess(
                                    account: account,
                                    botName: bot,
                                    access: current,
                                    allowGroups: allow
                                )
                            }
                        }
                    )
                )
                .font(.footnote)
                .disabled(viewModel.isBusy || isUpdating)
            }
        }
        .padding(.vertical, 2)
    }
}

private struct MobileDefaultsEditorSheet: View {
    let account: MobileIntegrationAccount
    let defaults: MobileIntegrationDefaults
    let l10n: IntegrationsLocalizer
    /// Returns nil once the server saved it, or the reason why not.
    let onSave: (MobileIntegrationDefaults) async -> String?

    @Environment(\.dismiss) private var dismiss
    @State private var primaryField = ""
    @State private var timezoneField = ""
    @State private var saving = false
    @State private var problem: String?

    private var edited: MobileIntegrationDefaults? {
        switch defaults {
        case .calendar: MobileIntegrationDefaults(calendarID: primaryField, timezone: timezoneField)
        case .drive: MobileIntegrationDefaults(driveFolderID: primaryField)
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                switch defaults {
                case .calendar:
                    Section(l10n.tr("Google Calendar Defaults")) {
                        TextField(l10n.tr("Default calendar ID"), text: $primaryField)
                        TextField(l10n.tr("Time zone (e.g. UTC)"), text: $timezoneField)
                    }
                case .drive:
                    Section(l10n.tr("Google Drive Defaults")) {
                        TextField(l10n.tr("Default folder ID (optional)"), text: $primaryField)
                    }
                }
                if let problem {
                    Label(problem, systemImage: "exclamationmark.triangle")
                        .font(.footnote)
                        .foregroundStyle(.orange)
                }
            }
            .navigationTitle(l10n.tr("Edit Defaults"))
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(l10n.tr("Cancel")) { dismiss() }
                        .disabled(saving)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(l10n.tr("Save")) {
                        guard let edited, !saving else { return }
                        saving = true
                        Task {
                            defer { saving = false }
                            problem = await onSave(edited)
                            if problem == nil { dismiss() }
                        }
                    }
                    .disabled(saving || edited == nil)
                }
            }
            .onAppear {
                switch defaults {
                case .calendar(let id, let tz):
                    primaryField = id
                    timezoneField = tz
                case .drive(let folder):
                    primaryField = folder ?? ""
                }
            }
        }
    }
}

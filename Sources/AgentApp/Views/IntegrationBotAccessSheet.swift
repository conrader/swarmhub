import SwarmHubCore
import SwarmHubUI
import SwiftUI

/// Wraps compact permission chips cleanly across rows inside an account card.
struct IntegrationChipFlow: Layout {
    var spacing: CGFloat = 8
    var rowSpacing: CGFloat = 8

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        var x: CGFloat = 0
        var y: CGFloat = 0
        var rowHeight: CGFloat = 0
        var usedWidth: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if x > 0, x + size.width > maxWidth {
                x = 0
                y += rowHeight + rowSpacing
                rowHeight = 0
            }
            usedWidth = max(usedWidth, x + size.width)
            x += size.width + spacing
            rowHeight = max(rowHeight, size.height)
        }
        return CGSize(width: usedWidth, height: y + rowHeight)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        var y = bounds.minY
        var rowHeight: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if x > bounds.minX, x + size.width > bounds.maxX {
                x = bounds.minX
                y += rowHeight + rowSpacing
                rowHeight = 0
            }
            subview.place(at: CGPoint(x: x, y: y), proposal: ProposedViewSize(size))
            x += size.width + spacing
            rowHeight = max(rowHeight, size.height)
        }
    }
}

/// Compact avatar badge for a bot in Integration permission rows (uses live `BotAvatar` when known).
struct IntegrationBotAvatarBadge: View {
    let name: String
    let bot: Bot?
    var size: CGFloat = 26

    private var tint: Color {
        let palette: [Color] = [AppColor.sky, .indigo, .teal, .orange, .pink, .mint, .purple]
        let hash = name.lowercased().utf8.reduce(0) { ($0 &* 31) &+ Int($1) }
        return palette[abs(hash) % palette.count]
    }

    var body: some View {
        if let bot {
            BotAvatar(bot: bot, size: size)
        } else {
            let initial = name.trimmingCharacters(in: .whitespacesAndNewlines).first.map { String($0).uppercased() } ?? "?"
            Circle()
                .fill(tint.opacity(0.16))
                .frame(width: size, height: size)
                .overlay {
                    Text(initial)
                        .font(.system(size: max(11, size * 0.45), weight: .semibold))
                        .foregroundStyle(tint)
                }
                .accessibilityHidden(true)
        }
    }
}

/// Semantic tint for an integration access badge so elevated send/write levels stand out cleanly from read-only.
func integrationAccessTone(_ access: IntegrationAccess) -> Color {
    switch access {
    case .none: return .secondary
    case .read: return AppColor.sky
    case .draftOnly, .readDraft, .comment: return .indigo
    case .sendOnly, .readSend, .readWrite, .write: return .orange
    }
}

/// Collapsed per-account Bot Access summary shown directly on every account card (replacing 35+ inline rows).
struct IntegrationBotAccessSummary: View {
    let provider: IntegrationProvider
    let account: IntegrationAccount
    let bots: [String]
    let disabled: Bool
    let onManage: () -> Void

    private static let maxVisibleChips = 6

    var body: some View {
        let granted = IntegrationBotAccessPlan.grantedEntries(for: bots, in: account)
        let counts = IntegrationBotAccessPlan.counts(for: bots, in: account)
        let visibleChips = Array(granted.prefix(Self.maxVisibleChips))
        let overflowCount = max(0, granted.count - visibleChips.count)

        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 10) {
                Text(L10n.tr("Bot Access"))
                    .font(.headline)
                if counts.total > 0 {
                    Text(L10n.tr("%lld of %lld granted", Int64(counts.granted), Int64(counts.total)))
                        .font(.caption.monospacedDigit().weight(.medium))
                        .foregroundStyle(counts.granted > 0 ? Color.primary : Color.secondary)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Color.primary.opacity(0.07), in: Capsule())
                }
                Spacer(minLength: 8)
                Button(action: onManage) {
                    Label(
                        counts.total > 0
                            ? L10n.tr("Manage access (%lld of %lld)", Int64(counts.granted), Int64(counts.total))
                            : L10n.tr("Manage access"),
                        systemImage: "person.2.badge.key"
                    )
                }
                .font(.callout.weight(.medium))
                .disabled(disabled || bots.isEmpty)
                .accessibilityIdentifier("integrations.manageAccess.\(provider.rawValue).\(account.id)")
            }

            if bots.isEmpty {
                Text(L10n.tr("No bots registered on this server yet."))
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else if granted.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(L10n.tr("No bots granted access yet."))
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    if provider == .messenger {
                        Text("Recommended: grant bots Read & Draft so replies are queued for your approval before sending.")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            } else {
                IntegrationChipFlow(spacing: 8, rowSpacing: 8) {
                    ForEach(visibleChips, id: \.bot) { entry in
                        let tone = integrationAccessTone(entry.access)
                        HStack(spacing: 5) {
                            Circle()
                                .fill(tone)
                                .frame(width: 6, height: 6)
                                .accessibilityHidden(true)
                            Text(entry.bot)
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(.primary)
                            Text("·")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                            Text(entry.access.title(for: provider))
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(tone.opacity(0.10), in: Capsule())
                        .overlay {
                            Capsule().strokeBorder(tone.opacity(0.22), lineWidth: 1)
                        }
                    }
                    if overflowCount > 0 {
                        Button(action: onManage) {
                            Text(L10n.tr("+%lld more", Int64(overflowCount)))
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(AppColor.sky)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 5)
                                .background(AppColor.sky.opacity(0.10), in: Capsule())
                        }
                        .buttonStyle(.plain)
                        .disabled(disabled)
                    }
                }
            }
        }
    }
}

/// Dedicated, searchable, scalable "Manage Bot Access" sheet shared across all 8 integrations.
/// Repositories of GitHub bots, for `BotAccessManagerSheet`.
struct GitHubBotAccessActions {
    let installURL: URL?
    let load: @MainActor () async throws -> GitHubRepoListing
    /// Saves a tier with its repositories. Returns what went wrong, or nil.
    let save: @MainActor (_ bot: String, IntegrationAccess, GitHubRepoChoice) async -> String?
}

struct BotAccessManagerSheet: View {
    let provider: IntegrationProvider
    let account: IntegrationAccount
    let bots: [String]
    let botLookup: [String: Bot]
    let working: Bool
    let bulkApplying: Bool
    let feedback: String?
    let onSetGrant: (String, IntegrationAccess, Bool, [String]?) -> Void
    let onApplyBulk: ([IntegrationBulkGrantUpdate]) -> Void
    var gitHub: GitHubBotAccessActions? = nil

    /// The bot whose repositories are being chosen, and the tier to save with them.
    private struct RepoTarget: Identifiable {
        let bot: String
        let access: IntegrationAccess
        var id: String { bot }
    }

    @State private var repoTarget: RepoTarget?
    @Environment(\.dismiss) private var dismiss
    @State private var searchQuery = ""
    @State private var filter: BotAccessFilter = .all
    @State private var confirmRevokeAll = false
    @FocusState private var searchFocused: Bool

    private var counts: (total: Int, granted: Int, noAccess: Int) {
        IntegrationBotAccessPlan.counts(for: bots, in: account)
    }

    private var visibleBots: [String] {
        IntegrationBotAccessPlan.filteredBots(bots, in: account, filter: filter, query: searchQuery)
    }

    private var trimmedQuery: String {
        searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var isFiltered: Bool {
        !trimmedQuery.isEmpty || filter != .all
    }

    var body: some View {
        let visible = visibleBots
        let grantedVisible = visible.filter { account.access(for: $0) != .none }
        let ungrantedVisible = visible.filter { account.access(for: $0) == .none }
        let revokeUpdates = IntegrationBulkGrantPlan.setAccess(.none, for: visible, in: account)
        let grantReadUpdates = IntegrationBotAccessPlan.grantReadToUngranted(for: visible, in: account)
        let bulkChoices = provider.bulkAccessChoices(for: account)
        let groupAllowUpdates = account.ingestsGroups
            ? IntegrationBulkGrantPlan.setAllowGroups(true, for: visible, in: account)
            : []
        let groupDenyUpdates = account.ingestsGroups
            ? IntegrationBulkGrantPlan.setAllowGroups(false, for: visible, in: account)
            : []
        let showSections = filter == .all && trimmedQuery.isEmpty && !grantedVisible.isEmpty && !ungrantedVisible.isEmpty

        VStack(spacing: 0) {
            // Header
            HStack(alignment: .center, spacing: 12) {
                IntegrationLogo(provider: provider)
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 8) {
                        Text(L10n.tr("Manage Bot Access"))
                            .font(.title3.weight(.semibold))
                        if let badge = account.scopeBadge, !badge.isEmpty {
                            Text(badge)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 2)
                                .background(Color.primary.opacity(0.08), in: Capsule())
                        }
                    }
                    HStack(spacing: 6) {
                        Text(account.name)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Text("·")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        Text(L10n.tr("%lld of %lld granted", Int64(counts.granted), Int64(counts.total)))
                            .font(.callout.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 8)
                if bulkApplying || working {
                    ProgressView().controlSize(.small)
                }
                Button(L10n.tr("Done")) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                    .buttonStyle(.borderedProminent)
            }
            .padding(.horizontal, 22)
            .padding(.vertical, 18)

            Divider()

            // Search + segmented filter + quick bulk actions
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                    TextField(L10n.tr("Search bots…"), text: $searchQuery)
                        .textFieldStyle(.plain)
                        .font(.body)
                        .focused($searchFocused)
                        .accessibilityIdentifier("integrations.botAccess.search")
                    if !searchQuery.isEmpty {
                        Button {
                            searchQuery = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(L10n.tr("Clear search"))
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 9, style: .continuous))

                HStack(spacing: 10) {
                    Picker(L10n.tr("Filter bots"), selection: $filter) {
                        Text(L10n.tr("All (%lld)", Int64(counts.total))).tag(BotAccessFilter.all)
                        Text(L10n.tr("Granted (%lld)", Int64(counts.granted))).tag(BotAccessFilter.granted)
                        Text(L10n.tr("No access (%lld)", Int64(counts.noAccess))).tag(BotAccessFilter.noAccess)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(maxWidth: 340)

                    Spacer(minLength: 8)

                    if !grantReadUpdates.isEmpty {
                        Button(isFiltered ? L10n.tr("Grant matching read") : L10n.tr("Grant all read")) {
                            onApplyBulk(grantReadUpdates)
                        }
                        .font(.subheadline)
                        .disabled(working || bulkApplying)
                        .help("Grants read access only to bots that currently have no access, leaving existing grants untouched.")
                    }

                    if !revokeUpdates.isEmpty {
                        Button(isFiltered ? L10n.tr("Revoke matching") : L10n.tr("Revoke all"), role: .destructive) {
                            confirmRevokeAll = true
                        }
                        .font(.subheadline)
                        .disabled(working || bulkApplying)
                    }

                    Menu {
                        ForEach(bulkChoices) { choice in
                            let updates = IntegrationBulkGrantPlan.setAccess(choice, for: visible, in: account)
                            Button("Set \(isFiltered ? "matching" : "all") to \(choice.title(for: provider))") {
                                onApplyBulk(updates)
                            }
                            .disabled(updates.isEmpty)
                        }
                        if provider == .gmail && account.elevatedAccess {
                            let draftUpdates = HerdrGmail.bulkDraftOnlyUpdates(bots: visible) { account.access(for: $0) }
                            let sendUpdates = HerdrGmail.bulkSendOnlyUpdates(bots: visible) { account.access(for: $0) }
                            Divider()
                            Button("Only Off bots → Draft only") {
                                let mapped = draftUpdates.map {
                                    IntegrationBulkGrantUpdate(bot: $0.botName, access: .draftOnly, allowGroups: false, chatAllowlist: nil)
                                }
                                onApplyBulk(mapped)
                            }
                            .disabled(draftUpdates.isEmpty)
                            Button("Non-readers → Send only") {
                                let mapped = sendUpdates.map {
                                    IntegrationBulkGrantUpdate(bot: $0.botName, access: .sendOnly, allowGroups: false, chatAllowlist: nil)
                                }
                                onApplyBulk(mapped)
                            }
                            .disabled(sendUpdates.isEmpty)
                        }
                        if account.ingestsGroups && !grantedVisible.isEmpty {
                            Divider()
                            Button("Allow group chats for granted") {
                                onApplyBulk(groupAllowUpdates)
                            }
                            .disabled(groupAllowUpdates.isEmpty)
                            Button("Deny group chats for granted") {
                                onApplyBulk(groupDenyUpdates)
                            }
                            .disabled(groupDenyUpdates.isEmpty)
                        }
                    } label: {
                        Image(systemName: "ellipsis.circle")
                            .font(.body)
                    }
                    .menuIndicator(.hidden)
                    .fixedSize()
                    .disabled(working || bulkApplying || visible.isEmpty)
                    .accessibilityLabel("Bulk bot access actions")
                    .accessibilityIdentifier("integrations.setAll.\(provider.rawValue).\(account.id)")
                }

                if let feedback, !feedback.isEmpty {
                    Text(feedback)
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.horizontal, 22)
            .padding(.vertical, 14)

            Divider()

            // Bot rows
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if bots.isEmpty {
                        Text(L10n.tr("No bots registered on this server yet."))
                            .font(.body)
                            .foregroundStyle(.secondary)
                            .padding(24)
                            .frame(maxWidth: .infinity, alignment: .center)
                    } else if visible.isEmpty {
                        VStack(spacing: 8) {
                            Text(
                                !trimmedQuery.isEmpty
                                    ? L10n.tr("No bots match “%@”.", trimmedQuery)
                                    : (filter == .granted
                                       ? L10n.tr("No bots granted access yet.")
                                       : L10n.tr("Every bot already has access."))
                            )
                            .font(.body)
                            .foregroundStyle(.secondary)
                            if !trimmedQuery.isEmpty {
                                Button(L10n.tr("Clear search")) { searchQuery = "" }
                                    .font(.callout)
                            }
                        }
                        .padding(32)
                        .frame(maxWidth: .infinity, alignment: .center)
                    } else if showSections {
                        sectionHeader(L10n.tr("Granted (%lld)", Int64(grantedVisible.count)))
                        ForEach(grantedVisible, id: \.self) { bot in
                            botAccessRow(bot)
                            Divider().padding(.leading, 56)
                        }
                        sectionHeader(L10n.tr("No access (%lld)", Int64(ungrantedVisible.count)))
                            .padding(.top, 8)
                        ForEach(ungrantedVisible, id: \.self) { bot in
                            botAccessRow(bot)
                            Divider().padding(.leading, 56)
                        }
                    } else {
                        ForEach(visible, id: \.self) { bot in
                            botAccessRow(bot)
                            Divider().padding(.leading, 56)
                        }
                    }
                }
                .padding(.vertical, 6)
            }
        }
        .frame(minWidth: 560, idealWidth: 640, minHeight: 480, idealHeight: 580)
        .onAppear { searchFocused = true }
        .sheet(item: $repoTarget) { target in
            if let gitHub, let shared = account.github {
                GitHubRepoPickerSheet(
                    botName: target.bot,
                    grant: shared.grant(for: target.bot),
                    installURL: shared.gitHubAuth == .app ? gitHub.installURL : nil,
                    load: gitHub.load,
                    save: { await gitHub.save(target.bot, target.access, $0) }
                )
            }
        }
        .confirmationDialog(
            L10n.tr("Revoke access for %lld bots?", Int64(revokeUpdates.count)),
            isPresented: $confirmRevokeAll,
            titleVisibility: .visible
        ) {
            Button(L10n.tr("Revoke access"), role: .destructive) {
                onApplyBulk(revokeUpdates)
            }
            Button(L10n.tr("Cancel"), role: .cancel) {}
        } message: {
            Text(L10n.tr("These bots will immediately lose access to %@.", account.name))
        }
    }

    private func sectionHeader(_ title: String) -> some View {
        Text(title)
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(.secondary)
            .padding(.horizontal, 22)
            .padding(.vertical, 8)
    }

    private func botAccessRow(_ bot: String) -> some View {
        let access = account.access(for: bot)
        let choices = provider.accessChoices(for: account, current: access)
        let allowGroups = account.allowGroups(for: bot)
        let existingAllowlist = account.chatAllowlist(for: bot)
        let showGroupToggle = account.ingestsGroups && access != .none

        return HStack(spacing: 12) {
            IntegrationBotAvatarBadge(name: bot, bot: botLookup[bot.lowercased()], size: 28)
            VStack(alignment: .leading, spacing: 2) {
                Text(bot)
                    .font(.body.weight(.medium))
                    .foregroundStyle(.primary)
                if access != .none {
                    Text(access.title(for: provider))
                        .font(.subheadline)
                        .foregroundStyle(integrationAccessTone(access))
                }
                if access != .none, let shared = account.github {
                    Button {
                        repoTarget = RepoTarget(bot: bot, access: access)
                    } label: {
                        GitHubRepoSummary(grant: shared.grant(for: bot))
                    }
                    .buttonStyle(.plain)
                    .disabled(working || bulkApplying)
                    .help(SwarmHubL10n.tr("Choose repositories"))
                    .accessibilityIdentifier("integrations.botAccess.repositories.\(bot)")
                }
            }
            Spacer(minLength: 12)
            if showGroupToggle {
                Toggle("Group chats", isOn: Binding(get: { allowGroups }, set: { allowed in
                    onSetGrant(bot, access, allowed, existingAllowlist)
                }))
                .font(.subheadline)
                .controlSize(.small)
                .disabled(working || bulkApplying)
                .accessibilityLabel("Allow group chats for \(bot)")
            }
            Picker("Access for \(bot)", selection: Binding(get: { access }, set: { next in
                guard next != access else { return }
                if account.asksForRepositories(bot: bot, access: next) {
                    repoTarget = RepoTarget(bot: bot, access: next)
                } else {
                    onSetGrant(bot, next, allowGroups, existingAllowlist)
                }
            })) {
                ForEach(choices) { choice in
                    Text(choice.title(for: provider)).tag(choice)
                }
            }
            .labelsHidden()
            .frame(width: 150)
            .disabled(working || bulkApplying)
        }
        .padding(.horizontal, 22)
        .padding(.vertical, 10)
    }
}

/// Top-level "By Bot" view in IntegrationsHubView so a user can search a single bot (e.g. Studio)
/// and see every Gmail, Drive, Calendar, and Messaging account it has access to in one glance.
struct IntegrationsByBotView: View {
    let bots: [String]
    let botLookup: [String: Bot]
    let listings: [IntegrationProvider: IntegrationListing]
    let onManageAccount: (IntegrationProvider, IntegrationAccount) -> Void

    @State private var searchQuery = ""
    @State private var onlyWithAccess = false

    private var trimmedQuery: String {
        searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var botRows: [(bot: String, grants: [BotGrantOverviewItem])] {
        let matched = IntegrationBulkGrantPlan.filterBots(bots, query: searchQuery)
        let mapped = matched.map { bot in
            (bot: bot, grants: IntegrationBotAccessPlan.grants(for: bot, in: listings))
        }
        let filtered = onlyWithAccess ? mapped.filter { !$0.grants.isEmpty } : mapped
        return filtered.sorted { lhs, rhs in
            let lhsHas = !lhs.grants.isEmpty
            let rhsHas = !rhs.grants.isEmpty
            if lhsHas != rhsHas { return lhsHas }
            return lhs.bot.localizedCaseInsensitiveCompare(rhs.bot) == .orderedAscending
        }
    }

    var body: some View {
        let rows = botRows
        let withAccessCount = bots.filter { !IntegrationBotAccessPlan.grants(for: $0, in: listings).isEmpty }.count

        VStack(alignment: .leading, spacing: 16) {
            HStack(spacing: 12) {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                    TextField(L10n.tr("Search bots…"), text: $searchQuery)
                        .textFieldStyle(.plain)
                        .font(.body)
                    if !searchQuery.isEmpty {
                        Button {
                            searchQuery = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(L10n.tr("Clear search"))
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 9, style: .continuous))

                Picker(L10n.tr("Filter bots"), selection: $onlyWithAccess) {
                    Text(L10n.tr("All (%lld)", Int64(bots.count))).tag(false)
                    Text(L10n.tr("With access (%lld)", Int64(withAccessCount))).tag(true)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 240)
            }

            if bots.isEmpty {
                Text(L10n.tr("No bots registered on this server yet."))
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 24)
            } else if rows.isEmpty {
                Text(!trimmedQuery.isEmpty
                     ? L10n.tr("No bots match “%@”.", trimmedQuery)
                     : L10n.tr("No bots have integration access yet."))
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 24)
            } else {
                LazyVStack(alignment: .leading, spacing: 12) {
                    ForEach(rows, id: \.bot) { row in
                        botCard(bot: row.bot, grants: row.grants)
                    }
                }
            }
        }
    }

    private func botCard(bot: String, grants: [BotGrantOverviewItem]) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                IntegrationBotAvatarBadge(name: bot, bot: botLookup[bot.lowercased()], size: 28)
                Text(bot)
                    .font(.headline)
                Spacer(minLength: 8)
                Text(
                    grants.isEmpty
                        ? L10n.tr("No access")
                        : (grants.count == 1
                           ? L10n.tr("1 account")
                           : L10n.tr("%lld accounts", Int64(grants.count)))
                )
                .font(.caption.monospacedDigit().weight(.medium))
                .foregroundStyle(grants.isEmpty ? Color.secondary : Color.primary)
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.primary.opacity(0.07), in: Capsule())
            }

            if !grants.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(grants) { item in
                        HStack(spacing: 10) {
                            Text(item.provider.name)
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.primary)
                            Text(item.accountName)
                                .font(.callout)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                            if item.needsAttention {
                                SettingsStatusPill(text: L10n.tr("Needs attention"), dotColor: .orange)
                            }
                            Spacer(minLength: 8)
                            let tone = integrationAccessTone(item.access)
                            Text(item.access.title(for: item.provider))
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(tone)
                                .padding(.horizontal, 9)
                                .padding(.vertical, 3)
                                .background(tone.opacity(0.10), in: Capsule())
                            if let account = listings[item.provider]?.accounts.first(where: { $0.id == item.accountID }) {
                                Button(L10n.tr("Manage")) {
                                    onManageAccount(item.provider, account)
                                }
                                .font(.subheadline)
                            }
                        }
                        .padding(.vertical, 2)
                    }
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(AppColor.separator)
                .allowsHitTesting(false)
        }
    }
}

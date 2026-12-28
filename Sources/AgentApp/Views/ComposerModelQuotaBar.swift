import SwiftUI

/// Pure, testable projection for the permanent bottom bar of the chat composer:
/// the bot's selected model (derived dynamically from the server catalog/store) and its live AI quota state.
struct ComposerModelQuotaProjection: Equatable, Sendable {
    struct ModelDisplay: Equatable, Sendable {
        let label: String
        let pendingLabel: String?
        let helpText: String
        let accessibilityValue: String
        let isCheckingSwitch: Bool
        let canSwitch: Bool
    }

    enum Severity: Equatable, Sendable {
        case normal
        case warning
        case critical
        case exhausted

        init(usedPercent: Int) {
            let clamped = min(max(usedPercent, 0), 100)
            if clamped >= 100 {
                self = .exhausted
            } else {
                switch AIQuota.level(clamped) {
                case .critical: self = .critical
                case .high: self = .warning
                case .normal: self = .normal
                }
            }
        }
    }

    struct SecondaryWindow: Equatable, Sendable {
        let name: String
        let usedPercent: Int
        let remainingPercent: Int
        let resetDate: Date?
    }

    struct QuotaReading: Equatable, Sendable {
        let provider: String
        let planLabel: String?
        let sourceLabel: String
        let accountID: String?
        let windowName: String
        let usedPercent: Int
        let remainingPercent: Int
        let severity: Severity
        let resetDate: Date?
        let secondaryWindow: SecondaryWindow?
        let updated: Date

        var widePercentText: String {
            severity == .exhausted ? "100% · Limit" : "\(usedPercent)% used"
        }

        var compactPercentText: String {
            "\(usedPercent)%"
        }

        var showsWarningIcon: Bool {
            severity == .critical || severity == .exhausted
        }

        var isElevated: Bool {
            severity != .normal
        }

        var textColor: Color {
            switch severity {
            case .exhausted, .critical: .red
            case .warning: AppColor.caution
            case .normal: .secondary
            }
        }

        var accessibilityValue: String {
            var parts = [provider, windowName, "\(usedPercent)% used", "\(remainingPercent)% left"]
            if severity == .exhausted { parts.append("limit reached") }
            return parts.joined(separator: ", ")
        }

        func tooltip(locale: Locale = .current, timeZone: TimeZone = .current) -> String {
            var lines: [String] = []
            let headerProvider = planLabel.map { "\(provider) (\($0))" } ?? provider
            lines.append("\(headerProvider) · \(sourceLabel)")

            var primaryLine = "\(windowName): \(usedPercent)% used (\(remainingPercent)% left)"
            if let resetDate {
                primaryLine += " · Resets \(Self.formatReset(resetDate, locale: locale, timeZone: timeZone))"
            }
            lines.append(primaryLine)

            if let secondaryWindow {
                var secondaryLine = "\(secondaryWindow.name): \(secondaryWindow.usedPercent)% used (\(secondaryWindow.remainingPercent)% left)"
                if let resetDate = secondaryWindow.resetDate {
                    secondaryLine += " · Resets \(Self.formatReset(resetDate, locale: locale, timeZone: timeZone))"
                }
                lines.append(secondaryLine)
            }

            lines.append("Click for all AI usage limits")
            return lines.joined(separator: "\n")
        }

        static func formatReset(_ date: Date, locale: Locale = .current, timeZone: TimeZone = .current) -> String {
            var style = Date.FormatStyle.dateTime.weekday(.abbreviated).hour().minute()
            style.locale = locale
            style.timeZone = timeZone
            return date.formatted(style)
        }
    }

    enum QuotaState: Equatable, Sendable {
        case available(QuotaReading)
        case loading(serverName: String)
        case unavailable(reason: String)

        var placeholderText: String { "Quota —" }
        var compactPlaceholderText: String { "—" }

        var accessibilityValue: String {
            switch self {
            case .available(let reading): reading.accessibilityValue
            case .loading: "Loading"
            case .unavailable: "Unavailable"
            }
        }

        func tooltip(hasOtherQuotas: Bool = false, locale: Locale = .current, timeZone: TimeZone = .current) -> String {
            switch self {
            case .available(let reading):
                return reading.tooltip(locale: locale, timeZone: timeZone)
            case .loading(let serverName):
                return "Waiting for AI usage limits from \(serverName)…"
            case .unavailable(let reason):
                return hasOtherQuotas ? "\(reason)\nClick for all AI usage limits" : reason
            }
        }
    }

    let model: ModelDisplay
    let quota: QuotaState
    let matchedRow: AIQuota.Row?

    /// Selects the governing display window for a quota row: prefers `weekly` to stay consistent with
    /// `AIQuotaFooter`, unless `shortWindow` is critical/exhausted (>= 95%) and exceeds `weekly`.
    static func primaryWindow(of quota: AIQuota) -> AIQuota.Window? {
        switch (quota.weekly, quota.shortWindow) {
        case let (weekly?, short?):
            if AIQuota.level(short.usedPercent) == .critical && short.usedPercent > weekly.usedPercent {
                return short
            }
            return weekly
        case let (weekly?, nil):
            return weekly
        case let (nil, short?):
            return short
        case (nil, nil):
            return nil
        }
    }

    static func secondaryWindow(of quota: AIQuota, primary: AIQuota.Window) -> AIQuota.Window? {
        guard let weekly = quota.weekly, let short = quota.shortWindow else { return nil }
        return primary == weekly ? short : weekly
    }

    /// Providers that never report usage limits (matches `AIQuota.matching` short-circuits).
    static func unmeteredReason(program: String?, harness: String?, template: String?) -> String? {
        let prog = [program, harness].compactMap { $0 }.joined(separator: " ").lowercased()
        let tmpl = (template ?? "").lowercased()
        if prog.contains("opencode") || tmpl.contains("opencode") {
            return "OpenCode does not report usage limits."
        }
        if tmpl.hasPrefix("swarmhub-gemini-") {
            return "This provider does not report usage limits."
        }
        return nil
    }

    /// Places the bot's matched quota row first, followed immediately by any sibling quota-group rows
    /// belonging to the same account (e.g. Antigravity Gemini + Antigravity Claude & GPT), while
    /// preserving the grouped order of every other row.
    static func orderedPopoverQuotas(selected: AIQuota.Row?, all: [AIQuota.Row]) -> [AIQuota.Row] {
        guard let selected else { return all }
        let selectedKey = AIQuota.distinctAccountKey(for: selected)
        let sameAccountSiblings = all.filter {
            $0.id != selected.id && AIQuota.distinctAccountKey(for: $0) == selectedKey
        }
        let others = all.filter {
            $0.id != selected.id && AIQuota.distinctAccountKey(for: $0) != selectedKey
        }
        return [selected] + sameAccountSiblings + others
    }

    /// Pure projection from explicit inputs (directly unit-testable without SwiftUI).
    static func project(
        sampleModelLabel: String? = nil,
        hasSampleProfile: Bool = false,
        isHerdr: Bool = true,
        isDemo: Bool = false,
        isReadOnlyArchive: Bool = false,
        reading: HerdrAgentReading?,
        presence: HerdrAgentPresence?,
        ownModel: String,
        ownTemplate: String?,
        sidebarProgram: String?,
        quotaContext: AppStore.HerdrBotQuotaContext?,
        serverName: String,
        serverQuotas: [AIQuota.Row]?,
        matchedRow: AIQuota.Row?,
        isCheckingSwitch: Bool = false
    ) -> ComposerModelQuotaProjection {
        let modelDisplay = projectModel(
            sampleModelLabel: sampleModelLabel,
            hasSampleProfile: hasSampleProfile,
            isHerdr: isHerdr,
            isReadOnlyArchive: isReadOnlyArchive,
            reading: reading,
            presence: presence,
            ownModel: ownModel,
            ownTemplate: ownTemplate,
            sidebarProgram: sidebarProgram,
            isCheckingSwitch: isCheckingSwitch
        )

        let quotaState: QuotaState
        if sampleModelLabel != nil || !isHerdr || isDemo || isReadOnlyArchive {
            quotaState = .unavailable(reason: "Usage limits are not reported for this bot.")
        } else if let unmetered = unmeteredReason(
            program: quotaContext?.program,
            harness: quotaContext?.harness,
            template: quotaContext?.template
        ) {
            quotaState = .unavailable(reason: unmetered)
        } else if let row = matchedRow {
            if let primary = primaryWindow(of: row.quota) {
                let clampedUsed = min(max(primary.usedPercent, 0), 100)
                let secondary = secondaryWindow(of: row.quota, primary: primary).map { window -> SecondaryWindow in
                    let secUsed = min(max(window.usedPercent, 0), 100)
                    return SecondaryWindow(
                        name: AIQuota.name(of: window),
                        usedPercent: secUsed,
                        remainingPercent: max(0, 100 - secUsed),
                        resetDate: window.resetDate
                    )
                }
                quotaState = .available(QuotaReading(
                    provider: row.quota.provider,
                    planLabel: row.quota.planLabel,
                    sourceLabel: row.sourceLabel,
                    accountID: row.quota.managedAccountId ?? row.id.account,
                    windowName: AIQuota.name(of: primary),
                    usedPercent: clampedUsed,
                    remainingPercent: max(0, 100 - clampedUsed),
                    severity: Severity(usedPercent: clampedUsed),
                    resetDate: primary.resetDate,
                    secondaryWindow: secondary,
                    updated: row.quota.updated
                ))
            } else {
                quotaState = .unavailable(reason: "\(row.quota.provider) has not reported a usage window yet.")
            }
        } else if serverQuotas == nil {
            quotaState = .loading(serverName: serverName)
        } else {
            quotaState = .unavailable(reason: "AI usage limits appear once this provider reports them to \(serverName).")
        }

        return ComposerModelQuotaProjection(model: modelDisplay, quota: quotaState, matchedRow: matchedRow)
    }

    private static func projectModel(
        sampleModelLabel: String?,
        hasSampleProfile: Bool,
        isHerdr: Bool,
        isReadOnlyArchive: Bool,
        reading: HerdrAgentReading?,
        presence: HerdrAgentPresence?,
        ownModel: String,
        ownTemplate: String?,
        sidebarProgram: String?,
        isCheckingSwitch: Bool
    ) -> ModelDisplay {
        if let sampleModelLabel, !sampleModelLabel.isEmpty {
            let canSwitch = !isReadOnlyArchive && hasSampleProfile
            return ModelDisplay(
                label: sampleModelLabel,
                pendingLabel: nil,
                helpText: canSwitch ? "\(sampleModelLabel) — Click to switch model" : sampleModelLabel,
                accessibilityValue: sampleModelLabel,
                isCheckingSwitch: false,
                canSwitch: canSwitch
            )
        }

        let hasLiveSession = presence?.session != nil
        let readingMatchesLive = hasLiveSession && reading?.session == presence?.session
        let activeReading = (!hasLiveSession || readingMatchesLive) ? reading : nil

        var label: String?
        if let activeReading {
            if let codex = activeReading.codexSessionModel, !codex.isEmpty {
                let offeredLabel = activeReading.offeredModels.first { $0.id == codex }?.label
                let modelLabel = (activeReading.model?.id == codex) ? activeReading.model?.label : nil
                label = [offeredLabel, modelLabel, HerdrModelNames.label(codex)]
                    .compactMap { $0 }
                    .first { !$0.isEmpty } ?? codex
            } else {
                switch activeReading.running {
                case .model(let id, let runningLabel):
                    label = !runningLabel.isEmpty ? runningLabel : (HerdrModelNames.label(id) ?? id)
                case .none:
                    label = activeReading.model.map(HerdrAgentReading.name) ?? activeReading.runtime?.label
                case .unstated:
                    if !activeReading.changesProgram, let model = activeReading.model {
                        label = HerdrAgentReading.name(model)
                    } else {
                        label = activeReading.launchedProgramName ?? activeReading.runtime?.label
                    }
                case .unknown:
                    label = activeReading.launchedProgramName ?? presence?.program ?? activeReading.runtime?.label
                }
            }
        }

        if label == nil || label?.isEmpty == true {
            let trimmedOwn = ownModel.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedOwn.isEmpty, !trimmedOwn.hasPrefix("@"),
               !hasLiveSession || presence?.template == ownTemplate {
                label = HerdrModelNames.label(trimmedOwn) ?? trimmedOwn
            } else if let sidebarProgram, !sidebarProgram.isEmpty {
                label = sidebarProgram
            } else if let program = presence?.program, !program.isEmpty {
                label = program
            } else if let ownTemplate, !ownTemplate.isEmpty {
                label = ownTemplate
            }
        }

        let resolvedLabel = (label?.isEmpty == false) ? label! : "Model"
        let pending: String?
        if let rawPending = activeReading?.pendingTarget, !rawPending.isEmpty, rawPending != resolvedLabel {
            pending = rawPending
        } else {
            pending = nil
        }

        let canSwitch = isHerdr && !isReadOnlyArchive
        let switchSuffix = canSwitch ? " — Click to switch model" : ""

        let helpText: String
        if let activeReading {
            if let pending {
                helpText = "\(activeReading.headerModel) → Next turn: \(pending)\(switchSuffix)"
            } else {
                helpText = "\(activeReading.headerModel)\(switchSuffix)"
            }
        } else {
            helpText = "\(resolvedLabel)\(switchSuffix)"
        }

        let accessibilityValue = pending.map { "\(resolvedLabel), next turn \($0)" } ?? resolvedLabel

        return ModelDisplay(
            label: resolvedLabel,
            pendingLabel: pending,
            helpText: helpText,
            accessibilityValue: accessibilityValue,
            isCheckingSwitch: isCheckingSwitch,
            canSwitch: canSwitch
        )
    }

    @MainActor
    static func resolve(store: AppStore, bot: Bot, serverQuotas: [AIQuota.Row]?) -> ComposerModelQuotaProjection {
        let server = store.herdrServer(for: bot)
        let reading = store.herdrAgentReadings[bot.id]
        let presence = store.herdrPresence(for: bot)
        let context = bot.backend == .herdr ? store.herdrQuotaContext(for: bot) : nil
        let matched = serverQuotas.flatMap { store.botQuota(for: bot, in: $0)?.row }
        return project(
            sampleModelLabel: bot.sampleModelLabel,
            hasSampleProfile: bot.sampleProfile != nil,
            isHerdr: bot.backend == .herdr,
            isDemo: bot.isDemo,
            isReadOnlyArchive: bot.isReadOnlyArchive,
            reading: reading,
            presence: presence,
            ownModel: store.herdrModel(for: bot),
            ownTemplate: store.herdrTemplate(for: bot),
            sidebarProgram: store.sidebarProgram(for: bot),
            quotaContext: context,
            serverName: server.name,
            serverQuotas: serverQuotas,
            matchedRow: matched,
            isCheckingSwitch: store.checkingHerdrModelChoices.contains(bot.id)
        )
    }
}

/// Permanent, compact bottom bar on the chat composer displaying the bot's selected model (with quick switcher)
/// and live AI quota indicator. Observes only this bot's scoped `BotBox` and `HerdrPollingState.QuotaBox`
/// when the pooled chat host is active — zero extra polling or transcript invalidation.
struct ComposerModelQuotaBar: View {
    let store: AppStore
    let bot: Bot

    @Environment(\.pooledHostActive) private var envHostActive
    @Environment(\.pooledHostActiveBox) private var activeBox
    @State private var modelFailure: String?
    @State private var showingQuotaDetails = false

    private var isHostActive: Bool { activeBox?.isActive ?? envHostActive }

    var body: some View {
        let server = store.herdrServer(for: bot)
        let (serverQuotas, allQuotas): ([AIQuota.Row]?, [AIQuota.Row]) = {
            guard isHostActive else { return (nil, []) }
            let _ = store.herdrPolling.quotas.serverRevision
            let box = store.herdrPolling.botBox(for: bot.id)
            let _ = (box.presenceRevision, box.reading)
            let quotasByServer = store.herdrPolling.quotas.quotasByServer
            let all = store.herdrServers.flatMap { quotasByServer[$0.id] ?? [] }
            return (quotasByServer[server.id], all)
        }()

        let projection = ComposerModelQuotaProjection.resolve(
            store: store,
            bot: bot,
            serverQuotas: serverQuotas
        )
        let popoverQuotas = ComposerModelQuotaProjection.orderedPopoverQuotas(
            selected: projection.matchedRow,
            all: allQuotas
        )

        HStack(spacing: 6) {
            modelControl(projection.model)
                .chromeProbe("composer_model")
                .layoutPriority(2)
            Spacer(minLength: 0)
            if isHostActive, bot.backend == .herdr, !bot.isDemo, !bot.isReadOnlyArchive {
                ComposerServerLoad(server: server, load: store.herdrPolling.serverLoad(for: server))
                    .foregroundStyle(.secondary)
                    .chromeProbe("composer_server_load")
                    .layoutPriority(0.25)
                // As room runs out the load shortens first, then this count falls back to its total, then the quota.
                ComposerWorkingAgents(store: store, server: server)
                    .layoutPriority(0.5)
            }
            quotaControl(
                projection.quota,
                popoverQuotas: popoverQuotas,
                activeRowID: projection.matchedRow?.id,
                server: server
            )
                .chromeProbe("composer_quota")
                .layoutPriority(1)
        }
        .font(.caption)
        .padding(.horizontal, 10)
        .frame(height: ComposerMetrics.statusBarHeight)
        .onChange(of: server) { showingQuotaDetails = false }
        .onChange(of: isHostActive) { _, active in
            if !active { showingQuotaDetails = false }
        }
        .onChange(of: popoverQuotas.isEmpty) { _, isEmpty in
            if isEmpty { showingQuotaDetails = false }
        }
        .alert("Couldn’t switch model", isPresented: Binding(get: { modelFailure != nil }, set: { if !$0 { modelFailure = nil } })) {
            Button("OK") { modelFailure = nil }
        } message: {
            Text(modelFailure ?? "")
        }
    }

    @ViewBuilder
    private func modelControl(_ model: ComposerModelQuotaProjection.ModelDisplay) -> some View {
        let shape = RoundedRectangle(cornerRadius: 5, style: .continuous)
        if let profile = bot.sampleProfile, model.canSwitch {
            HoverButtonSurface { hovered in
                Menu {
                    ForEach(profile.models, id: \.self) { option in
                        Button {
                            store.selectSampleModel(option, for: bot)
                        } label: {
                            if option == bot.sampleModelLabel {
                                Label(option, systemImage: "checkmark")
                            } else {
                                Text(option)
                            }
                        }
                    }
                } label: {
                    modelLabelView(model, hovered: hovered, showChevron: true)
                        .padding(.horizontal, 5)
                        .frame(height: 20)
                        .background(hovered ? Color.primary.opacity(0.055) : Color.clear, in: shape)
                        .contentShape(shape)
                }
                .menuStyle(.button)
                .buttonStyle(.plain)
                .menuIndicator(.hidden)
                .help(model.helpText)
                .accessibilityLabel("Model")
                .accessibilityValue(model.accessibilityValue)
                .accessibilityIdentifier("composer.modelPicker")
            }
        } else if model.canSwitch, bot.backend == .herdr {
            HoverButtonSurface { hovered in
                Menu {
                    ChatModelChoicesContent(
                        store: store,
                        bot: bot,
                        failure: $modelFailure,
                        source: "composer_model_bar",
                        settingsAccessibilityID: nil
                    )
                } label: {
                    modelLabelView(model, hovered: hovered, showChevron: true)
                        .padding(.horizontal, 5)
                        .frame(height: 20)
                        .background(hovered ? Color.primary.opacity(0.055) : Color.clear, in: shape)
                        .contentShape(shape)
                }
                .menuStyle(.button)
                .buttonStyle(.plain)
                .menuIndicator(.hidden)
                .disabled(model.isCheckingSwitch)
                .opacity(model.isCheckingSwitch ? 0.6 : 1)
                .help(model.helpText)
                .accessibilityLabel("Model")
                .accessibilityValue(model.accessibilityValue)
                .accessibilityIdentifier("composer.modelPicker")
            }
        } else {
            modelLabelView(model, hovered: false, showChevron: false)
                .padding(.horizontal, 5)
                .frame(height: 20)
                .help(model.helpText)
                .accessibilityElement(children: .ignore)
                .accessibilityAddTraits(.isStaticText)
                .accessibilityLabel("Model")
                .accessibilityValue(model.accessibilityValue)
                .accessibilityIdentifier("composer.modelPicker")
        }
    }

    private func modelLabelView(_ model: ComposerModelQuotaProjection.ModelDisplay, hovered: Bool, showChevron: Bool) -> some View {
        HStack(spacing: 4) {
            if let pending = model.pendingLabel {
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 3) {
                        Text(verbatim: model.label)
                            .fontWeight(.medium)
                            .foregroundStyle(hovered ? .primary : .secondary)
                            .fixedSize()
                        Text(verbatim: "→ \(pending)")
                            .foregroundStyle(.tertiary)
                            .fixedSize()
                    }
                    Text(verbatim: model.label)
                        .fontWeight(.medium)
                        .foregroundStyle(hovered ? .primary : .secondary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
            } else {
                Text(verbatim: model.label)
                    .fontWeight(.medium)
                    .foregroundStyle(hovered ? .primary : .secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            if showChevron {
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 8, weight: .semibold))
                    .foregroundStyle(hovered ? .secondary : .tertiary)
                    .accessibilityHidden(true)
            }
        }
    }

    @ViewBuilder
    private func quotaControl(
        _ state: ComposerModelQuotaProjection.QuotaState,
        popoverQuotas: [AIQuota.Row],
        activeRowID: AIQuota.Row.ID?,
        server: HerdrServer
    ) -> some View {
        let shape = RoundedRectangle(cornerRadius: 5, style: .continuous)
        let helpText = state.tooltip(hasOtherQuotas: !popoverQuotas.isEmpty)

        if !popoverQuotas.isEmpty {
            HoverButtonSurface { hovered in
                Button {
                    showingQuotaDetails.toggle()
                } label: {
                    quotaLabelView(state, hovered: hovered)
                        .padding(.horizontal, 5)
                        .frame(height: 20)
                        .background(hovered ? Color.primary.opacity(0.055) : Color.clear, in: shape)
                        .contentShape(shape)
                }
                .buttonStyle(.plain)
                .help(helpText)
                .accessibilityLabel("AI usage limit")
                .accessibilityValue(state.accessibilityValue)
                .accessibilityIdentifier("composer.quota")
                .popover(isPresented: $showingQuotaDetails, arrowEdge: .top) {
                    AIQuotaDetails(
                        quotas: popoverQuotas,
                        activeRowID: activeRowID,
                        serverName: server.name,
                        initialServerLoad: store.herdrPolling.serverLoad(for: server).snapshot,
                        fallbackActivity: store.herdrPolling.rosters.rostersByServer[server.id]?.activity(for: server),
                        workingAgents: { [store, server] in store.workingAgents(on: server) },
                        refreshServerLoad: { [store, server] in
                            guard let client = await MainActor.run(body: { try? store.herdrClient(for: server) }) else { return nil }
                            return try? await client.serverLoad()
                        }
                    )
                }
            }
        } else {
            quotaLabelView(state, hovered: false)
                .padding(.horizontal, 5)
                .frame(height: 20)
                .help(helpText)
                .accessibilityElement(children: .ignore)
                .accessibilityAddTraits(.isStaticText)
                .accessibilityLabel("AI usage limit")
                .accessibilityValue(state.accessibilityValue)
                .accessibilityIdentifier("composer.quota")
        }
    }

    @ViewBuilder
    private func quotaLabelView(_ state: ComposerModelQuotaProjection.QuotaState, hovered: Bool) -> some View {
        switch state {
        case .available(let reading):
            let tint: Color = (hovered && reading.severity == .normal) ? .primary : reading.textColor
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 5) {
                    if reading.showsWarningIcon {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(reading.textColor)
                            .accessibilityHidden(true)
                    }
                    Text(verbatim: reading.windowName)
                        .foregroundStyle(hovered ? .secondary : .tertiary)
                        .fixedSize()
                    AIQuotaMeter(percent: reading.usedPercent)
                        .frame(width: 34)
                        .fixedSize()
                    Text(verbatim: reading.widePercentText)
                        .monospacedDigit()
                        .fontWeight(reading.isElevated ? .medium : .regular)
                        .foregroundStyle(tint)
                        .fixedSize()
                }
                HStack(spacing: 4) {
                    if reading.showsWarningIcon {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(reading.textColor)
                            .accessibilityHidden(true)
                    }
                    AIQuotaMeter(percent: reading.usedPercent)
                        .frame(width: 26)
                        .fixedSize()
                    Text(verbatim: reading.compactPercentText)
                        .monospacedDigit()
                        .fontWeight(reading.isElevated ? .medium : .regular)
                        .foregroundStyle(tint)
                        .fixedSize()
                }
                HStack(spacing: 3) {
                    if reading.showsWarningIcon {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(reading.textColor)
                            .accessibilityHidden(true)
                    }
                    Text(verbatim: reading.compactPercentText)
                        .monospacedDigit()
                        .fontWeight(reading.isElevated ? .medium : .regular)
                        .foregroundStyle(tint)
                        .fixedSize()
                }
            }
        case .loading, .unavailable:
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 4) {
                    Text(verbatim: state.placeholderText)
                        .foregroundStyle(hovered ? .secondary : .tertiary)
                        .fixedSize()
                }
                Text(verbatim: state.compactPlaceholderText)
                    .foregroundStyle(hovered ? .secondary : .tertiary)
                    .fixedSize()
            }
        }
    }
}

private struct ComposerServerLoad: View {
    let server: HerdrServer
    let load: HerdrPollingState.ServerLoadBox

    var body: some View {
        ServerLoadLabel(server: server, average: load.average, isLoading: load.isLoading)
            .accessibilityIdentifier("composer.serverLoad")
    }
}

/// Follows every bot and helper on the server by itself, so that their changes do not draw the whole bar again.
private struct ComposerWorkingAgents: View {
    let store: AppStore
    let server: HerdrServer

    var body: some View {
        if let counts = store.workingAgents(on: server) {
            WorkingAgentsLabel(counts: counts)
                .accessibilityIdentifier("composer.workingAgents")
                .chromeProbe("composer_working_agents")
        }
    }
}

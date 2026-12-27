import SwiftUI

/// Step 3, "Your AIs": one row per AI the server knows, the same for this Mac and for a server. Not installed:
/// Install, when the server can install it. On the server but not added: Add. Signed out: Sign in, which runs the
/// AI's own sign-in on the server and shows it here (`AISignInSheet`). Signed in: a check mark. Continue waits for
/// one AI that bots can run on.
struct SetupAIsStep: View {
    @Binding var flow: SetupFlow
    var reading = false

    static func guidance(for flow: SetupFlow, reading: Bool) -> String {
        if reading { return WizardCopy.aiChecking }
        if flow.aiOfferNeedsRefresh { return WizardCopy.aiRefreshFailed }
        if flow.aiMutationWorking { return WizardCopy.aiState(.working) }
        let rows = flow.assignmentAIRows
        if rows.contains(where: { $0.state == .signedIn }), let start = flow.quickStart { return WizardCopy.quickStart(start.bot, ai: start.ai) }
        if let signedIn = rows.first(where: { $0.state == .signedIn }) { return WizardCopy.aiDetected(signedIn.name) }
        return rows.isEmpty ? WizardCopy.aiNeedOne : WizardCopy.aiUnverified
    }

    /// What the buttons do (`SetupView`): install, add, sign in and update one AI, and read them all again.
    let install: (HerdrAIRow) -> Void
    let add: (HerdrAIRow) -> Void
    let signIn: (HerdrAIRow) -> Void
    let again: () -> Void
    var update: (HerdrAIRow) -> Void = { _ in }
    var checkUpdates: (() -> Void)? = nil
    var unavailableMutations: Set<HerdrAIRow.Mutation> = []
    var exploreSamples: (() -> Void)? = nil
    @State private var showOthers = false
    @State private var showNoAccount = false
    @State private var showDone = false

    /// What is in view and what is folded: every AI that is ready, busy or needs a look; with none ready, also the one
    /// that is the fewest steps away. The server's order decides between equals.
    static func split(_ rows: [HerdrAIRow]) -> (shown: [HerdrAIRow], others: [HerdrAIRow]) {
        func busyOrFailed(_ row: HerdrAIRow) -> Bool {
            if case .failed = row.state { return true }
            return row.state == .working || row.state == .checking || row.needsPreparationRetry || row.preparationUnverified || row.updateStatus != nil
        }
        var shown = Set(rows.filter { $0.usable || busyOrFailed($0) }.map(\.id))
        if shown.isEmpty, let nearest = rows.enumerated().min(by: { (distance($0.element), $0.offset) < (distance($1.element), $1.offset) }) { shown = [nearest.element.id] }
        return (rows.filter { shown.contains($0.id) }, rows.filter { !shown.contains($0.id) })
    }

    /// How far an AI is from answering, by what this window can do for it.
    private static func distance(_ row: HerdrAIRow) -> Int {
        switch row.state {
        case .signedOut(canSignIn: true), .unknown(canSignIn: true): 0
        case .notAdded where row.canAdd: 1
        case .notInstalled(canInstall: true, _): 2
        default: 3
        }
    }

    var body: some View {
        VStack(spacing: 22) {
            HeroHeader(title: WizardCopy.aiTitle, detail: WizardCopy.aiIntro) {
                SymbolTile(symbol: "sparkles", colour: AppColor.plum, size: 60)
            }
            VStack(alignment: .leading, spacing: 8) {
                if let rows = flow.aiRows?.map({ $0.blocking(unavailableMutations) }) {
                    let guidance = Self.guidance(for: flow, reading: reading)
                    if flow.aisReady || flow.aiOfferNeedsRefresh {
                        let tone: SetupInlineBanner.Tone = flow.aiOfferNeedsRefresh ? .caution : (flow.aisReady ? .good : .neutral)
                        let symbol = flow.aiOfferNeedsRefresh ? "exclamationmark.triangle.fill" : (flow.aisReady ? "checkmark.circle.fill" : "sparkles")
                        SetupInlineBanner(symbol: symbol, text: guidance, tone: tone)
                    }
                    if rows.isEmpty { StatusCard(kind: .warning, title: WizardCopy.noAIsTitle, detail: WizardCopy.noAIsDetail) }
                    if rows.isEmpty || !unavailableMutations.isEmpty || rows.contains(where: \.needsWorkspaceUpdate) {
                        if !rows.isEmpty {
                            StatusCard(kind: .info, title: "Some AI setup actions require a workspace update.", detail: WizardCopy.noAIsDetail)
                        }
                        SettingsPaneButton(title: "Software Update…", pane: .updates)
                    }
                    let parts = Self.split(rows)
                    list(parts.shown, first: !flow.aisReady)
                        .onChange(of: guidance, initial: true) { _, value in AccessibilityNotification.Announcement(value).post() }
                    VStack(alignment: .leading, spacing: 12) {
                        if !parts.others.isEmpty {
                            QuietFold(title: WizardCopy.aiOthers, isOpen: $showOthers) { VStack(spacing: 8) { list(parts.others) } }
                        }
                        if !rows.isEmpty, !flow.aisReady {
                            QuietFold(title: WizardCopy.aiNoAccount, isOpen: $showNoAccount) {
                                VStack(alignment: .leading, spacing: 8) {
                                    Text(WizardCopy.aiNoAccountDetail).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                                    if let exploreSamples { Button(SetupCopy.sampleLink, action: exploreSamples) }
                                }
                            }
                        }
                        // What setting this Mac up did, in the service's own sentences.
                        if let did = flow.localReport?.did, !did.isEmpty {
                            QuietFold(title: WizardCopy.whatWasDone, isOpen: $showDone) {
                                Text(did.joined(separator: "\n")).font(.callout).foregroundStyle(.secondary).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }.padding(.top, 8)
                    HStack(spacing: 8) {
                        Spacer()
                        if let checkUpdates, rows.contains(where: { $0.canUpdate || $0.installedVersion != nil }) {
                            Button(WizardCopy.aiCheckUpdates, action: checkUpdates).controlSize(.small)
                                .disabled(rows.contains { $0.state == .working || $0.state == .checking || $0.isUpdating })
                        }
                        Button(WizardCopy.aiAgain, action: again).controlSize(.small)
                            .disabled(rows.contains { $0.state == .working || $0.state == .checking || $0.isUpdating })
                    }.padding(.top, 4)
                } else {
                    StatusCard(kind: .working, title: WizardCopy.aiChecking)
                }
            }.frame(maxWidth: AppleMetrics.column)
        }
    }

    /// `first`: the first of them is the one thing to do on this step, so its button is the prominent one.
    private func list(_ rows: [HerdrAIRow], first: Bool = false) -> some View {
        ForEach(rows) { row in
            SetupAIRowView(row: row, install: install, add: add, signIn: signIn, update: update, prominent: first && row.id == rows.first?.id)
                .disabled(flow.aiOfferNeedsRefresh || flow.aiMutationWorking)
        }
    }
}

/// One AI: its mark, its name, how it stands in a few words, and the one thing to do next.
struct SetupAIRowView: View {
    let row: HerdrAIRow
    let install: (HerdrAIRow) -> Void
    let add: (HerdrAIRow) -> Void
    let signIn: (HerdrAIRow) -> Void
    var update: (HerdrAIRow) -> Void = { _ in }
    var prominent = false

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            mark.frame(width: 22)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(row.name).font(.body.weight(.semibold))
                    if let version = row.installedVersion {
                        Text(WizardCopy.aiVersion(version))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                Text(status).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                updateBadge
                AIPreparationDetails(steps: row.preparation)
            }
            Spacer(minLength: 8)
            if row.canAdd && row.needsPreparationRetry && row.state != .notAdded && row.state != .working {
                Button(WizardCopy.aiRetryPreparation) { add(row) }
            }
            if row.updateAvailable, row.canStartUpdate {
                let target = row.latestVersion ?? ""
                Button(WizardCopy.aiUpdate) { update(row) }
                    .accessibilityLabel(WizardCopy.aiUpdateAccessibility(row.name, to: target))
            }
            if prominent { action.buttonStyle(.appleProminent) } else { action }
        }
        .padding(.horizontal, 14).padding(.vertical, 10).appleCard(padding: 0)
        .accessibilityElement(children: .contain).accessibilityLabel(row.name + ": " + status)
    }

    @ViewBuilder private var updateBadge: some View {
        if row.isUpdating {
            EmptyView()
        } else if case .updated(let message) = row.updateStatus {
            Label(message, systemImage: "checkmark.circle.fill")
                .font(.caption).foregroundStyle(AppColor.good)
                .fixedSize(horizontal: false, vertical: true)
        } else if case .failed(let message) = row.updateStatus {
            Label(message, systemImage: "exclamationmark.triangle.fill")
                .font(.caption).foregroundStyle(AppColor.caution)
                .fixedSize(horizontal: false, vertical: true)
        } else if row.updateAvailable, let installed = row.installedVersion, let latest = row.latestVersion {
            Label(WizardCopy.aiUpdateAvailable(from: installed, to: latest), systemImage: "arrow.down.circle")
                .font(.caption.weight(.medium)).foregroundStyle(AppColor.plum)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var status: String {
        if row.isUpdating { return WizardCopy.aiUpdating }
        switch row.state {
        case .working where row.installProgress != nil: return WizardCopy.aiInstallProgress(row.installProgress)
        case .working, .checking, .notInstalled: return WizardCopy.aiState(row.state)
        default:
            if row.needsPreparationRetry { return "Codex preparation is incomplete." }
            if row.preparationUnverified { return "Could not verify Codex preparation. Check again." }
            return WizardCopy.aiState(row.state)
        }
    }

    @ViewBuilder private var mark: some View {
        if row.isUpdating {
            ProgressView().controlSize(.small)
        } else {
            switch row.state {
            case .checking, .working: ProgressView().controlSize(.small)
            case _ where row.needsPreparationRetry || row.preparationUnverified: symbol("exclamationmark.triangle.fill", AppColor.caution)
            case .signedIn: symbol("checkmark.circle.fill", AppColor.good)
            case .unknown: symbol("questionmark.circle", .secondary)
            case .signedOut, .needsProvider: symbol("key", AppColor.caution)
            case .failed: symbol("exclamationmark.triangle.fill", AppColor.caution)
            case .notInstalled, .notAdded: symbol("minus.circle", .secondary)
            }
        }
    }

    private func symbol(_ name: String, _ colour: Color) -> some View {
        Image(systemName: name).font(.system(size: 17)).foregroundStyle(colour).accessibilityHidden(true)
    }

    @ViewBuilder private var action: some View {
        switch row.state {
        case .notInstalled(canInstall: true, _):
            Button(WizardCopy.aiInstall) { install(row) }.accessibilityLabel(WizardCopy.aiInstall + " " + row.name)
        case .notAdded where row.canAdd:
            let title = row.needsPreparationRetry ? WizardCopy.aiRetryPreparation : WizardCopy.aiAdd
            Button(title) { add(row) }.accessibilityLabel(title + " " + row.name)
        case .signedOut(canSignIn: true), .unknown(canSignIn: true):
            Button(WizardCopy.aiSignIn) { signIn(row) }.accessibilityLabel(WizardCopy.aiSignIn + " " + row.name)
        case .signedIn where !row.needsPreparationRetry && !row.preparationUnverified && !row.isUpdating:
            Text(WizardCopy.aiStatusReady)
                .font(.caption.weight(.semibold))
                .foregroundStyle(AppColor.good)
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Capsule().fill(AppColor.good.opacity(0.14)))
        default: EmptyView()
        }
    }
}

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
        if let signedIn = rows.first(where: { $0.state == .signedIn }) { return WizardCopy.aiDetected(signedIn.name) }
        return rows.isEmpty ? WizardCopy.aiMissing : WizardCopy.aiUnverified
    }

    /// What the buttons do (`SetupView`): install, add and sign in one AI, and read them all again.
    let install: (HerdrAIRow) -> Void
    let add: (HerdrAIRow) -> Void
    let signIn: (HerdrAIRow) -> Void
    let again: () -> Void
    var unavailableMutations: Set<HerdrAIRow.Mutation> = []

    var body: some View {
        VStack(spacing: 22) {
            HeroHeader(title: WizardCopy.aiTitle, detail: WizardCopy.aiIntro(flow.herdrServer?.name ?? "")) {
                SymbolTile(symbol: "sparkles", colour: AppColor.plum, size: 60)
            }
            VStack(alignment: .leading, spacing: 8) {
                if let rows = flow.aiRows?.map({ $0.blocking(unavailableMutations) }) {
                    if !rows.isEmpty {
                        let guidance = Self.guidance(for: flow, reading: reading)
                        Text(guidance).font(.callout.weight(.medium))
                            .fixedSize(horizontal: false, vertical: true)
                            .onChange(of: guidance, initial: true) { _, value in AccessibilityNotification.Announcement(value).post() }
                    }
                    if rows.isEmpty { StatusCard(kind: .warning, title: WizardCopy.noAIsTitle, detail: WizardCopy.noAIsDetail) }
                    if rows.isEmpty || !unavailableMutations.isEmpty || rows.contains(where: \.needsWorkspaceUpdate) {
                        if !rows.isEmpty {
                            StatusCard(kind: .info, title: "Some AI setup actions require a workspace update.", detail: WizardCopy.noAIsDetail)
                        }
                        SettingsPaneButton(title: "Software Update…", pane: .updates)
                    }
                    ForEach(rows) { row in
                        SetupAIRowView(row: row, install: install, add: add, signIn: signIn)
                            .disabled(flow.aiOfferNeedsRefresh || flow.aiMutationWorking)
                    }
                    HStack {
                        Spacer()
                        Button(WizardCopy.aiAgain, action: again).controlSize(.small)
                            .disabled(rows.contains { $0.state == .working || $0.state == .checking })
                    }.padding(.top, 4)
                } else {
                    StatusCard(kind: .working, title: WizardCopy.aiChecking)
                }
            }.frame(maxWidth: AppleMetrics.column)
        }
    }
}

/// One AI: its mark, its name, how it stands in a few words, and the one thing to do next.
struct SetupAIRowView: View {
    let row: HerdrAIRow
    let install: (HerdrAIRow) -> Void
    let add: (HerdrAIRow) -> Void
    let signIn: (HerdrAIRow) -> Void

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            mark.frame(width: 22)
            VStack(alignment: .leading, spacing: 2) {
                Text(row.name).font(.body.weight(.semibold))
                Text(status).font(.callout).foregroundStyle(.secondary).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                AIPreparationDetails(steps: row.preparation)
            }
            Spacer(minLength: 8)
            if row.canAdd && row.needsPreparationRetry && row.state != .notAdded && row.state != .working {
                Button(WizardCopy.aiRetryPreparation) { add(row) }
            }
            action
        }
        .padding(.horizontal, 14).padding(.vertical, 10).appleCard(padding: 0)
        .accessibilityElement(children: .contain).accessibilityLabel(row.name + ": " + status)
    }

    private var status: String {
        switch row.state {
        case .working, .checking, .notInstalled: return WizardCopy.aiState(row.state)
        default:
            if row.needsPreparationRetry { return "Codex preparation is incomplete." }
            if row.preparationUnverified { return "Could not verify Codex preparation. Check again." }
            return WizardCopy.aiState(row.state)
        }
    }

    @ViewBuilder private var mark: some View {
        switch row.state {
        case .checking, .working: ProgressView().controlSize(.small)
        case _ where row.needsPreparationRetry || row.preparationUnverified: symbol("exclamationmark.triangle.fill", AppColor.caution)
        case .signedIn: symbol("checkmark.circle.fill", AppColor.good)
        case .unknown: symbol("questionmark.circle", .secondary)
        case .signedOut: symbol("key", AppColor.caution)
        case .failed: symbol("exclamationmark.triangle.fill", AppColor.caution)
        case .notInstalled, .notAdded: symbol("minus.circle", .secondary)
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
        default: EmptyView()
        }
    }
}

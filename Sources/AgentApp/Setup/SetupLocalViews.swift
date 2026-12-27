import SwiftUI

/// Connect on a Mac where nothing runs yet: what setting it up installs and where, in the order it happens, then
/// one button (in the window's footer). While it works the card says what it is doing; when it stops, why.
struct SetupLocalOffer: View {
    let setup: HerdrLocalSetup
    /// Setting up also answers what an AI asks the first time; the person can say no to that part.
    @Binding var answers: Bool
    /// The usual port led somewhere else and another was taken: said in one line, so the port is no surprise later.
    var portNote: String? = nil

    var body: some View {
        switch setup {
        case .offer(let hasCore):
            VStack(alignment: .leading, spacing: 14) {
                // Everything "Set Up This Mac" agrees to is in view, none of it behind a fold.
                Text(WizardCopy.partsTitle).font(.headline).accessibilityAddTraits(.isHeader)
                VStack(alignment: .leading, spacing: 11) {
                    item("gearshape.2.fill", AppColor.sky, WizardCopy.serviceItem, WizardCopy.serviceDetail)
                    item("terminal.fill", AppColor.sage, WizardCopy.coreItem, hasCore ? WizardCopy.coreThere : WizardCopy.coreDetail, done: hasCore)
                    item("folder.fill", AppColor.clay, WizardCopy.folderItem, WizardCopy.folderDetail)
                }
                Text(WizardCopy.removeLater).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                SettingSwitch(title: WizardCopy.answersItem, detail: WizardCopy.answersDetail, isOn: $answers)
                if let portNote { Text(portNote).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true) }
            }
        case .working(let step):
            switch step {
            case .checkingRelease:
                StatusCard(kind: .working, title: "Checking the SwarmHub service release…", detail: WizardCopy.fetchingDetail)
            case .fetching(let download):
                StatusCard(kind: .info, title: WizardCopy.fetching) {
                    ProgressView(value: Double(download.received), total: Double(max(download.total, 1))) {
                        Text(download.attempt > 1 ? "Attempt \(download.attempt) of 3" : "SwarmHub service")
                    } currentValueLabel: {
                        Text("\(ByteCountFormatter.string(fromByteCount: Int64(download.received), countStyle: .file)) of \(ByteCountFormatter.string(fromByteCount: Int64(download.total), countStyle: .file))")
                            .monospacedDigit()
                    }
                }
            case .verifying:
                StatusCard(kind: .working, title: "Verifying the SwarmHub service…", detail: "Checking the downloaded program against the signed release.")
            case .fetchingCore:
                StatusCard(kind: .working, title: WizardCopy.fetchingCore, detail: WizardCopy.coreDetail)
            case .installing:
                StatusCard(kind: .working, title: WizardCopy.installing, detail: WizardCopy.installingDetail)
            case .checkingConnection:
                StatusCard(kind: .working, title: "Checking the connection…")
            }
        case .stopped:
            StatusCard(kind: .info, title: WizardCopy.setUpStopped)
        case .failedDownload(let line, let advice), .failed(let line, let advice):
            if let advice {
                StatusCard(kind: .warning, title: WizardCopy.setUpFailed, detail: line) {
                    Text(advice.line)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            } else {
                StatusCard(kind: .warning, title: WizardCopy.setUpFailed, detail: line)
            }
        }
    }

    /// One thing that is installed: its mark, its name and one sentence. `done`: it is here already.
    private func item(_ symbol: String, _ colour: Color, _ title: String, _ detail: String, done: Bool = false) -> some View {
        HStack(alignment: .top, spacing: 12) {
            SymbolTile(symbol: symbol, colour: colour, size: 30)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(title).font(.body.weight(.semibold))
                    if done { Image(systemName: "checkmark.circle.fill").font(.system(size: 13)).foregroundStyle(AppColor.good).accessibilityHidden(true) }
                }
                Text(detail).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }.accessibilityElement(children: .combine)
    }
}

/// Step 2 (Managed cloud path): effortless 1-click private cloud workspace.
/// When `ManagedHosting.isAvailable` is false, shows what 1-click Managed cloud includes and lets
/// the user jump straight into This Mac in one click (no dead end, nothing created or charged).
struct SetupManagedCloudStep: View {
    let state: ManagedHosting.ProvisioningState

    var body: some View {
        VStack(spacing: 22) {
            HeroHeader(title: ManagedHosting.cloudHeader, detail: ManagedHosting.cloudIntro) {
                SymbolTile(symbol: "icloud.fill", colour: AppColor.sky, size: 60)
            }
            VStack(alignment: .leading, spacing: 16) {
                statusCard
                VStack(alignment: .leading, spacing: 11) {
                    benefit("bolt.fill", AppColor.clay, ManagedHosting.cloudAlwaysOnTitle, ManagedHosting.cloudAlwaysOnDetail)
                    benefit("sparkles", AppColor.plum, ManagedHosting.cloudZeroSetupTitle, ManagedHosting.cloudZeroSetupDetail)
                    benefit("iphone.and.arrow.forward", AppColor.sage, ManagedHosting.cloudSyncTitle, ManagedHosting.cloudSyncDetail)
                }
                .appleCard(padding: 14)
                if case .comingSoon = state {
                    SetupInlineBanner(symbol: "hand.raised.fill", text: ManagedHosting.cloudNotChargedNote)
                }
            }
            .frame(maxWidth: AppleMetrics.column)
        }
    }

    @ViewBuilder private var statusCard: some View {
        switch state {
        case .comingSoon:
            StatusCard(kind: .info, title: ManagedHosting.title, detail: ManagedHosting.detail)
        case .readyToLaunch:
            StatusCard(kind: .good, title: ManagedHosting.cloudTitle, detail: ManagedHosting.cloudDetail)
        case .provisioning(let progress):
            StatusCard(kind: .working, title: ManagedHosting.cloudLaunching, detail: progress)
        case .failed(let reason):
            StatusCard(kind: .warning, title: ManagedHosting.cloudTitle, detail: reason)
        }
    }

    private func benefit(_ symbol: String, _ colour: Color, _ title: String, _ detail: String) -> some View {
        HStack(alignment: .top, spacing: 12) {
            SymbolTile(symbol: symbol, colour: colour, size: 30)
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.body.weight(.semibold))
                Text(detail).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .combine)
    }
}

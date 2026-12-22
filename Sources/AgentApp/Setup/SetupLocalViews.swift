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
            VStack(alignment: .leading, spacing: 12) {
                Text(WizardCopy.setUpTitle).font(.headline).fixedSize(horizontal: false, vertical: true).accessibilityAddTraits(.isHeader)
                VStack(alignment: .leading, spacing: 11) {
                    item("gearshape.2.fill", AppColor.sky, WizardCopy.serviceItem, WizardCopy.serviceDetail)
                    item("terminal.fill", AppColor.sage, WizardCopy.coreItem, hasCore ? WizardCopy.coreThere : WizardCopy.coreDetail, done: hasCore)
                    item("folder.fill", AppColor.clay, WizardCopy.folderItem, WizardCopy.folderDetail)
                }
                Divider()
                SettingSwitch(title: WizardCopy.answersItem, detail: WizardCopy.answersDetail, symbol: "checkmark.shield.fill", colour: AppColor.plum, isOn: $answers)
                if let portNote { Text(portNote).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true) }
                Text(WizardCopy.setUpNote).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }.appleCard(padding: 14)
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
            case .installing:
                StatusCard(kind: .working, title: WizardCopy.installing, detail: WizardCopy.installingDetail)
            case .checkingConnection:
                StatusCard(kind: .working, title: "Checking the connection…")
            }
        case .failed(let line), .failedDownload(let line):
            StatusCard(kind: .warning, title: WizardCopy.setUpFailed, detail: line) {
                Text(WizardCopy.localDownloadRecovery)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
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

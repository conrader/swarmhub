import AppKit
import SwiftUI

/// Settings → About, under the version and the way to Software Update (`UpdateCheckRow`): this build's identity,
/// UI diagnostics log access, and the acknowledgements. Everything else about updates is in Software Update (`SoftwareUpdatePane`).
struct SettingsAboutPane: View {
    private let info = AppBuildInfo.current()
    @State private var copiedDiagnosticsPath = false
    @AppStorage(UIInteractionLog.enabledKey) private var logsInteractions = false

    var body: some View {
        SettingsSectionCard(title: "Build") {
            VStack(alignment: .leading, spacing: 0) {
                SettingsInfoRow(label: "Build") {
                    Text(info.shortSHA.map { $0 + (info.dirty ? " (uncommitted changes)" : "") } ?? "not packaged")
                        .font(.system(.callout, design: .monospaced))
                        .textSelection(.enabled)
                }
                SettingsRowDivider()
                SettingsInfoRow(label: "Releases") {
                    Text("github.com/\(AppConstants.releasesRepo)")
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                        .textSelection(.enabled)
                }
            }
        }
        SettingsSectionCard(title: "Diagnostics") {
            VStack(alignment: .leading, spacing: 10) {
                Text("UI Click & Error Log")
                    .font(.body.weight(.medium))
                Text(UIClickDiagnostics.shared.resolvedLogURL.path)
                    .font(.caption.monospaced())
                    .foregroundStyle(AppColor.secondaryText)
                    .textSelection(.enabled)
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                HStack(spacing: 8) {
                    Button("Reveal UI Diagnostics Log", systemImage: "folder") {
                        UIClickDiagnostics.shared.revealLogInFinder()
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .accessibilityIdentifier("settings.diagnostics.reveal")
                    Button(copiedDiagnosticsPath ? "Copied" : "Copy Path", systemImage: copiedDiagnosticsPath ? "checkmark" : "doc.on.doc") {
                        copyToPasteboard(UIClickDiagnostics.shared.resolvedLogURL.path)
                        copiedDiagnosticsPath = true
                        DispatchQueue.main.asyncAfter(deadline: .now() + .seconds(2)) {
                            copiedDiagnosticsPath = false
                        }
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .accessibilityIdentifier("settings.diagnostics.copyPath")
                }
                SettingsRowDivider()
                SettingsControlRow(
                    title: "Log how I use the interface",
                    detail: "Local only — never leaves this Mac. Off by default. Logs clicks, navigation, scroll bursts, and dead clicks with zero typed text. Entries are deleted after 30 days.",
                    alignment: .top
                ) {
                    Toggle(L10n.tr("Log how I use the interface"), isOn: $logsInteractions)
                        .labelsHidden()
                        .toggleStyle(.appleSwitch)
                        .accessibilityLabel(L10n.tr("Log how I use the interface"))
                        .accessibilityIdentifier("settings.diagnostics.interactionLog")
                        .onChange(of: logsInteractions) { _, enabled in UIInteractionLog.shared.setEnabled(enabled) }
                }
                if logsInteractions {
                    Button(L10n.tr("Reveal Interaction Log"), systemImage: "folder") {
                        UIInteractionLog.shared.revealInFinder()
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .accessibilityIdentifier("settings.diagnostics.revealInteractionLog")
                }
            }
        }
        AcknowledgementsSection()
    }
}

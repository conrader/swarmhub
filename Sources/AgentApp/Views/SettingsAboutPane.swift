import AppKit
import SwiftUI

/// Settings → About, under the version and the way to Software Update (`UpdateCheckRow`): this build's identity,
/// UI diagnostics log access, and the acknowledgements. Everything else about updates is in Software Update (`SoftwareUpdatePane`).
struct SettingsAboutPane: View {
    private let info = AppBuildInfo.current()
    @State private var copiedDiagnosticsPath = false

    var body: some View {
        Section {
            LabeledContent("Build", value: info.shortSHA.map { $0 + (info.dirty ? " (uncommitted changes)" : "") } ?? "not packaged")
            Text("Releases: github.com/\(AppConstants.releasesRepo)").font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
        }
        Section("Diagnostics") {
            VStack(alignment: .leading, spacing: 8) {
                Text("UI Click & Error Log").font(.callout.weight(.medium))
                Text(UIClickDiagnostics.shared.resolvedLogURL.path)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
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
            }
            .padding(.vertical, 2)
        }
        AcknowledgementsSection()
    }
}

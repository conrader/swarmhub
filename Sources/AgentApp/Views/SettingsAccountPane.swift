import SwiftUI

/// Settings → Servers: the active server’s connection, AIs, helpers, skills and projects, and the
/// Grok Bot import where Grok Bot is on this Mac.
struct SettingsAccountPane: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    @Binding var serverAIsRequest: HerdrServer?
    @Binding var serverPartRequest: HerdrSettingsSection.Part?

    var body: some View {
        VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
            HerdrSettingsSection(serverAIsRequest: $serverAIsRequest, partRequest: $serverPartRequest)
            SettingsGrokSection()
            if store.canReviewStoreBackups {
                SettingsSectionCard(title: "Backups") {
                    SettingsControlRow(
                        title: "Saved store backups",
                        detail: "Inspect or restore previous workspace snapshots."
                    ) {
                        Button("Review saved backups") {
                            openWindow(id: ContentView.windowID)
                            store.reviewStoreBackups()
                        }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                    }
                }
            }
        }
    }
}

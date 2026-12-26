import SwiftUI

/// Settings → Servers: the active server, one subject at a time (`HerdrSettingsSection.Part`).
struct SettingsAccountPane: View {
    @Binding var serverAIsRequest: HerdrServer?
    @Binding var serverPartRequest: HerdrSettingsSection.Part?

    var body: some View {
        HerdrSettingsSection(serverAIsRequest: $serverAIsRequest, partRequest: $serverPartRequest)
    }
}

/// The saved copies of the chats on this Mac, when there are any to look at.
struct SettingsBackupsSection: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        if store.canReviewStoreBackups {
            SettingsSectionCard(title: L10n.tr("Backups")) {
                SettingsControlRow(title: L10n.tr("Saved store backups"), detail: L10n.tr("Inspect or restore previous workspace snapshots.")) {
                    Button(L10n.tr("Review saved backups")) {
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

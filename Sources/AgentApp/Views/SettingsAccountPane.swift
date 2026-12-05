import SwiftUI

/// Settings → Servers: the active server’s connection, AIs, helpers, skills and projects, and the
/// Grok Bot import where Grok Bot is on this Mac.
struct SettingsAccountPane: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    @Binding var serverAIsRequest: HerdrServer?

    var body: some View {
        VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
            HerdrSettingsSection(serverAIsRequest: $serverAIsRequest)
            SettingsGrokSection()
            if store.canReviewStoreBackups {
                Button("Review saved backups") {
                    openWindow(id: ContentView.windowID)
                    store.reviewStoreBackups()
                }
            }
        }
    }
}

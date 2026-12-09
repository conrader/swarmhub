import SwiftUI

/// Settings → Integrations: native workspace integrations managed by the operator.
@MainActor
struct SettingsIntegrationsPane: View {
    var body: some View {
        Form {
            GmailIntegrationSection()
            Section {
                GoogleDriveIntegrationSection()
            }
            Section {
                GoogleCalendarIntegrationSection()
            }
            Section {
                WhatsAppIntegrationSection()
            }
        }
        .formStyle(.grouped)
    }
}

import SwiftUI

struct WorkspaceCIFailureRow: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let failure: HerdrClient.CIFailure
    @State private var saving = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(failure.pullRequest.replacingOccurrences(of: "https://github.com/", with: "")).font(.body.weight(.medium))
            Text("\(failure.bot) · \(server.name)").font(.callout).foregroundStyle(.secondary)
            HStack {
                if let url = failure.checkURL { Link("Open failed check", destination: url) }
                Button("Mark reviewed") {
                    saving = true
                    error = nil
                    Task {
                        defer { saving = false }
                        do { try await store.dismissCI(failure, on: server) } catch { self.error = error.localizedDescription }
                    }
                }.disabled(saving)
            }.controlSize(.small)
            if let error { Text(error).font(.callout).foregroundStyle(.secondary) }
        }.padding(6)
            .attentionAction("Dismiss") { Task { try? await store.dismissCI(failure, on: server) } }
    }
}

import SwiftUI

struct WorkspaceCIFailureRow: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let failure: HerdrClient.CIFailure
    @State private var saving = false
    private var error: String? { store.ciReviewProblems[AttentionMark.ci(failure, on: server).key] }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(failure.pullRequest.replacingOccurrences(of: "https://github.com/", with: "")).font(.body.weight(.medium))
            Text("\(failure.bot) · \(server.name)").font(.callout).foregroundStyle(.secondary)
            HStack {
                if let url = failure.checkURL { Link("Open failed check", destination: url) }
                Button("Mark reviewed") {
                    saving = true
                    Task {
                        defer { saving = false }
                        try? await store.dismissCI(failure, on: server)
                    }
                }.buttonStyle(.appleSecondary).disabled(saving)
            }.controlSize(.small)
            if let error { Text(error).font(.callout).foregroundStyle(.secondary) }
        }.padding(6)
            .attentionAction("Dismiss") { Task { try? await store.dismissCI(failure, on: server) } }
    }
}

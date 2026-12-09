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
                    UIClickDiagnostics.shared.recordUIAction(action: "mark_ci_reviewed", source: "ci_failure_row")
                    saving = true
                    Task {
                        defer { saving = false }
                        do {
                            try await store.dismissCI(failure, on: server)
                        } catch {
                            UIClickDiagnostics.shared.recordUIError(
                                domain: "ci_review",
                                error: error.localizedDescription,
                                action: "mark_ci_reviewed",
                                userVisible: store.ciReviewProblems[AttentionMark.ci(failure, on: server).key] != nil
                            )
                        }
                    }
                }.buttonStyle(.appleSecondary).disabled(saving)
            }.controlSize(.small)
            if let error { Text(error).font(.callout).foregroundStyle(.secondary) }
        }.padding(6)
            .attentionAction("Dismiss") {
                UIClickDiagnostics.shared.recordUIAction(action: "dismiss_ci", source: "ci_failure_row")
                Task {
                    do {
                        try await store.dismissCI(failure, on: server)
                    } catch {
                        UIClickDiagnostics.shared.recordUIError(
                            domain: "ci_review",
                            error: error.localizedDescription,
                            action: "dismiss_ci",
                            userVisible: store.ciReviewProblems[AttentionMark.ci(failure, on: server).key] != nil
                        )
                    }
                }
            }
    }
}

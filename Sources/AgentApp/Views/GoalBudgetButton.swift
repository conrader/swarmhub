import SwiftUI

/// Edits the command in the composer. The person can review it before sending.
struct GoalBudgetButton: View {
    @Binding var draft: String
    var sample = false
    let focusComposer: () -> Void
    @State private var showing = false
    var body: some View {
        if SlashCommand.editableGoal(in: draft) != nil {
            Button("Budget…") { showing = true }
                .modifier(GoalBudgetPopover(draft: $draft, sample: sample, showing: $showing, focusComposer: focusComposer))
        }
    }
}

struct GoalBudgetPopover: ViewModifier {
    @Binding var draft: String
    let sample: Bool
    @Binding var showing: Bool
    let focusComposer: () -> Void
    @State private var amount = ""
    @State private var perGoal = true

    func body(content: Content) -> some View {
        content.popover(isPresented: $showing) {
            if let command = SlashCommand.editableGoal(in: draft) {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Spending limit").font(.headline)
                    Picker("Count spending from", selection: $perGoal) {
                        Text("This goal’s steps").tag(true)
                        Text("Entire session").tag(false)
                    }
                    TextField("Amount in USD", text: $amount)
                    Text(sample ? "Sample goals run locally. Only the example session balance counts toward a session limit." : "OpenCode checks its estimate before each step. A running step can exceed the limit.")
                        .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    HStack {
                        Spacer()
                        Button("Cancel") { showing = false }
                        Button("Apply") {
                            guard let updated = command.settingBudget(amount, perGoal: perGoal) else { return }
                            draft = updated
                            showing = false
                            focusComposer()
                        }.disabled(command.settingBudget(amount, perGoal: perGoal) == nil)
                    }
                }
                .padding(14).frame(width: 285)
                .onAppear {
                    guard case .start(_, _, let existing, let goal) = command else { return }
                    amount = existing.map { String(format: "%.2f", locale: Locale(identifier: "en_US_POSIX"), $0) } ?? ""
                    perGoal = existing == nil || goal
                }
            }
        }
    }
}

import SwiftUI

enum FirstTask: CaseIterable {
    case checklist, email, notes

    var title: String {
        switch self {
        case .checklist: "Plan a meeting"
        case .email: "Rewrite an email"
        case .notes: "Draft release notes"
        }
    }

    var symbol: String {
        switch self {
        case .checklist: "checklist"
        case .email: "envelope"
        case .notes: "doc.text"
        }
    }

    var prompt: String {
        let task = switch self {
        case .checklist: "Plan a 20-minute project kickoff. Give me a timed agenda and a checklist of decisions to make."
        case .email: "Rewrite this email in two friendly, concise ways, each with a subject line. “Our demo moved to Thursday at noon. Please let me know if you can join.”"
        case .notes: ReleaseNotesExample.prompt
        }
        return task + "\nReply in this chat only. Do not use tools, access files or send anything."
    }
}

extension AppStore {
    func draftFirstTask(_ task: FirstTask, for bot: Bot) {
        guard bot.showsReleaseNotesExample, !bot.isDemo, bot.backend == .herdr,
              drafts.text(for: bot.id).isEmpty else { return }
        let intake = attachmentIntake(for: bot.id)
        guard intake.items.isEmpty, !intake.isReading else { return }
        drafts.set(task.prompt, for: bot.id)
        composerFocus = bot.id
    }
}

struct FirstTaskChoices: View {
    @ObservedObject var entry: ComposerDrafts.Entry
    @ObservedObject var intake: AttachmentIntake
    let server: HerdrServer
    var openIntegrations: (() -> Void)? = nil
    let choose: (FirstTask) -> Void

    private var destination: String {
        server.kind == .local ? "Runs on this Mac." : "Runs on \(server.name)."
    }

    var body: some View {
        VStack(spacing: 14) {
            if entry.text.isEmpty && intake.items.isEmpty && !intake.isReading {
                ViewThatFits(in: .horizontal) {
                    HStack { choices }
                    VStack { choices }
                }
            }
            if let openIntegrations {
                HStack(spacing: 10) {
                    SymbolTile(symbol: "app.connected.to.app.below.fill", colour: AppColor.sky, size: 28)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(WizardCopy.integrationsDiscoveryTitle).font(.callout.weight(.semibold))
                        Text(WizardCopy.integrationsDiscoveryDetail).font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                    Spacer(minLength: 8)
                    Button(WizardCopy.integrationsDiscoveryAction, action: openIntegrations)
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                }
                .appleCard(padding: 12)
                .frame(maxWidth: AppleMetrics.column)
            }
            Text("\(destination) Your AI provider may receive your message and any attachments.")
                .font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
        }.frame(maxWidth: .infinity).padding(.horizontal)
    }

    private var choices: some View {
        ForEach(FirstTask.allCases, id: \.self) { task in
            Button { choose(task) } label: { Label(task.title, systemImage: task.symbol) }
                .buttonStyle(.appleSecondary)
                .accessibilityHint("Adds a sample task to the message field for you to review.")
                .help(task.prompt)
        }
    }
}

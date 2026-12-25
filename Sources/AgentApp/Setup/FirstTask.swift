import SwiftUI

enum FirstTask: CaseIterable {
    case checklist, email, notes

    var title: String {
        switch self {
        case .checklist: L10n.tr("Plan a meeting")
        case .email: L10n.tr("Rewrite an email")
        case .notes: L10n.tr("Draft release notes")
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
    let choose: (FirstTask) -> Void

    private var destination: String {
        server.kind == .local ? L10n.tr("Runs on this Mac.") : L10n.tr("Runs on %@.", server.name)
    }

    var body: some View {
        VStack(spacing: 14) {
            if entry.text.isEmpty && intake.items.isEmpty && !intake.isReading {
                ViewThatFits(in: .horizontal) {
                    HStack { choices }
                    VStack { choices }
                }
            }
            Text(destination + " " + L10n.tr("Your AI provider may receive your message and any attachments."))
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

/// Under the first answer of the first bot: what was left out of the setup so that the answer came first. Gone with the
/// next message, or once there is a second bot.
struct AfterFirstAnswer: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var bot: Bot

    static func shows(for bot: Bot, among bots: [Bot]) -> Bool {
        guard bot.backend == .herdr, !bot.isDemo, !bot.isReadOnlyArchive, bot.grokSourceID == nil,
              bots.filter({ !$0.isDemo && !$0.isReadOnlyArchive }).count == 1,
              bot.messages.filter({ $0.role == .user }).count == 1,
              let last = bot.messages.last, last.role == .assistant else { return false }
        return !last.isStreaming && !last.content.isEmpty
    }

    var body: some View {
        if Self.shows(for: bot, among: store.bots) {
            VStack(alignment: .leading, spacing: 8) {
                Text(WizardCopy.nextTitle).font(.callout.weight(.semibold)).foregroundStyle(.secondary).accessibilityAddTraits(.isHeader)
                ViewThatFits(in: .horizontal) {
                    HStack { choices }
                    VStack(alignment: .leading) { choices }
                }
            }.frame(maxWidth: .infinity, alignment: .leading).padding(.top, 12)
        }
    }

    @ViewBuilder private var choices: some View {
        Button { store.showingIntegrations = true } label: { Label(WizardCopy.nextTools, systemImage: "app.connected.to.app.below.fill") }.buttonStyle(.appleSecondary)
        Button { store.showingNewBot = true } label: { Label(WizardCopy.nextBot, systemImage: "plus.bubble") }.buttonStyle(.appleSecondary)
        Button { store.editingBot = bot } label: { Label(WizardCopy.nextLook, systemImage: "pencil") }.buttonStyle(.appleSecondary)
    }
}

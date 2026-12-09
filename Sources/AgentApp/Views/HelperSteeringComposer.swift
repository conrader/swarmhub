import Combine
import SwiftUI

struct HelperSteeringComposer: View {
    let draft: HelperSteeringDraft
    let chatID: UUID
    let jump: JumpToLatestButton

    var body: some View {
        StoreAware { relay in
            HelperSteeringComposerBody(store: relay.store, draft: draft, chatID: chatID, jump: jump)
        }
    }
}

private struct HelperSteeringComposerBody: View {
    let store: AppStore
    @ObservedObject var draft: HelperSteeringDraft
    let chatID: UUID
    let jump: JumpToLatestButton
    @FocusState private var focused: Bool
    @State private var rejected = false

    private var focusBinding: some View {
        ComposerFocusListener(chatID: chatID, signal: store.composerFocusSignal) {
            focused = true
            store.composerFocus = nil
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack {
                Image(systemName: "arrow.turn.down.right")
                Text("Steering " + draft.target.name).fontWeight(.semibold)
                Text(verbatim: draft.target.task).lineLimit(1).foregroundStyle(.secondary)
                Spacer(minLength: 0)
                jump
                Button {
                    store.helperSteeringDrafts.removeValue(forKey: chatID)
                    store.composerFocus = chatID
                } label: { Image(systemName: "xmark") }.buttonStyle(.plain).accessibilityLabel("Cancel helper guidance")
            }.font(.caption).help(draft.target.reference)
            HStack {
                TextField("Instruction for " + draft.target.name, text: $draft.text)
                    .textFieldStyle(.plain).focused($focused).onSubmit(submit)
                Button(action: submit) { Image(systemName: "arrow.up") }
                    .buttonStyle(ComposerRoundButtonStyle(prominent: true))
                    .disabled(draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityLabel("Send helper guidance")
            }
            if rejected { Text("Could not send this instruction to the selected session.").font(.caption).foregroundStyle(.secondary) }
        }.padding(12).background(AppColor.card, in: RoundedRectangle(cornerRadius: 12))
            .padding(.horizontal, 18).padding(.vertical, 8).frame(maxWidth: 768)
            .onAppear { focused = true }
            .background(focusBinding)
    }

    private func submit() { rejected = !store.submitHelperSteering(in: chatID) }
}

/// A parent instruction remains distinct from what a helper reports doing.
struct HelperGuidanceCard: View {
    let selection: HerdrHelperSelection
    @ObservedObject var bot: Bot

    var body: some View {
        HelperGuidanceHistory(selection: selection, bot: bot) { instructions in
            if let row = instructions.last {
                VStack(alignment: .leading, spacing: 5) {
                    Label("Latest guidance via " + bot.name, systemImage: "arrow.turn.down.right")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    Text(verbatim: row.content).textSelection(.enabled)
                    if row.metadata[TurnWaitCopy.key] == "waiting" {
                        Text("Queued in " + bot.name + "’s chat").font(.caption).foregroundStyle(.secondary)
                    } else if let status = SteerCopy.caption(row, botName: bot.name) {
                        Text(status).font(.caption).foregroundStyle(.secondary)
                    }
                }.frame(maxWidth: .infinity, alignment: .leading).inspectorCard()
            }
        }
    }
}

/// Observes composer focus requests for one chat via Combine so hidden pooled slots never invalidate
/// SwiftUI view graphs on unrelated focus changes and revealed slots never miss a focus request if
/// SwiftUI `.task(id:)` / `.onChange` were skipped across freeze/hide transitions.
struct ComposerFocusListener: View {
    @MainActor private final class Observer: ObservableObject {
        private var chatID: UUID?
        private weak var signal: ComposerFocusSignal?
        private weak var activeBox: PooledHostActiveBox?
        private var envHostActive = true
        private var onMatch: () -> Void = {}
        private var cancellable: AnyCancellable?
        private var lastMatchedRevision: UInt64?

        private var isHostActive: Bool { activeBox?.isActive ?? envHostActive }

        func configure(
            chatID: UUID,
            signal: ComposerFocusSignal,
            activeBox: PooledHostActiveBox?,
            envHostActive: Bool,
            onMatch: @escaping () -> Void
        ) {
            let signalChanged = self.signal !== signal
            self.chatID = chatID
            self.signal = signal
            self.activeBox = activeBox
            self.envHostActive = envHostActive
            self.onMatch = onMatch

            if signalChanged {
                cancellable = signal.requests.sink { [weak self] targetID in
                    self?.handleRequest(targetID)
                }
            }
            scheduleSyncIfPending()
        }

        func handleHostActiveChanged(_ active: Bool) {
            guard active else { return }
            syncIfPending()
        }

        private func handleRequest(_ targetID: UUID) {
            guard targetID == chatID, isHostActive, let signal else { return }
            lastMatchedRevision = signal.revision
            onMatch()
        }

        private func scheduleSyncIfPending() {
            guard isHostActive,
                  let signal,
                  signal.target == chatID,
                  lastMatchedRevision != signal.revision else { return }
            DispatchQueue.main.async { [weak self] in
                self?.syncIfPending()
            }
        }

        func syncIfPending() {
            guard isHostActive,
                  let signal,
                  signal.target == chatID,
                  lastMatchedRevision != signal.revision else { return }
            lastMatchedRevision = signal.revision
            onMatch()
        }
    }

    let chatID: UUID
    let signal: ComposerFocusSignal
    let onMatch: () -> Void
    @Environment(\.pooledHostActive) private var envHostActive
    @Environment(\.pooledHostActiveBox) private var activeBox
    @StateObject private var observer = Observer()

    var body: some View {
        let active = activeBox?.isActive ?? envHostActive
        let _ = observer.configure(
            chatID: chatID,
            signal: signal,
            activeBox: activeBox,
            envHostActive: envHostActive,
            onMatch: onMatch
        )
        Color.clear
            .onAppear { observer.syncIfPending() }
            .onChange(of: active) { _, next in
                observer.handleHostActiveChanged(next)
            }
    }
}

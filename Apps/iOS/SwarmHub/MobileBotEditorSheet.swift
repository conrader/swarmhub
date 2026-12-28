import SwiftUI
import SwarmHubCore
@preconcurrency import BotAvatarsKit

/// A bot's name and avatar, for one that exists or a new one. The name goes to the bot's settings and the avatar to the
/// shared layout, so the Mac shows both without being asked.
struct MobileBotEditorSheet: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let connection: UUID
    /// Called with the bot once everything is saved.
    var saved: (Bot) -> Void = { _ in }
    @State private var draft: BotEditorDraft
    @State private var saving = false
    @State private var problem: String?
    @FocusState private var editsName: Bool
    /// A new bot, also while its avatar still waits to be saved.
    private let isNew: Bool

    init(draft: BotEditorDraft, connection: UUID, saved: @escaping (Bot) -> Void = { _ in }) {
        _draft = State(initialValue: draft)
        self.connection = connection
        self.saved = saved
        isNew = draft.bot == nil
    }

    private var nameProblem: String? { draft.nameProblem(among: store.bots) }
    private var canSave: Bool { !saving && connection == store.connectionID && draft.canSave(among: store.bots) }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    HStack {
                        Spacer()
                        BotMark(botID: draft.id, avatar: draft.avatar, size: 88)
                        Spacer()
                    }
                    .listRowBackground(Color.clear)
                }
                Section {
                    TextField(L10n.tr("Name"), text: $draft.name)
                        .focused($editsName)
                        .submitLabel(.done)
                        .onSubmit { editsName = false }
                        .accessibilityIdentifier("botEditor.name")
                } header: {
                    Text(L10n.tr("Name"))
                } footer: {
                    if let nameProblem {
                        Text(nameProblem).foregroundStyle(.red).accessibilityIdentifier("botEditor.nameProblem")
                    }
                }
                if let problem {
                    Section {
                        Label(problem, systemImage: "exclamationmark.triangle")
                            .font(.footnote).foregroundStyle(.red)
                            .accessibilityIdentifier("botEditor.problem")
                    }
                }
                Section(L10n.tr("Shape")) { AvatarShapeGrid(draft: $draft) }
                Section {
                    AvatarColourGrid(draft: $draft)
                } header: {
                    Text(L10n.tr("Color"))
                } footer: {
                    Text(L10n.tr("SwarmHub for Mac shows the same name and avatar."))
                }
            }
            .disabled(saving)
            .navigationTitle(isNew ? L10n.tr("New bot") : L10n.tr("Edit bot"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.tr("Cancel")) { dismiss() }.disabled(saving)
                }
                ToolbarItem(placement: .confirmationAction) {
                    if saving {
                        ProgressView()
                    } else {
                        Button(draft.bot == nil ? L10n.tr("Create") : L10n.tr("Save"), action: save)
                            .disabled(!canSave)
                            .accessibilityIdentifier("botEditor.save")
                    }
                }
            }
            .interactiveDismissDisabled(saving)
            .onAppear { if isNew { editsName = true } }
        }
    }

    private func save() {
        guard canSave else { return }
        editsName = false
        saving = true
        problem = nil
        Task {
            defer { saving = false }
            do {
                try await store.save(draft, in: connection) { draft = $0 }
                if let bot = draft.bot { saved(bot) }
                dismiss()
            } catch is CancellationError {
            } catch {
                let reason = error.localizedDescription
                problem = isNew && draft.bot != nil
                    ? L10n.tr("The bot was created, but its avatar wasn’t saved. %@", reason)
                    : reason
            }
        }
    }
}

/// The shapes the Mac's picker offers, each drawn in the chosen colour.
private struct AvatarShapeGrid: View {
    @Binding var draft: BotEditorDraft

    private var chosen: BotAvatarType? { draft.mark.map { AvatarKitMap.body(for: $0.shape).type } }

    var body: some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 52), spacing: 8)], spacing: 8) {
            ForEach(UnusedAvatar.shapes, id: \.self) { word in
                let type = AvatarKitMap.body(for: word).type
                let selected = chosen == type
                Button { draft.choose(shape: word) } label: {
                    AvatarMarkView(shape: word, colour: draft.colour, size: 36, mode: .still, seed: draft.seed)
                        .frame(maxWidth: .infinity, minHeight: 52)
                        .background(selected ? AnyShapeStyle(TintShapeStyle().opacity(0.14)) : AnyShapeStyle(HierarchicalShapeStyle.quaternary.opacity(0.4)),
                                    in: RoundedRectangle(cornerRadius: 10))
                        .overlay {
                            if selected { RoundedRectangle(cornerRadius: 10).strokeBorder(.tint, lineWidth: 2) }
                        }
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(L10n.tr(type.preset.label))
                .accessibilityAddTraits(selected ? .isSelected : [])
                .accessibilityIdentifier("botEditor.shape.\(word)")
            }
        }
        .padding(.vertical, 4)
    }
}

private struct AvatarColourGrid: View {
    @Binding var draft: BotEditorDraft

    var body: some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 44), spacing: 4)], spacing: 4) {
            ForEach(AvatarColour.allCases, id: \.self) { colour in
                let selected = draft.mark != nil && draft.colour == colour
                Button { draft.choose(colour: colour) } label: {
                    Circle().fill(colour.onScreen).frame(width: 28, height: 28)
                        .overlay {
                            if selected { Circle().strokeBorder(.tint, lineWidth: 2).padding(-5) }
                        }
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(L10n.tr(colour.rawValue.capitalized))
                .accessibilityAddTraits(selected ? .isSelected : [])
                .accessibilityIdentifier("botEditor.color.\(colour.rawValue)")
            }
        }
    }
}

private extension AvatarColour {
    /// The swatch as a mark is filled with it: black is white in Dark Mode.
    var onScreen: Color {
        BotExchangePalette.adaptive(light: (RGB(hex: hex(dark: false)) ?? .black).hex, dark: (RGB(hex: hex(dark: true)) ?? .white).hex)
    }
}

/// The bot at the top of its chat: its avatar and name, and a tap to change them.
struct ChatHeaderButton: View {
    let bot: Bot
    let avatar: BotListModel.Avatar
    let edit: () -> Void

    var body: some View {
        Button(action: edit) {
            HStack(spacing: 7) {
                BotMark(botID: bot.id, avatar: avatar, size: 28)
                Text(verbatim: bot.name).font(.headline).lineLimit(1).truncationMode(.tail)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(bot.name)
        .accessibilityHint(L10n.tr("Edit name or avatar"))
        .accessibilityIdentifier("chat.header")
    }
}

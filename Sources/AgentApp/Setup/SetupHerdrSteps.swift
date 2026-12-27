import AppKit
import SwiftUI

/// The app's own icon, the one `AppIconAppearance` picks; a plain mark where no icon file can be read.
struct SetupAppMark: View {
    var size: CGFloat = 72
    var body: some View {
        AppIconMark(size: size) { SymbolTile(symbol: "bubble.left.and.bubble.right.fill", colour: AppColor.sky, size: size * 0.86) }
    }
}

extension HerdrServer.Kind {
    /// The symbol and colour a place bots can run has wherever it is offered.
    var mark: (symbol: String, colour: Color) {
        switch self {
        case .local: ("laptopcomputer", AppColor.clay)
        case .ssh: ("server.rack", AppColor.sage)
        case .address: ("link", AppColor.sky)
        }
    }
}

/// The first page of an install that already has its server: that server, and one click to go on with it. There is no
/// path to another one here (Settings → Servers changes it).
struct SetupSavedServerStep: View {
    let saved: [HerdrServer]
    @Binding var savedHostID: String?
    let advance: () -> Void

    var body: some View {
        VStack(spacing: 22) {
            HeroHeader(title: WizardCopy.welcomeSavedTitle, detail: WizardCopy.welcomeSavedIntro) { SetupAppMark() }
            VStack(alignment: .leading, spacing: 8) {
                Text(WizardCopy.whereTitle).font(.headline).padding(.bottom, 2).accessibilityAddTraits(.isHeader)
                ForEach(saved) { server in
                    OptionCard(symbol: server.kind.mark.symbol, colour: server.kind.mark.colour, title: server.name,
                               detail: server.kind == .ssh ? server.sshHost : server.address, selected: savedHostID == server.id,
                               select: { savedHostID = server.id }, open: { savedHostID = server.id; advance() })
                }
                SetupPrivacyNote()
            }.frame(maxWidth: AppleMetrics.column + 40)
        }
    }
}

/// What the AI's company may receive, wherever the bots run.
private struct SetupPrivacyNote: View {
    var body: some View {
        Text(WizardCopy.privacy).font(.callout).foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true).padding(.top, 6)
    }
}

/// Every way to a server instead of This Mac: over SSH, by an address someone already forwarded, and the ready-made
/// server once it can be had.
private struct SetupServerWays: View {
    let current: HerdrServer.Kind
    let pick: (HerdrServer.Kind) -> Void
    let pickCloud: () -> Void
    @State private var open = false

    var body: some View {
        // Only offered once it can be had: a choice that leads nowhere is not a choice.
        if ManagedHosting.isAvailable { managedCloudCard }
        QuietFold(title: WizardCopy.otherWays, isOpen: Binding(get: { open || current == .address }, set: { open = $0 })) {
            VStack(spacing: 8) {
                way(.ssh, SetupCopy.herdrSSHTitle, WizardCopy.sshDetail)
                way(.address, SetupCopy.herdrAddressTitle, WizardCopy.addressDetail)
                TailscaleNote(text: TailscaleGuide.serverNote, button: TailscaleGuide.downloadTitle, url: TailscaleGuide.download)
            }
        }
    }

    private func way(_ kind: HerdrServer.Kind, _ title: String, _ detail: String) -> some View {
        OptionCard(symbol: kind.mark.symbol, colour: kind.mark.colour, title: title, detail: detail, selected: current == kind,
                   select: { if current != kind { pick(kind) } })
    }

    private var managedCloudCard: some View {
        let pill = ManagedHosting.isAvailable ? ManagedHosting.availableBadge : ManagedHosting.badge
        return Button(action: pickCloud) {
            HStack(alignment: .center, spacing: 12) {
                SymbolTile(symbol: "icloud.fill", colour: AppColor.sky, size: 36)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(ManagedHosting.cloudTitle).font(.headline).foregroundStyle(.primary)
                        Text(pill)
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(ManagedHosting.isAvailable ? AppColor.good : AppColor.secondaryText)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(Capsule().fill(ManagedHosting.isAvailable ? AppColor.good.opacity(0.14) : Color.primary.opacity(0.07)))
                    }
                    Text(ManagedHosting.cloudDetail)
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                        .multilineTextAlignment(.leading)
                }
                Spacer(minLength: 8)
                Image(systemName: "chevron.right").foregroundStyle(.secondary).accessibilityHidden(true)
            }
            .appleCard(padding: 12, selected: false, choice: true)
            .contentShape(RoundedRectangle(cornerRadius: AppleMetrics.corner, style: .continuous))
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .combine).accessibilityAddTraits(.isButton)
    }
}

/// The ready-made server that is not on offer yet: one quiet line with its "Coming soon" badge, clearly not a choice.
/// It becomes an option again behind `ManagedHosting.isAvailable`.
struct ReadyMadeServerNote: View {
    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "shippingbox").font(.system(size: 13)).foregroundStyle(.tertiary).frame(width: 36).accessibilityHidden(true)
            Text(SetupCopy.herdrReadyMadeTitle).font(.callout).foregroundStyle(AppColor.secondaryText)
            Text(ManagedHosting.badge).font(.caption.weight(.medium)).foregroundStyle(AppColor.secondaryText).padding(.horizontal, 7).padding(.vertical, 2).background(Capsule().fill(Color.primary.opacity(0.07)))
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12).frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine).accessibilityLabel("\(SetupCopy.herdrReadyMadeTitle): \(ManagedHosting.badge)").help(ManagedHosting.detail)
    }
}

/// Step 1, Connect: This Mac, or the server the person uses instead. It says what Test found in plain words, and has
/// the fields for that place. This Mac is looked at as soon as the window opens and needs nothing typed, so its fields
/// are folded away; with nothing running here it offers to set this Mac up (`SetupLocalOffer`). A small link leads to
/// a server. The AIs are the next step's (`SetupAIsStep`).
struct SetupHerdrStep: View {
    @Binding var flow: SetupFlow
    let testing: Bool
    var remoteProgress: String?
    let test: () -> Void
    /// Another kind of place is chosen; nil where the server is already set up and nothing else can be.
    var pick: ((HerdrServer.Kind) -> Void)?
    var pickCloud: (() -> Void)?
    var exploreSamples: (() -> Void)?
    @State private var showDetails = false
    @State private var showDone = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var header: String {
        switch flow.herdr.kind { case .local: flow.localSetup == nil ? WizardCopy.localHeader : WizardCopy.localSetupHeader; case .ssh: WizardCopy.sshHeader; case .address: WizardCopy.addressHeader }
    }
    private var intro: String {
        switch flow.herdr.kind { case .local: flow.localSetup == nil ? WizardCopy.localIntro : WizardCopy.localSetupIntro; case .ssh: WizardCopy.sshIntro; case .address: WizardCopy.addressIntro }
    }
    private func fields(_ part: HerdrServerFields.Part) -> some View {
        HerdrServerFields(draft: $flow.herdr, part: part, submit: { if flow.herdr.problem == nil, !testing, !flow.herdrReady { test() } })
            .disabled(flow.localSetup?.isWorking == true)
    }

    /// Test asked for the access key, or refused the one it found: the folded field for it is opened.
    private var asksForKey: Bool {
        guard flow.herdr.kind != .address, let failure = flow.herdrFailure, let server = flow.herdr.server(id: "") else { return false }
        return failure == HerdrSetupProblem.noKey.line(for: server) || failure == HerdrSetupProblem.wrongKey.line(for: server)
    }

    /// Which of the result's looks is showing, so the change from checking to connected is one short move.
    private var resultKind: Int {
        if testing { return 1 }
        if let setup = flow.localSetup { return setup.isWorking ? 5 : 2 }
        if flow.herdrNothingHere != nil { return 2 }
        if flow.herdrFailure != nil { return 3 }
        return flow.herdrReady ? 4 : 0
    }

    /// What Test said comes first, so it is in view whatever the fields below need. What nobody has to type (the
    /// access key that is read without typing, the port, the server's name in the app) is folded away.
    var body: some View {
        VStack(spacing: 22) {
            if isFirstPage {
                // Without the mark while something is agreed to: the switch then is in view at the smallest size too.
                HeroHeader(title: WizardCopy.welcomeTitle, detail: WizardCopy.welcomeIntro) { if flow.localSetup == nil { SetupAppMark() } }
            } else {
                HeroHeader(title: header, detail: intro) { SymbolTile(symbol: flow.herdr.kind.mark.symbol, colour: flow.herdr.kind.mark.colour, size: 60) }
            }
            VStack(alignment: .leading, spacing: 18) {
                result.animation(reduceMotion ? nil : .easeInOut(duration: 0.25), value: resultKind)
                if flow.herdr.kind != .local { fields(.main) }
                if let hint = flow.inlineConnectHint {
                    SetupInlineBanner(symbol: "info.circle.fill", text: hint, tone: .caution)
                }
                QuietFold(title: WizardCopy.details, isOpen: Binding(get: { showDetails || asksForKey }, set: { showDetails = $0 })) { fields(.details) }
                if let pick, let pickCloud, flow.herdr.kind != .local {
                    SetupServerWays(current: flow.herdr.kind, pick: pick, pickCloud: pickCloud)
                }
                if pick != nil { SetupPrivacyNote() }
                if isFirstPage { otherStarts }
            }.frame(maxWidth: AppleMetrics.column)
        }
    }

    /// This Mac of a first run is the first thing a person sees of the app, so it also says what the app is.
    private var isFirstPage: Bool { pick != nil && flow.herdr.kind == .local }

    /// The two quiet ways past setting this Mac up.
    private var otherStarts: some View {
        VStack(spacing: 8) {
            if let pick {
                Button(WizardCopy.useServer) { pick(.ssh) }.accessibilityIdentifier("setup.useServer")
                    .disabled(flow.localSetup?.isWorking == true)
            }
            if let exploreSamples {
                Button(WizardCopy.trySamplesInstead, action: exploreSamples).disabled(flow.localSetup?.isInstalling == true)
            }
        }
        .buttonStyle(.plain).font(.callout).foregroundStyle(.tint).frame(maxWidth: .infinity)
    }

    /// This Mac's port was moved off one that already answered for something else.
    private var portNote: String? {
        guard flow.herdr.kind == .local, let from = flow.localMovedFrom, let to = flow.herdr.server(id: "")?.port, from != to else { return nil }
        return WizardCopy.portMoved(from: from, to: to)
    }

    @ViewBuilder private var result: some View {
        if let setup = flow.localSetup, !testing || setup == .working(.checkingConnection) {
            // This Mac is being set up, or setting it up is offered or has stopped.
            SetupLocalOffer(setup: setup, answers: $flow.localAnswers, portNote: portNote).transition(.opacity)
        } else if let remoteProgress {
            StatusCard(kind: .working, title: WizardCopy.settingUpServer(flow.herdr.sshDestination), detail: remoteProgress)
        } else if testing {
            StatusCard(kind: .working, title: SetupCopy.testing).transition(.opacity)
        } else if let port = flow.herdrNothingHere {
            StatusCard(kind: .warning, title: WizardCopy.nothingHere(port: port), detail: WizardCopy.nothingElse).transition(.opacity)
        } else if let server = flow.sshSetupTarget {
            StatusCard(kind: .info, title: WizardCopy.serverSetupTitle(server.sshHost),
                       detail: WizardCopy.serverSetupDetail(port: server.port))
        } else if let failure = flow.herdrFailure {
            StatusCard(kind: .warning, title: WizardCopy.notConnected, detail: failure) {
                if !showDetails && !asksForKey {
                    Text(WizardCopy.connectDetailsHint).font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
            }.transition(.opacity)
        } else if flow.herdrReady, let server = flow.herdrServer, let offer = flow.herdrOffer {
            StatusCard(kind: .good, title: WizardCopy.connected(server.name),
                       detail: offer.programs.isEmpty ? WizardCopy.noAIsYet : WizardCopy.canRun(offer.names, count: Set(offer.programs.map(\.name)).count)) {
                EmptyView()
            }.transition(.opacity)
            // What setting this Mac up did, in the service's own sentences, for whoever wants to read it.
            if let did = flow.localReport?.did, !did.isEmpty {
                QuietFold(title: WizardCopy.whatWasDone, isOpen: $showDone) {
                    Text(did.joined(separator: "\n")).font(.callout).foregroundStyle(.secondary).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }
}

/// Step 3: the server's main bot, made the way a contact is: a large avatar, its name typed directly under it, and
/// the AI and model it starts on as galleries of the server's own names with the
/// server's default selected. A server that already has bots also offers each of them: its main bot stays unless the
/// person chooses otherwise. A server that was set up before is read first; until then the step waits.
struct SetupMainBotStep: View {
    @EnvironmentObject private var store: AppStore
    @Binding var flow: SetupFlow
    let submit: () -> Void
    @State private var pickingAvatar = false
    @State private var showInstructions = false
    @FocusState private var nameFocused: Bool

    var body: some View {
        VStack(spacing: 20) {
            if let offer = flow.herdrOffer, let server = flow.herdrServer {
                identity(server)
                VStack(alignment: .leading, spacing: 20) {
                    if !flow.herdrBots.isEmpty { who }
                    if flow.keptMainBot == nil || flow.keptMainBot?.needsFirstConnection == true {
                        runsOn(offer)
                        if flow.keptMainBot == nil {
                            QuietFold(title: WizardCopy.instructionsFold, isOpen: Binding(get: { showInstructions || !flow.mainBot.instructions.isEmpty }, set: { showInstructions = $0 })) {
                                TextField(WizardCopy.instructions, text: $flow.mainBot.instructions, prompt: Text(WizardCopy.instructionsPrompt), axis: .vertical)
                                    .textFieldStyle(.plain)
                                    .lineLimit(2...5)
                                    .padding(10)
                                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: AppleMetrics.tileCorner, style: .continuous))
                                    .overlay {
                                        RoundedRectangle(cornerRadius: AppleMetrics.tileCorner, style: .continuous)
                                            .strokeBorder(AppColor.outline, lineWidth: 1)
                                    }
                                    .accessibilityLabel(WizardCopy.instructions)
                            }
                        }
                        SettingSwitch(title: WizardCopy.allowHelpers, detail: WizardCopy.allowHelpersDetail, symbol: "person.2.wave.2.fill", colour: AppColor.sage, isOn: $flow.mainBot.allowHelpers)
                            .appleCard(padding: 12)
                        Text(WizardCopy.runsOn(server.name)).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                }.frame(maxWidth: AppleMetrics.column)
            } else {
                HeroHeader(title: WizardCopy.mainTitle, detail: WizardCopy.mainIntro) { SymbolTile(symbol: "star.fill", colour: AppColor.clay, size: 60) }
                StatusCard(kind: .working, title: WizardCopy.reading(flow.herdr.server(id: "")?.name ?? "")).frame(maxWidth: AppleMetrics.column)
            }
        }
    }

    /// The avatar as it will look (a click opens the app's own picker), the star every main bot carries, and the
    /// name typed directly beneath; for a bot that stays, its own avatar and name.
    @ViewBuilder private func identity(_ server: HerdrServer) -> some View {
        VStack(spacing: 10) {
            HStack(spacing: 5) {
                Image(systemName: "star.fill").font(.system(size: 11, weight: .semibold)).foregroundStyle(.tint).accessibilityHidden(true)
                Text(WizardCopy.mainTitle).font(.subheadline.weight(.semibold)).foregroundStyle(.secondary).accessibilityAddTraits(.isHeader)
            }
            if let kept = flow.keptMainBot {
                if let bot = store.bots.first(where: { $0.id == kept.id }) { BotAvatar(bot: bot, size: 84) } else {
                    let mark = GrokDefaultLook.mark(for: kept.id.uuidString.lowercased())
                    AvatarMarkView(shape: mark.shape, colour: AvatarColour(rawValue: mark.colour) ?? .gray, size: 84, mode: .still, seed: kept.id.uuidString.lowercased())
                }
                Text(kept.name).font(.system(size: 24, weight: .bold))
                Text(WizardCopy.keeps(kept.name, server: server.name, isMain: kept.isMain)).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true).frame(maxWidth: AppleMetrics.column)
            } else {
                avatar
                TextField(WizardCopy.name, text: $flow.mainBot.name, prompt: Text(WizardCopy.name))
                    .textFieldStyle(.plain).font(.system(size: 24, weight: .bold)).multilineTextAlignment(.center)
                    .padding(.vertical, 6).padding(.horizontal, 14).frame(width: 300)
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .editorOutline(focused: nameFocused, corner: 10)
                    .focused($nameFocused).onSubmit(submit).accessibilityLabel(WizardCopy.name)
                    .onAppear { nameFocused = true }
                if let problem = flow.mainBotProblem {
                    Text(problem).font(.callout).foregroundStyle(AppColor.caution).multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true).frame(maxWidth: AppleMetrics.column)
                } else {
                    Text(WizardCopy.mainIntro).foregroundStyle(.secondary).multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true).frame(maxWidth: AppleMetrics.column)
                }
            }
        }.frame(maxWidth: .infinity)
    }

    private var avatar: some View {
        let mark = flow.mainBot.avatar.previewMark(seed: HerdrMainBotDraft.avatarSeed)
        return Button { pickingAvatar = true } label: {
            AvatarMarkView(shape: mark.shape, colour: AvatarColour(rawValue: mark.colour) ?? .gray, size: 84, mode: .still, seed: HerdrMainBotDraft.avatarSeed)
                .frame(width: 96, height: 92)
                .overlay(alignment: .bottomTrailing) {
                    Image(systemName: "pencil.circle.fill").font(.system(size: 22)).symbolRenderingMode(.palette).foregroundStyle(.white, Color.secondary)
                        .background(Circle().fill(AppColor.panel).padding(1)).accessibilityHidden(true)
                }
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain).help(WizardCopy.avatarHelp).accessibilityLabel(WizardCopy.avatarHelp)
        .popover(isPresented: $pickingAvatar, arrowEdge: .trailing) {
            AvatarPickerView(choice: $flow.mainBot.avatar, seed: HerdrMainBotDraft.avatarSeed, hint: WizardCopy.avatarHint).padding(16).frame(width: 440)
        }
    }

    /// A new bot, or one of the bots already on the server: its main bot carries the star.
    private var who: some View {
        let choices = [NamedChoice(id: "", name: WizardCopy.mainNew)] + flow.herdrBots.map { NamedChoice(id: $0.id.uuidString, name: $0.name, note: $0.isMain ? WizardCopy.mainNow : nil) }
        return SettingBlock(title: WizardCopy.mainChoice) {
            TileGallery(items: choices, isSelected: { $0.id == (flow.mainBot.keep?.uuidString ?? "") }, name: \.name, select: { flow.mainBot.keep = UUID(uuidString: $0.id) }) { choice in
                NameTile(name: choice.name, note: choice.note, symbol: choice.id.isEmpty ? "plus" : choice.note == nil ? nil : "star.fill")
            }
        }
    }

    /// The agent program and the model, by the server's names, each as a gallery. A program for which the server
    /// lists no models picks its own; the first model the server lists is the default and is selected.
    @ViewBuilder private func runsOn(_ offer: HerdrOffer) -> some View {
        SettingBlock(title: WizardCopy.program) {
            TileGallery(items: flow.mainPrograms, isSelected: { $0.template == flow.mainBot.template }, name: { offer.label($0) },
                        select: { flow.selectMainProgram($0) }) { NameTile(name: offer.label($0)) }
        }
        HerdrProgramNote(note: offer.program(flow.mainBot.template)?.note)
        if let program = offer.program(flow.mainBot.template), program.takesModel {
            SettingBlock(title: WizardCopy.model) {
                HerdrModelPicker(model: $flow.mainBot.model, program: program.modelAgent ?? program.name, models: program.models)
                    .task(id: program.template) {
                        guard let source = program.deferredModelList, let server = flow.herdrServer,
                              let models = try? await store.herdrClient(for: server, token: flow.herdrKey).models(for: source),
                              !Task.isCancelled, flow.herdrServer == server else { return }
                        flow.loadedModels(models, for: source)
                    }
            }
        } else {
            SettingBlock(title: WizardCopy.model, detail: HerdrAgentReading.programPicks) { EmptyView() }
        }
    }
}

/// Step 4, optional: one bot per other agent program the server offers, each on that program's default model, as
/// large options. None is chosen to begin with, so nothing is added unless the person asks for it.
struct SetupMoreBotsStep: View {
    @Binding var flow: SetupFlow
    var body: some View {
        VStack(spacing: 22) {
            HeroHeader(title: WizardCopy.moreTitle, detail: WizardCopy.moreIntro(server: flow.herdrServer?.name ?? "", main: flow.mainBotName)) {
                SymbolTile(symbol: "person.2.fill", colour: AppColor.sage, size: 60)
            }
            VStack(alignment: .leading, spacing: 8) {
                SetupInlineBanner(symbol: flow.moreChosen.isEmpty ? "checkmark.circle.fill" : "person.2.fill",
                                  text: WizardCopy.moreSummary(main: flow.mainBotName, extraCount: flow.moreChosen.count),
                                  tone: flow.moreChosen.isEmpty ? .neutral : .good)
                    .padding(.bottom, 4)
                ForEach(flow.moreChoices) { program in
                    let chosen = flow.moreBots.contains(program.template)
                    // A program in beta adds the server's sentence on what it cannot do yet.
                    let detail = WizardCopy.moreDetail(program.name, model: HerdrModelChoice.suggested(program: program.modelAgent ?? program.name, offered: program.models).map(HerdrProgram.modelName))
                    OptionCard(symbol: "plus.bubble.fill", colour: AppColor.plum, title: flow.herdrOffer?.label(program) ?? program.name,
                               detail: program.note.map { detail + " " + $0 } ?? detail, selected: chosen, multiple: true,
                               select: { if chosen { flow.moreBots.remove(program.template) } else { flow.moreBots.insert(program.template) } })
                }
            }.frame(maxWidth: AppleMetrics.column)
        }
    }
}

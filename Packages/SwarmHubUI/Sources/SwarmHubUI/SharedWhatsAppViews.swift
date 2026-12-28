import CoreImage
import CoreImage.CIFilterBuiltins
import SwarmHubCore
import SwiftUI

// Shared by SwarmHub for Mac (Integrations hub) and the iPhone app: adding a WhatsApp number, linking it by QR code
// or phone number, and the settings and contacts of a number that belongs to a bot.

// MARK: - Linking

/// Links one number: a QR code to scan, or a code to type on the phone that holds the number.
public struct WhatsAppLinkView: View {
    private let startsOver: Bool
    private let preparingHint: String?
    private let l10n: IntegrationsLocalizer
    private let onLinked: () -> Void

    @State private var model: WhatsAppLinkModel
    @State private var hasStarted = false

    /// `startsOver`: begin a new linking first, for a number the phone unlinked or whose linking stopped.
    public init(
        backend: any WhatsAppIntegrationsBackend,
        accountID: String,
        phoneNumber: String? = nil,
        startsOver: Bool = false,
        preparingHint: String? = nil,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        onLinked: @escaping () -> Void = {}
    ) {
        self.startsOver = startsOver
        self.preparingHint = preparingHint
        self.l10n = l10n
        self.onLinked = onLinked
        _model = State(initialValue: WhatsAppLinkModel(
            backend: backend, accountID: accountID, phoneNumber: phoneNumber
        ))
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            if model.isLinked {
                Label(l10n.tr("This number is linked."), systemImage: "checkmark.circle.fill")
                    .font(.headline)
                    .foregroundStyle(.green)
            } else {
                Picker(l10n.tr("Link with"), selection: $model.method) {
                    ForEach(WhatsAppLinkModel.Method.allCases) { method in
                        Text(l10n.tr(method.titleKey)).tag(method)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .accessibilityIdentifier("whatsapp.link.method")

                switch model.method {
                case .qrCode: qrCode
                case .phoneNumber: phoneNumber
                }
            }
            if let problem = model.problem {
                Label(problem, systemImage: "exclamationmark.triangle")
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task {
            if startsOver, !hasStarted {
                hasStarted = true
                await model.startOver()
            }
            await model.follow()
        }
        .onChange(of: model.isLinked) { _, linked in
            if linked { onLinked() }
        }
    }

    @ViewBuilder private var qrCode: some View {
        note("On the phone with this number, open WhatsApp → Linked devices → Link a device, then scan this code.")
        if model.isStopped {
            note("Linking stopped before the phone was linked.")
            Button(l10n.tr("Start again")) { Task { await model.startOver() } }
                .disabled(model.isWorking)
        } else if let payload = model.qr, let image = Self.qrImage(payload) {
            Image(image, scale: 1, label: Text(l10n.tr("WhatsApp QR code")))
                .interpolation(.none)
                .resizable()
                .scaledToFit()
                .frame(width: 200, height: 200)
                .padding(14)
                .background(.white, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        } else {
            ProgressView(preparingHint ?? l10n.tr("Preparing QR code…"))
                .controlSize(.small)
        }
    }

    @ViewBuilder private var phoneNumber: some View {
        note("Enter the number with its country code. You then type a code on the phone instead of scanning.")
        HStack(spacing: 10) {
            WhatsAppPhoneField(title: l10n.tr("Phone number"), text: $model.phoneNumber)
                .accessibilityIdentifier("whatsapp.link.phone")
            Button(hasCode ? l10n.tr("New code") : l10n.tr("Get code")) {
                Task { await model.requestCode() }
            }
            .disabled(!model.canRequestCode)
            .accessibilityIdentifier("whatsapp.link.getCode")
        }
        if model.isStopped {
            note("Linking stopped before the phone was linked.")
            Button(l10n.tr("Start again")) { Task { await model.startOver() } }
                .disabled(model.isWorking)
        } else {
            switch model.code {
            case .none:
                EmptyView()
            case .requested:
                ProgressView(l10n.tr("Asking WhatsApp for a code…"))
                    .controlSize(.small)
            case .ready(let code):
                Text(code)
                    .font(.system(.largeTitle, design: .monospaced).weight(.semibold))
                    .textSelection(.enabled)
                    .accessibilityLabel(code.map { String($0) }.joined(separator: " "))
                    .accessibilityIdentifier("whatsapp.link.code")
                note("On the phone, open WhatsApp → Linked devices → Link a device → Link with phone number instead, then type this code.")
            case .expired:
                note("This code has expired. Get a new one.")
            }
        }
    }

    private var hasCode: Bool {
        switch model.code {
        case .ready, .expired: true
        case .none, .requested: false
        }
    }

    private func note(_ key: String) -> some View {
        Text(l10n.tr(key))
            .font(.callout)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }

    static func qrImage(_ payload: String) -> CGImage? {
        let text = payload.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return nil }
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(text.utf8)
        filter.correctionLevel = "M"
        guard let code = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: 8, y: 8)) else { return nil }
        return CIContext().createCGImage(code, from: code.extent)
    }
}

private struct WhatsAppPhoneField: View {
    let title: String
    @Binding var text: String

    var body: some View {
        TextField(title, text: $text, prompt: Text(verbatim: "+48 123 456 789"))
            .textFieldStyle(.roundedBorder)
            .autocorrectionDisabled()
            #if os(iOS)
            .keyboardType(.phonePad)
            .textContentType(.telephoneNumber)
            #endif
    }
}

// MARK: - Adding a number

/// Asks whom a new WhatsApp number is for. The host wraps it: a sheet on the Mac, a navigation stack on the iPhone.
public struct WhatsAppAddNumberForm: View {
    private enum Kind: Hashable {
        case bot, personal
    }

    private let bots: [String]
    private let numbers: [WhatsAppAccount]
    private let l10n: IntegrationsLocalizer
    private let onCancel: () -> Void
    private let create: @MainActor (WhatsAppAccountCreateRequest) async throws -> Void

    @State private var kind = Kind.bot
    @State private var owner: String?
    @State private var policy = WhatsAppContactPolicy.approvedOnly
    @State private var wakesBot = true
    @State private var label = ""
    @State private var isSaving = false
    @State private var problem: String?

    /// `bots`: every bot of the workspace. `numbers`: the WhatsApp numbers it has already.
    public init(
        bots: [String],
        numbers: [WhatsAppAccount],
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        onCancel: @escaping () -> Void,
        create: @escaping @MainActor (WhatsAppAccountCreateRequest) async throws -> Void
    ) {
        self.bots = bots
        self.numbers = numbers
        self.l10n = l10n
        self.onCancel = onCancel
        self.create = create
    }

    private var available: [String] {
        WhatsAppNumberOwnership.availableBots(bots, accounts: numbers)
    }

    private var request: WhatsAppAccountCreateRequest? {
        switch kind {
        case .bot:
            guard let owner else { return nil }
            return WhatsAppAccountCreateRequest.bot(
                owner: owner, contactPolicy: policy, inboundWakeEnabled: wakesBot
            )
        case .personal:
            let name = label.trimmingCharacters(in: .whitespacesAndNewlines)
            return WhatsAppAccountCreateRequest.personal(label: name.isEmpty ? "WhatsApp" : name)
        }
    }

    public var body: some View {
        Form {
            Section {
                Picker(l10n.tr("This number is for"), selection: $kind) {
                    Text(l10n.tr("One bot")).tag(Kind.bot)
                    Text(l10n.tr("Me or my team")).tag(Kind.personal)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .accessibilityIdentifier("whatsapp.add.kind")
            } header: {
                Text(l10n.tr("This number is for"))
            } footer: {
                footnote(kind == .bot
                    ? l10n.tr("The bot gets its own WhatsApp number. People write to it, and it answers as itself.")
                    : l10n.tr("Your personal or shared WhatsApp. You choose which bots may read it or write from it."))
            }

            switch kind {
            case .bot: botSections
            case .personal:
                Section {
                    TextField(l10n.tr("Name (optional)"), text: $label)
                }
            }

            Section {
                WhatsAppCoverageNote(l10n: l10n)
                if let problem {
                    Label(problem, systemImage: "exclamationmark.triangle")
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .formStyle(.grouped)
        .disabled(isSaving)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(l10n.tr("Cancel"), action: onCancel)
                    .disabled(isSaving)
            }
            ToolbarItem(placement: .confirmationAction) {
                Button(l10n.tr("Continue"), action: submit)
                    .disabled(isSaving || request == nil)
                    .accessibilityIdentifier("whatsapp.add.continue")
            }
        }
    }

    @ViewBuilder private var botSections: some View {
        let taken = WhatsAppNumberOwnership.botsWithNumber(in: numbers)
        Section {
            if available.isEmpty {
                Text(l10n.tr("Every bot here already has a WhatsApp number."))
                    .foregroundStyle(.secondary)
            } else {
                Picker(l10n.tr("Bot"), selection: $owner) {
                    Text(l10n.tr("Choose a bot")).tag(String?.none)
                    ForEach(available, id: \.self) { bot in
                        Text(bot).tag(Optional(bot))
                    }
                }
                .accessibilityIdentifier("whatsapp.add.bot")
            }
        } footer: {
            VStack(alignment: .leading, spacing: 4) {
                footnote(l10n.tr("A bot can have one WhatsApp number."))
                if !taken.isEmpty {
                    footnote(l10n.trString("Already have one: %@", taken.joined(separator: ", ")))
                }
            }
        }
        Section {
            Picker(l10n.tr("Who may write to the bot"), selection: $policy) {
                ForEach(WhatsAppContactPolicy.allCases) { policy in
                    Text(l10n.tr(policy.titleKey)).tag(policy)
                }
            }
            Toggle(l10n.tr("New messages wake the bot"), isOn: $wakesBot)
        } footer: {
            footnote(l10n.tr(policy.detailKey))
        }
    }

    private func footnote(_ text: String) -> some View {
        Text(text)
            .font(.footnote)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func submit() {
        guard !isSaving, let request else { return }
        isSaving = true
        problem = nil
        Task {
            defer { isSaving = false }
            do { try await create(request) }
            catch { problem = IntegrationsViewModel.whatsAppError(error) }
        }
    }
}

/// What WhatsApp in SwarmHub covers today.
public struct WhatsAppCoverageNote: View {
    private let l10n: IntegrationsLocalizer

    public init(l10n: IntegrationsLocalizer = IntegrationsLocalizer()) {
        self.l10n = l10n
    }

    public var body: some View {
        Label(l10n.tr("Works with text messages, files and media. Voice calls are not included yet."), systemImage: "info.circle")
            .font(.callout)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }
}

// MARK: - Settings of a bot's number

/// Owner, contact policy and waking of a number that belongs to a bot.
public struct WhatsAppNumberSettings: View {
    private let account: WhatsAppAccount
    private let bots: [String]
    private let numbers: [WhatsAppAccount]
    private let l10n: IntegrationsLocalizer
    private let save: (WhatsAppAccountUpdate) -> Void

    public init(
        account: WhatsAppAccount,
        bots: [String],
        numbers: [WhatsAppAccount],
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        save: @escaping (WhatsAppAccountUpdate) -> Void
    ) {
        self.account = account
        self.bots = bots
        self.numbers = numbers
        self.l10n = l10n
        self.save = save
    }

    private var owners: [String] {
        var names = WhatsAppNumberOwnership.availableBots(bots, accounts: numbers, keeping: account.id)
        if let owner = account.ownerBotName, !names.contains(owner) { names.insert(owner, at: 0) }
        return names
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker(l10n.tr("Bot"), selection: Binding(
                get: { account.ownerBotName },
                set: { next in
                    if let next, next != account.ownerBotName { save(WhatsAppAccountUpdate(ownerBotID: next)) }
                }
            )) {
                if account.ownerBotName == nil {
                    Text(l10n.tr("Choose a bot")).tag(String?.none)
                }
                ForEach(owners, id: \.self) { bot in
                    Text(bot).tag(Optional(bot))
                }
            }
            .accessibilityIdentifier("whatsapp.settings.owner")

            Picker(l10n.tr("Who may write to the bot"), selection: Binding(
                get: { account.contactPolicy },
                set: { next in
                    if next != account.contactPolicy { save(WhatsAppAccountUpdate(contactPolicy: next)) }
                }
            )) {
                ForEach(WhatsAppContactPolicy.allCases) { policy in
                    Text(l10n.tr(policy.titleKey)).tag(policy)
                }
            }
            .accessibilityIdentifier("whatsapp.settings.policy")
            Text(l10n.tr(account.contactPolicy.detailKey))
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            Toggle(l10n.tr("New messages wake the bot"), isOn: Binding(
                get: { account.inboundWakeEnabled },
                set: { save(WhatsAppAccountUpdate(inboundWakeEnabled: $0)) }
            ))
            .accessibilityIdentifier("whatsapp.settings.wake")

            WhatsAppCoverageNote(l10n: l10n)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// MARK: - Contacts of a bot's number

public struct WhatsAppContactsView: View {
    private let requests: Int
    private let l10n: IntegrationsLocalizer
    private let onChanged: () -> Void

    @State private var model: WhatsAppContactsModel
    @State private var phone = ""
    @State private var name = ""

    /// `requests`: how many people wait according to the account list. A new count loads the contacts again.
    public init(
        backend: any WhatsAppIntegrationsBackend,
        accountID: String,
        requests: Int,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        onChanged: @escaping () -> Void = {}
    ) {
        self.requests = requests
        self.l10n = l10n
        self.onChanged = onChanged
        _model = State(initialValue: WhatsAppContactsModel(backend: backend, accountID: accountID))
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            if !model.isLoaded, model.problem == nil {
                ProgressView(l10n.tr("Loading contacts…"))
                    .controlSize(.small)
            }
            if let problem = model.problem {
                Label(problem, systemImage: "exclamationmark.triangle")
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                if !model.isLoaded {
                    Button(l10n.tr("Try again")) { Task { await model.load() } }
                }
            }
            if model.isLoaded {
                group("Waiting for approval", model.contacts(.request))
                group("Approved contacts", model.contacts(.approved), empty: "No approved contacts yet.")
                addContact
                group("Blocked contacts", model.contacts(.blocked))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .disabled(model.isWorking)
        .task(id: requests) { await model.load() }
    }

    @ViewBuilder private func group(_ titleKey: String, _ contacts: [WhatsAppContact], empty: String? = nil) -> some View {
        if !contacts.isEmpty || empty != nil {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Text(l10n.tr(titleKey)).font(.subheadline.weight(.semibold))
                    if !contacts.isEmpty {
                        Text(verbatim: "\(contacts.count)")
                            .font(.caption.weight(.semibold).monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                if contacts.isEmpty, let empty {
                    Text(l10n.tr(empty)).font(.callout).foregroundStyle(.secondary)
                }
                ForEach(contacts) { contact in row(contact) }
            }
        }
    }

    private func row(_ contact: WhatsAppContact) -> some View {
        HStack(alignment: .center, spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                // The name is what the sender calls themselves, so the number always stands beside it.
                if !contact.label.isEmpty {
                    Text(contact.label).font(.body.weight(.medium)).lineLimit(1)
                }
                Text(contact.displayPhone ?? l10n.tr("Phone number hidden by WhatsApp"))
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                if contact.status == .approved, !contact.mayWake {
                    Text(l10n.tr("Messages don’t wake the bot")).font(.caption).foregroundStyle(.orange)
                }
                if contact.status == .approved, !contact.maySend {
                    Text(l10n.tr("The bot can’t write to this contact")).font(.caption).foregroundStyle(.orange)
                }
            }
            Spacer(minLength: 8)
            switch contact.status {
            case .request:
                Button(l10n.tr("Approve")) { change { await model.setStatus(contact, .approved) } }
                    .accessibilityLabel(l10n.trString("Approve %@", spokenName(contact)))
                Button(l10n.tr("Block"), role: .destructive) { change { await model.setStatus(contact, .blocked) } }
                    .accessibilityLabel(l10n.trString("Block %@", spokenName(contact)))
            case .approved:
                Menu {
                    Toggle(l10n.tr("Messages wake the bot"), isOn: Binding(
                        get: { contact.mayWake },
                        set: { next in change { await model.update(contact, WhatsAppContactChange(mayWake: next)) } }
                    ))
                    Toggle(l10n.tr("The bot may write to this contact"), isOn: Binding(
                        get: { contact.maySend },
                        set: { next in change { await model.update(contact, WhatsAppContactChange(maySend: next)) } }
                    ))
                    Divider()
                    Button(l10n.tr("Block"), role: .destructive) { change { await model.setStatus(contact, .blocked) } }
                    Button(l10n.tr("Remove"), role: .destructive) { change { await model.remove(contact) } }
                } label: {
                    Image(systemName: "ellipsis.circle")
                }
                .fixedSize()
                .accessibilityLabel(l10n.trString("Options for %@", spokenName(contact)))
            case .blocked:
                Button(l10n.tr("Approve")) { change { await model.setStatus(contact, .approved) } }
                    .accessibilityLabel(l10n.trString("Approve %@", spokenName(contact)))
                Button(l10n.tr("Remove")) { change { await model.remove(contact) } }
                    .accessibilityLabel(l10n.trString("Remove %@", spokenName(contact)))
            }
        }
        .controlSize(.small)
        .padding(10)
        .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }

    private var addContact: some View {
        VStack(alignment: .leading, spacing: 8) {
            WhatsAppPhoneField(title: l10n.tr("Phone number"), text: $phone)
                .accessibilityIdentifier("whatsapp.contacts.phone")
            HStack(spacing: 10) {
                TextField(l10n.tr("Name (optional)"), text: $name)
                    .textFieldStyle(.roundedBorder)
                Button(l10n.tr("Add contact")) {
                    change {
                        let added = await model.add(phone: phone, label: name)
                        if added {
                            phone = ""
                            name = ""
                        }
                        return added
                    }
                }
                .disabled(WhatsAppPhoneNumber.digits(phone) == nil)
                .accessibilityIdentifier("whatsapp.contacts.add")
            }
        }
    }

    private func spokenName(_ contact: WhatsAppContact) -> String {
        contact.label.isEmpty ? (contact.displayPhone ?? l10n.tr("Phone number hidden by WhatsApp")) : contact.label
    }

    private func change(_ action: @escaping @MainActor () async -> Bool) {
        Task {
            if await action() { onChanged() }
        }
    }
}

// MARK: - iPhone sheet

/// Adds a WhatsApp number on the iPhone and links it, or links one again.
public struct WhatsAppSetupSheet: View {
    private let viewModel: IntegrationsViewModel
    private let relinking: MobileIntegrationAccount?
    private let l10n: IntegrationsLocalizer

    @Environment(\.dismiss) private var dismiss
    @State private var createdID: String?
    @State private var isLinked = false

    /// `relinking`: the account to link again; nil adds a new one.
    public init(
        viewModel: IntegrationsViewModel,
        relinking: MobileIntegrationAccount? = nil,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer()
    ) {
        self.viewModel = viewModel
        self.relinking = relinking
        self.l10n = l10n
    }

    public var body: some View {
        NavigationStack {
            Group {
                if let backend = viewModel.whatsAppBackend {
                    if let accountID = relinking?.id ?? createdID {
                        link(backend, accountID)
                    } else {
                        add(backend)
                    }
                } else {
                    ContentUnavailableView(l10n.tr("Account unavailable"), systemImage: "link.badge.plus")
                }
            }
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
        }
        .interactiveDismissDisabled(createdID != nil && !isLinked)
    }

    private func add(_ backend: any WhatsAppIntegrationsBackend) -> some View {
        WhatsAppAddNumberForm(
            bots: viewModel.listings[.whatsapp]?.bots ?? [],
            numbers: viewModel.accounts(for: .whatsapp).compactMap(\.whatsApp),
            l10n: l10n,
            onCancel: { dismiss() },
            create: { request in
                let account = try await backend.createWhatsAppAccount(request)
                createdID = account.id
                await viewModel.refresh(provider: .whatsapp)
            }
        )
        .navigationTitle(l10n.tr("Add WhatsApp number"))
    }

    private func link(_ backend: any WhatsAppIntegrationsBackend, _ accountID: String) -> some View {
        ScrollView {
            WhatsAppLinkView(
                backend: backend,
                accountID: accountID,
                phoneNumber: relinking?.whatsApp?.phoneNumber,
                startsOver: relinking != nil && relinking?.whatsApp?.status != "pairing",
                l10n: l10n,
                onLinked: {
                    isLinked = true
                    Task { await viewModel.refresh(provider: .whatsapp) }
                }
            )
            .buttonStyle(.bordered)
            .padding(16)
        }
        .navigationTitle(l10n.tr("Link WhatsApp"))
        .toolbar {
            if isLinked {
                ToolbarItem(placement: .confirmationAction) {
                    Button(l10n.tr("Done")) { dismiss() }
                }
            } else {
                ToolbarItem(placement: .cancellationAction) {
                    Button(l10n.tr("Cancel")) { cancel(backend) }
                }
            }
        }
    }

    /// Leaves nothing behind of a number that was only just added. One that was linked before stays.
    private func cancel(_ backend: any WhatsAppIntegrationsBackend) {
        let abandoned = createdID
        dismiss()
        Task {
            if let abandoned { try? await backend.cancelWhatsAppPairing(id: abandoned) }
            await viewModel.refresh(provider: .whatsapp)
        }
    }
}

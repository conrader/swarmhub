import AppKit
import SwiftUI

@MainActor
struct HerdrVaultPrompts: ViewModifier {
    @EnvironmentObject private var store: AppStore
    @State private var window = WindowReference()
    @State private var pending: [String: [Prompt]] = [:]
    @State private var resolved: [String: Set<String>] = [:]
    @State private var active: Prompt?
    @State private var presentedID: String?
    let anotherSheet: Bool

    init(anotherSheet: Bool) { self.anotherSheet = anotherSheet }

    private struct Prompt: Identifiable, Sendable {
        let server: HerdrServer
        let request: HerdrVault.Request
        var id: String { server.id + "/" + request.id }
    }

    private final class WindowReference {
        weak var value: NSWindow?
    }

    func body(content: Content) -> some View {
        content
            .background(VaultWindowReader { window.value = $0 })
            .task {
                while !Task.isCancelled {
                    await refresh()
                    try? await Task.sleep(for: .seconds(5))
                }
            }
            .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEndSheetNotification)) { notification in
                guard notification.object as? NSWindow === window.value else { return }
                // A second SwiftUI sheet can claim the window before our sheet appears.
                // Keep the request queued so the next refresh can present it.
                if let active, presentedID != active.id {
                    self.active = nil
                } else {
                    presentPending()
                }
            }
            .onChange(of: anotherSheet) { _, _ in presentPending() }
            .sheet(item: $active, onDismiss: {
                presentedID = nil
                presentPending()
            }) { prompt in
                HerdrVaultRequestSheet(server: prompt.server, request: prompt.request) {
                    resolved[prompt.server.id, default: []].insert(prompt.id)
                    pending[prompt.server.id]?.removeAll { $0.id == prompt.id }
                    if active?.id == prompt.id { active = nil }
                }
                .onAppear { presentedID = prompt.id }
            }
    }

    private func presentPending() {
        guard !anotherSheet, active == nil, let window = window.value, window.isMainWindow,
              window.attachedSheet == nil else { return }
        active = store.herdrServers.compactMap { server in
            pending[server.id]?.first { $0.server == server }
        }.first
    }

    private func refresh() async {
        guard !store.isSetupPreview, store.herdrConfigured else { return }
        guard window.value?.isMainWindow == true || active != nil else {
            pending = [:]
            return
        }
        let servers = store.herdrServers
        await withTaskGroup(of: (HerdrServer, [HerdrVault.Request])?.self) { group in
            for server in servers {
                guard let client = try? store.herdrClient(for: server) else { continue }
                group.addTask {
                    guard let requests = try? await client.vaultRequests() else { return nil }
                    return (server, requests)
                }
            }
            for await result in group {
                guard let (server, requests) = result, !Task.isCancelled,
                      store.herdrServer(id: server.id) == server else { continue }
                store.notifyVaultRequestsIfNew(requests, serverID: server.id)
                let prompts = requests.map { Prompt(server: server, request: $0) }
                let seen = Set(prompts.map(\.id))
                resolved[server.id]?.formIntersection(seen)
                pending[server.id] = prompts.filter { resolved[server.id]?.contains($0.id) != true }
                if let active, active.server.id == server.id, !prompts.contains(where: { $0.id == active.id }) {
                    self.active = nil
                }
            }
        }
        if let active, store.herdrServer(id: active.server.id) != active.server { self.active = nil }
        presentPending()
    }
}

@MainActor
private struct VaultWindowReader: NSViewRepresentable {
    let changed: @MainActor (NSWindow?) -> Void

    func makeNSView(context: Context) -> Reader {
        let view = Reader()
        view.changed = changed
        return view
    }

    func updateNSView(_ view: Reader, context: Context) { view.changed = changed }

    final class Reader: NSView {
        var changed: (@MainActor (NSWindow?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            changed?(window)
        }
    }
}

@MainActor
struct HerdrVaultRequestSheet: View {
    @EnvironmentObject private var store: AppStore
    @FocusState private var focused: Bool
    @State private var value = ""
    @State private var saving = false
    @State private var access = HerdrVault.Access.once
    @State private var error: String?
    let server: HerdrServer
    let request: HerdrVault.Request
    let done: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Vault request").font(.title2)
            Text(verbatim: "\(request.bot) requests access on \(server.name).")
            Text(verbatim: request.label).font(.headline)
            Text(verbatim: request.name).font(.system(.body, design: .monospaced))
            Text(verbatim: request.description).foregroundStyle(.secondary)
            if request.needsValue {
                SecureField("Secret value", text: $value)
                    .focused($focused)
                    .disabled(saving)
            }
            Picker("Access", selection: $access) {
                ForEach(request.accessOptions, id: \.self) { option in
                    Text(verbatim: option.rawValue).tag(option)
                }
            }
            .pickerStyle(.radioGroup)
            .disabled(saving)
            if request.canAllowPermanently == true {
                Text("Approving or denying sends the bot a notice with the secret name and your decision.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            if access == .permanent {
                Text("Applies to future sessions. Revoke anytime in Settings → Vault.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            if let error { Text(error).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button("Deny") { decide(.cancel) }.keyboardShortcut(.cancelAction)
                Button(approvalLabel) {
                    let secret = request.needsValue ? value : nil
                    switch access {
                    case .once: decide(.save(secret))
                    case .repeated: decide(.allowRepeated(secret))
                    case .permanent: decide(.allowPermanently(secret))
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(request.needsValue && value.isEmpty)
            }
            .disabled(saving)
        }
        .padding(24)
        .frame(width: 440)
        .fixedSize(horizontal: false, vertical: true)
        .interactiveDismissDisabled()
        .onAppear { focused = request.needsValue }
        .onDisappear { value = "" }
    }

    private var approvalLabel: String {
        switch access {
        case .once: request.needsValue ? "Save and allow once" : "Allow once"
        case .repeated: request.needsValue ? "Save and allow repeated use" : "Allow repeated use"
        case .permanent: request.needsValue ? "Save and allow permanently" : "Allow permanently"
        }
    }

    private func decide(_ decision: HerdrVault.Decision) {
        guard !saving else { return }
        value = ""
        saving = true
        error = nil
        Task {
            defer { saving = false }
            do {
                guard store.herdrServer(id: server.id) == server else { done(); return }
                let client = try store.herdrClient(for: server)
                try await client.vaultDecide(request, decision)
                done()
            } catch let failure as HerdrClient.Failure {
                error = failure.localizedDescription
                focused = request.needsValue
            } catch {
                self.error = "Could not reach the workspace Vault."
                focused = request.needsValue
            }
        }
    }
}

@MainActor
struct HerdrVaultGrantRow: View {
    let grant: HerdrVault.Grant
    let revoke: () -> Void

    var body: some View {
        HStack {
            Text(verbatim: grant.bot)
            Text(verbatim: grant.name).monospaced()
            Spacer()
            Button("Revoke", role: .destructive, action: revoke)
        }
    }
}

@MainActor
struct HerdrVaultSettings: View {
    @EnvironmentObject private var store: AppStore
    @State private var listing: HerdrVault.Listing?
    @State private var error: String?
    @State private var edit: Edit?
    @State private var revoking = false
    @State private var grantQuery = ""
    @State private var bulkRevokeTarget: BulkRevokeTarget?

    private struct BulkRevokeTarget: Identifiable {
        let id = UUID()
        let title: String
        let grants: [HerdrVault.Grant]
    }

    private enum Edit: Identifiable {
        case add, rename(HerdrVault.Entry), remove(HerdrVault.Entry)

        var id: String {
            switch self {
            case .add: "add"
            case .rename(let entry): "rename/" + entry.id
            case .remove(let entry): "remove/" + entry.id
            }
        }
    }

    /// One server: THE server's Vault.
    private var server: HerdrServer? { store.theHerdrServer }

    var body: some View {
        Form {
            Section("Saved secrets") {
                if let listing {
                    if !listing.configured {
                        Text("Configure a Vault key on this workspace host.").foregroundStyle(.secondary)
                    } else {
                        if listing.entries.isEmpty { Text("No secrets saved.").foregroundStyle(.secondary) }
                        ForEach(listing.entries) { entry in
                            HStack {
                                Text(verbatim: entry.name)
                                Spacer()
                                Button("Rename") { edit = .rename(entry) }
                                Button("Delete", role: .destructive) { edit = .remove(entry) }
                            }
                        }
                        Button("Add secret") { edit = .add }
                    }
                } else if error == nil {
                    ProgressView()
                }
                if let error { Text(error).foregroundStyle(.secondary) }
                Button("Refresh") {
                    if let server { Task { await refresh(server) } }
                }
            }
            if let grants = listing?.grants, let server {
                let trimmedQuery = grantQuery.trimmingCharacters(in: .whitespacesAndNewlines)
                let visibleGrants = trimmedQuery.isEmpty ? grants : grants.filter {
                    $0.bot.localizedCaseInsensitiveContains(trimmedQuery)
                        || $0.name.localizedCaseInsensitiveContains(trimmedQuery)
                }
                let secretsWithMultiple = Dictionary(grouping: visibleGrants, by: \.name)
                    .filter { $0.value.count > 1 }
                    .sorted { $0.key.localizedCaseInsensitiveCompare($1.key) == .orderedAscending }
                Section {
                    if grants.count > 8 || !trimmedQuery.isEmpty {
                        HStack(spacing: 6) {
                            Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
                            TextField("Filter \(grants.count) grants by bot or secret", text: $grantQuery)
                                .textFieldStyle(.plain)
                            if !trimmedQuery.isEmpty {
                                Button { grantQuery = "" } label: {
                                    Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel("Clear grant filter")
                            }
                        }
                    }
                    if grants.isEmpty { Text("No permanent access granted.").foregroundStyle(.secondary) }
                    else if visibleGrants.isEmpty { Text("No grants match “\(trimmedQuery)”.").foregroundStyle(.secondary) }
                    ForEach(visibleGrants) { grant in
                        HerdrVaultGrantRow(grant: grant) {
                            revoking = true
                            Task {
                                defer { revoking = false }
                                do {
                                    try await mutate(server) { try await $0.vaultRevoke(grant) }
                                } catch {
                                    if self.server == server { self.error = error.localizedDescription }
                                }
                            }
                        }
                        .disabled(revoking)
                    }
                } header: {
                    HStack(spacing: 8) {
                        Text("Permanent access")
                        if !grants.isEmpty {
                            Text(trimmedQuery.isEmpty ? "(\(grants.count))" : "(\(visibleGrants.count) of \(grants.count))")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        if revoking { ProgressView().controlSize(.mini) }
                        Spacer()
                        if visibleGrants.count > 1 {
                            Menu {
                                Button(
                                    trimmedQuery.isEmpty
                                        ? "Revoke all (\(visibleGrants.count))…"
                                        : "Revoke matching (\(visibleGrants.count))…",
                                    role: .destructive
                                ) {
                                    bulkRevokeTarget = BulkRevokeTarget(
                                        title: trimmedQuery.isEmpty
                                            ? "Revoke all \(visibleGrants.count) permanent grants?"
                                            : "Revoke \(visibleGrants.count) matching grants?",
                                        grants: visibleGrants
                                    )
                                }
                                if !secretsWithMultiple.isEmpty {
                                    Divider()
                                    ForEach(secretsWithMultiple, id: \.key) { secretName, matching in
                                        Button("Revoke all for \(secretName) (\(matching.count))…", role: .destructive) {
                                            bulkRevokeTarget = BulkRevokeTarget(
                                                title: "Revoke \(matching.count) grants for “\(secretName)”?",
                                                grants: matching
                                            )
                                        }
                                    }
                                }
                            } label: {
                                Text(trimmedQuery.isEmpty ? "Revoke all" : "Revoke matching")
                            }
                            .controlSize(.small)
                            .fixedSize()
                            .disabled(revoking)
                        }
                    }
                }
            }
        }
        .formStyle(.grouped)
        .task(id: server) {
            listing = nil
            error = nil
            grantQuery = ""
            bulkRevokeTarget = nil
            if let server { await refresh(server) }
        }
        .sheet(item: $edit) { edit in
            if let server {
                switch edit {
                case .add:
                    HerdrVaultEntrySheet(title: "Add secret", action: "Save", name: "", enterValue: true) { name, value in
                        try await mutate(server) { try await $0.vaultAdd(name: name, value: value) }
                    }
                case .rename(let entry):
                    HerdrVaultEntrySheet(title: "Rename secret", action: "Rename", name: entry.name) { name, _ in
                        try await mutate(server) { try await $0.vaultRename(entry, name: name) }
                    }
                case .remove(let entry):
                    HerdrVaultEntrySheet(title: "Delete secret", action: "Delete", name: entry.name, deleting: true) { _, _ in
                        try await mutate(server) { try await $0.vaultRemove(entry) }
                    }
                }
            }
        }
        .confirmationDialog(
            bulkRevokeTarget?.title ?? "Revoke permanent grants?",
            isPresented: Binding(get: { bulkRevokeTarget != nil }, set: { if !$0 { bulkRevokeTarget = nil } }),
            titleVisibility: .visible,
            presenting: bulkRevokeTarget
        ) { target in
            Button("Revoke \(target.grants.count) grants", role: .destructive) {
                guard let server else { return }
                revoking = true
                Task {
                    defer { revoking = false }
                    do {
                        guard self.server == server else { return }
                        let client = try store.herdrClient(for: server)
                        let result = try await client.vaultRevokeBulk(target.grants)
                        await refresh(server)
                        if let summary = result.summaryMessage, self.server == server {
                            self.error = summary
                        }
                    } catch {
                        await refresh(server)
                        if self.server == server { self.error = error.localizedDescription }
                    }
                }
            }
        } message: { target in
            Text("Bots will need your approval again before using these secrets (\(target.grants.count) permanent grants).")
        }
    }

    private func refresh(_ workspace: HerdrServer) async {
        do {
            let client = try store.herdrClient(for: workspace)
            let result = try await client.vaultListing()
            guard !Task.isCancelled, server == workspace else { return }
            listing = result
            error = nil
        } catch {
            guard !Task.isCancelled, server == workspace else { return }
            listing = nil
            self.error = error.localizedDescription
        }
    }

    private func mutate(_ workspace: HerdrServer, action: (HerdrClient) async throws -> Void) async throws {
        guard server == workspace else { throw HerdrClient.Failure.invalidURL }
        try await action(store.herdrClient(for: workspace))
        await refresh(workspace)
    }
}

@MainActor
private struct HerdrVaultEntrySheet: View {
    @Environment(\.dismiss) private var dismiss
    @State var name: String
    @State private var value = ""
    @State private var busy = false
    @State private var error: String?
    let title: String
    let action: String
    let enterValue: Bool
    let deleting: Bool
    let commit: (String, String) async throws -> Void

    init(title: String, action: String, name: String, enterValue: Bool = false, deleting: Bool = false,
         commit: @escaping (String, String) async throws -> Void) {
        self.title = title
        self.action = action
        self._name = State(initialValue: name)
        self.enterValue = enterValue
        self.deleting = deleting
        self.commit = commit
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(title).font(.title2)
            if deleting {
                Text(verbatim: name)
                Text("This removes the secret and revokes any unused approvals for it.")
            } else {
                TextField("Name", text: $name).disabled(busy)
                if enterValue { SecureField("Secret value", text: $value).disabled(busy) }
            }
            if let error { Text(error).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                if deleting {
                    Button(action, role: .destructive) { save() }
                } else {
                    Button(action) { save() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(name.trimmingCharacters(in: .whitespaces).isEmpty || (enterValue && value.isEmpty))
                }
            }
            .disabled(busy)
        }
        .padding(24)
        .frame(width: 400)
        .interactiveDismissDisabled(busy)
        .onDisappear { value = "" }
    }

    private func save() {
        guard !busy else { return }
        let submittedName = name
        let submittedValue = value
        value = ""
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                try await commit(submittedName, submittedValue)
                dismiss()
            } catch let failure as HerdrClient.Failure {
                error = failure.localizedDescription
            } catch {
                self.error = "Could not reach the workspace Vault."
            }
        }
    }
}

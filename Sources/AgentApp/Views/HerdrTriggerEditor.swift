import SwiftUI

/// What the new-trigger form holds, and how it becomes a bridge request. Kept apart from the view
/// so tests can send the exact request the form would.
struct TriggerDraft {
    struct Secret: Sendable {
        let entry: String
        let value: String
    }

    enum Source: String, CaseIterable, Identifiable {
        case page = "page_watch", email, webhook, github
        var id: Self { self }
        var label: String {
            switch self {
            case .page: "Web page or API"
            case .email: "Email"
            case .webhook: "Webhook (Linear, PagerDuty, Sentry, Teams, GitHub…)"
            case .github: "GitHub checks"
            }
        }
    }

    enum PageMode: String, CaseIterable, Identifiable {
        case change = "page_change", text = "text_appears", value = "json_value", items = "new_items", feed
        var id: Self { self }
        var label: String {
            switch self {
            case .change: "The page changes"
            case .text: "Some text appears"
            case .value: "A JSON value changes"
            case .items: "New items in a JSON list"
            case .feed: "New RSS or Atom entries"
            }
        }
    }

    enum GitHubWatch: String, CaseIterable, Identifiable {
        case failure = "ci_failure", success = "ci_success", review = "pr_review_comments",
             conflict = "merge_conflict", labeled = "labeled_issues"
        var id: Self { self }
        var label: String {
            switch self {
            case .failure: "CI fails"
            case .success: "CI passes"
            case .review: "A PR gets review changes"
            case .conflict: "A PR has a merge conflict"
            case .labeled: "An issue gets a label"
            }
        }
    }

    struct Filter: Identifiable {
        let id = UUID()
        var field = ""
        var equals = ""
    }

    static let scopes: [(String, String)] = [
        ("investigate_only", "Investigate and report"),
        ("draft_pr_or_brief", "Draft a fix or a brief"),
        ("auto_remediate_with_review", "Fix it, with review"),
    ]

    var name = ""
    var source = Source.page
    var scope = "investigate_only"
    var onlyIf = ""
    var minutes = ""
    // Page
    var pageMode = PageMode.change
    var url = ""
    var text = ""
    var field = ""
    var itemsPath = ""
    var idField = "id"
    var needsToken = false
    var tokenPrefix = ""
    var token = ""
    // Email
    var host = "imap.gmail.com"
    var port = "993"
    var username = ""
    var password = ""
    var mailbox = "INBOX"
    var senders = ""
    var subject = ""
    var requireAuthenticated = true
    // Webhook
    var signingSecret = ""
    var filters: [Filter] = []
    // GitHub
    var repo = ""
    var githubWatch = GitHubWatch.failure
    var pullRequest = ""
    var branch = "main"
    var label = ""

    var outsideContent: Bool { source == .page || source == .email }

    private func trimmed(_ value: String) -> String { value.trimmingCharacters(in: .whitespacesAndNewlines) }

    /// The allowed-URLs prefix for a page token: what the person typed, or the page's own URL.
    private var allowedPrefix: String { trimmed(tokenPrefix).isEmpty ? trimmed(url) : trimmed(tokenPrefix) }

    /// Why the form cannot be sent yet, in a sentence; nil when it can. The bridge checks again.
    var problem: String? {
        if trimmed(name).isEmpty { return "Give the trigger a name." }
        if outsideContent && scope == "auto_remediate_with_review" {
            return "Pages and mail are written by other people, so choose investigate or draft."
        }
        if !trimmed(minutes).isEmpty, Int(trimmed(minutes)).map({ $0 < 1 || $0 > 1440 }) ?? true {
            return "Check every 1 to 1,440 minutes."
        }
        switch source {
        case .page:
            guard let page = URL(string: trimmed(url)), ["http", "https"].contains(page.scheme ?? ""), page.host() != nil else {
                return "Enter the page’s full address, starting with https://."
            }
            switch pageMode {
            case .text where trimmed(text).isEmpty: return "Enter the text to look for."
            case .value where trimmed(field).isEmpty: return "Enter the JSON field to follow."
            case .items where trimmed(idField).isEmpty: return "Enter the field that identifies each item."
            default: break
            }
            if needsToken {
                if page.scheme != "https" { return "A token is only sent over https://." }
                if trimmed(token).isEmpty { return "Enter the token." }
                guard let allowed = URL(string: allowedPrefix), allowed.scheme == "https",
                      allowed.host()?.lowercased() == page.host()?.lowercased(), allowed.port == page.port,
                      allowed.query() == nil, allowed.fragment() == nil else {
                    return "The allowed URLs must be on \(page.host() ?? "the page’s host"), over https://, without ? or #."
                }
                let base = allowed.path().hasSuffix("/") ? String(allowed.path().dropLast()) : allowed.path()
                if !(base.isEmpty || page.path() == base || page.path().hasPrefix(base + "/")) {
                    return "The page’s URL must be under the allowed URLs."
                }
            }
        case .email:
            if trimmed(host).isEmpty || trimmed(username).isEmpty || password.isEmpty { return "Enter the server, address and app password." }
            if Int(trimmed(port)) == nil { return "Enter the server’s port (993 for most)." }
        case .webhook:
            if !signingSecret.isEmpty && signingSecret.count < 12 { return "A signing secret has at least 12 characters." }
            if filters.contains(where: { trimmed($0.field).isEmpty != trimmed($0.equals).isEmpty }) {
                return "Fill in both sides of each filter, or remove it."
            }
        case .github:
            if trimmed(repo).split(separator: "/").count != 2 { return "Enter the repository as owner/name." }
            if [.review, .conflict].contains(githubWatch) && Int(trimmed(pullRequest)) == nil { return "Enter the pull request number." }
            if !trimmed(pullRequest).isEmpty && Int(trimmed(pullRequest)) == nil { return "The pull request number is a number." }
            if githubWatch == .labeled && trimmed(label).isEmpty { return "Enter the label." }
        }
        return nil
    }

    /// The bridge request, and the password or token to save in the Vault first (named the way the
    /// bridge requires: `imap <host> <label>` or `watch <host> <label>`).
    func build() -> (HerdrClient.NewTrigger, Secret?) {
        var config: [String: JSONValue] = [:]
        var secret: Secret?
        let vaultLabel = TriggerText.vaultLabel(trimmed(name))
        switch source {
        case .page:
            config["watch"] = .string(pageMode.rawValue)
            config["url"] = .string(trimmed(url))
            switch pageMode {
            case .text: config["text"] = .string(trimmed(text))
            case .value: config["field"] = .string(trimmed(field))
            case .items:
                config["items"] = .string(trimmed(itemsPath))
                config["id_field"] = .string(trimmed(idField))
            case .change, .feed: break
            }
            if needsToken, let host = URL(string: trimmed(url))?.host()?.lowercased() {
                let entry = "watch \(host) \(vaultLabel)"
                secret = Secret(entry: entry, value: "\(allowedPrefix) \(trimmed(token))")
                config["auth_entry"] = .string(entry)
            }
        case .email:
            let server = trimmed(host).lowercased()
            let entry = "imap \(server) \(vaultLabel)"
            secret = Secret(entry: entry, value: password)
            config["host"] = .string(server)
            config["port"] = .int(Int64(trimmed(port)) ?? 993)
            config["username"] = .string(trimmed(username))
            config["password_entry"] = .string(entry)
            config["mailbox"] = .string(trimmed(mailbox).isEmpty ? "INBOX" : trimmed(mailbox))
            let list = senders.split(separator: ",").map { trimmed(String($0)) }.filter { !$0.isEmpty }
            if !list.isEmpty { config["from"] = .array(list.map { .string($0) }) }
            if !trimmed(subject).isEmpty { config["subject_contains"] = .string(trimmed(subject)) }
            config["require_authenticated"] = .bool(requireAuthenticated)
        case .webhook:
            let rules = filters.filter { !trimmed($0.field).isEmpty }
            if !rules.isEmpty {
                config["filters"] = .array(rules.map {
                    .object(["field": .string(trimmed($0.field)), "equals": .string(trimmed($0.equals))])
                })
            }
        case .github:
            config["repo"] = .string(trimmed(repo))
            config["watch"] = .string(githubWatch.rawValue)
            if let number = Int64(trimmed(pullRequest)) { config["pr_number"] = .int(number) }
            if [.failure, .success].contains(githubWatch), trimmed(pullRequest).isEmpty, !trimmed(branch).isEmpty {
                config["git_ref"] = .string(trimmed(branch))
            }
            if githubWatch == .labeled { config["label"] = .string(trimmed(label)) }
        }
        if !trimmed(onlyIf).isEmpty { config["only_if"] = .string(trimmed(onlyIf)) }
        let interval = Int64(trimmed(minutes)).map { $0 * 60 }
        let new = HerdrClient.NewTrigger(
            name: trimmed(name), sourceKind: source.rawValue, config: config, remediationScope: scope,
            pollIntervalSecs: source == .webhook ? nil : interval,
            webhookSecret: source == .webhook && !signingSecret.isEmpty ? signingSecret : nil)
        return (new, secret)
    }
}

/// Creates a server trigger for a bot: a web page or API to watch, a mailbox, a webhook, or a
/// GitHub repository. Passwords and tokens go into the Vault under the name the bridge requires,
/// bound to their host (and for a page, to the URLs it may be sent to); bots cannot read them.
struct HerdrTriggerEditor: View {
    typealias Secret = TriggerDraft.Secret

    let botName: String
    let save: (HerdrClient.NewTrigger, Secret?) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var draft: TriggerDraft
    @State private var saving = false
    @State private var error: String?

    init(botName: String, startWith source: String? = nil,
         save: @escaping (HerdrClient.NewTrigger, Secret?) async throws -> Void) {
        self.botName = botName
        self.save = save
        var draft = TriggerDraft()
        if let source = source.flatMap(TriggerDraft.Source.init(rawValue:)) { draft.source = source }
        _draft = State(initialValue: draft)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("New trigger").font(.title2.bold())
                .padding(.horizontal, 20).padding(.top, 18).accessibilityAddTraits(.isHeader)
            Form {
                TextField("Name", text: $draft.name, prompt: Text("e.g. New refund tickets"))
                Picker("Watch", selection: $draft.source) {
                    ForEach(TriggerDraft.Source.allCases) { Text($0.label).tag($0) }
                }
                switch draft.source {
                case .page: pageFields
                case .email: emailFields
                case .webhook: webhookFields
                case .github: githubFields
                }
                Section("What \(botName) does") {
                    Picker("When it fires", selection: $draft.scope) {
                        ForEach(TriggerDraft.scopes, id: \.0) { value, label in Text(label).tag(value) }
                    }
                    TextField("Only if (optional)", text: $draft.onlyIf, prompt: Text("e.g. only customer complaints"))
                    Text("The bot checks each event against this first and skips the rest. That costs a short model turn per event.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                if let message = draft.problem { validationText(message) }
                if let error { StatusCard(kind: .warning, title: "Couldn’t create trigger", detail: error) {} }
            }
            .formStyle(.grouped)
            .disabled(saving)
            Divider()
            HStack {
                if saving { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction).disabled(saving)
                Button("Create Trigger") { submit() }
                    .keyboardShortcut(.defaultAction).disabled(saving || draft.problem != nil)
            }
            .padding(16)
        }
        .frame(width: 520, height: 600)
        .interactiveDismissDisabled(saving)
    }

    @ViewBuilder private var pageFields: some View {
        Section("Page") {
            TextField("URL", text: $draft.url, prompt: Text("https://status.example.com"))
            Picker("Wake the bot when", selection: $draft.pageMode) {
                ForEach(TriggerDraft.PageMode.allCases) { Text($0.label).tag($0) }
            }
            switch draft.pageMode {
            case .text: TextField("Text", text: $draft.text, prompt: Text("e.g. In stock"))
            case .value: TextField("JSON field", text: $draft.field, prompt: Text("e.g. data.price"))
            case .items:
                TextField("List at", text: $draft.itemsPath, prompt: Text("e.g. data.issues (empty: the whole response)"))
                TextField("Item ID field", text: $draft.idField)
            case .change, .feed: EmptyView()
            }
            intervalField(defaultMinutes: 10)
            Text("What is on the page now counts as seen; only later changes wake the bot.")
                .font(.caption).foregroundStyle(.secondary)
        }
        Section("Sign-in") {
            Toggle("The page needs a token", isOn: $draft.needsToken)
            if draft.needsToken {
                TextField("Allowed URLs", text: $draft.tokenPrefix,
                          prompt: Text(draft.url.isEmpty ? "https://api.example.com/v1/issues" : draft.url))
                SecureField("Token", text: $draft.token, prompt: Text("Sent as a bearer token, or “Header-Name: value”"))
                Text("Saved in the Vault. It is sent only over HTTPS to URLs under the allowed address; bots never see it.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private var emailFields: some View {
        Section("Mailbox") {
            TextField("IMAP server", text: $draft.host)
            TextField("Port", text: $draft.port)
            TextField("Email address", text: $draft.username)
            SecureField("App password", text: $draft.password)
            TextField("Folder", text: $draft.mailbox)
            Text("Use an app password (Gmail, iCloud, Outlook and Fastmail offer them). It is saved in the Vault, sent only to this server, and bots never see it. Mail is read without marking it read.")
                .font(.caption).foregroundStyle(.secondary)
            intervalField(defaultMinutes: 2)
        }
        Section("Only mail that…") {
            TextField("Comes from", text: $draft.senders, prompt: Text("ana@example.com, *@customer.com (empty: anyone)"))
            TextField("Has a subject containing", text: $draft.subject)
            Toggle("Passed the mail server’s sender checks", isOn: $draft.requireAuthenticated)
            if !draft.requireAuthenticated {
                Text("Without this, a sender filter trusts the From line, which can be forged.")
                    .font(.caption).foregroundStyle(AppColor.caution)
            }
        }
    }

    @ViewBuilder private var webhookFields: some View {
        Section("Signing") {
            SecureField("Signing secret (optional)", text: $draft.signingSecret)
            Text("Paste the secret Linear, PagerDuty, Sentry or Teams shows for this webhook. Leave it empty for GitHub or your own sender, and SwarmHub makes one to give them.")
                .font(.caption).foregroundStyle(.secondary)
        }
        Section("Only deliveries where") {
            ForEach($draft.filters) { $filter in
                let id = filter.id
                HStack(spacing: 6) {
                    TextField("JSON field", text: $filter.field, prompt: Text("e.g. data.team.key"))
                    Text("=").foregroundStyle(.secondary)
                    TextField("Value", text: $filter.equals)
                    Button("Remove filter", systemImage: "minus.circle") { draft.filters.removeAll { $0.id == id } }
                        .labelStyle(.iconOnly).help("Remove filter")
                }
            }
            Button("Add filter", systemImage: "plus") { draft.filters.append(TriggerDraft.Filter()) }
                .disabled(draft.filters.count >= 8)
        }
    }

    @ViewBuilder private var githubFields: some View {
        Section("Repository") {
            TextField("Repository", text: $draft.repo, prompt: Text("owner/name"))
            Picker("Wake the bot when", selection: $draft.githubWatch) {
                ForEach(TriggerDraft.GitHubWatch.allCases) { Text($0.label).tag($0) }
            }
            switch draft.githubWatch {
            case .failure, .success:
                TextField("Pull request number (optional)", text: $draft.pullRequest)
                if draft.pullRequest.isEmpty { TextField("Branch", text: $draft.branch) }
            case .review, .conflict:
                TextField("Pull request number", text: $draft.pullRequest)
            case .labeled:
                TextField("Label", text: $draft.label, prompt: Text("e.g. bug"))
            }
            intervalField(defaultMinutes: 1)
            Text("Uses the server’s GitHub sign-in (gh, or GITHUB_TOKEN) for private repositories.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func intervalField(defaultMinutes: Int) -> some View {
        TextField("Check every (minutes)", text: $draft.minutes, prompt: Text("\(defaultMinutes)"))
    }

    private func submit() {
        guard draft.problem == nil, !saving else { return }
        saving = true
        error = nil
        let (new, secret) = draft.build()
        Task {
            defer { saving = false }
            do {
                try await save(new, secret)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    private func validationText(_ message: String) -> some View {
        Text(message).font(.caption).foregroundStyle(AppColor.caution).fixedSize(horizontal: false, vertical: true)
    }
}

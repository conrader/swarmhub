import SwiftUI

/// Shows the workspace session’s pending command in its chat or inspector.
struct HerdrChatApprovals: View {
    let bot: Bot
    let server: HerdrServer
    var group: GroupChat? = nil
    var inTranscript = false

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrChatApprovalsBody(store: relay.store, bot: bot, server: server, group: group, inTranscript: inTranscript)
        }
    }
}

private struct HerdrChatApprovalsBody: View {
    let store: AppStore
    let bot: Bot
    let server: HerdrServer
    var group: GroupChat? = nil
    var inTranscript = false
    @Environment(\.workspaceApprovals) private var inboxes
    @State private var error: String?
    @State private var decided: Set<Int> = []

    var body: some View {
        let pending = store.approvals(for: bot, in: group, inboxes: inboxes)
        VStack(alignment: .leading, spacing: 6) {
            if let request = pending.first(where: { !decided.contains($0.id) }) {
                HerdrApprovalReview(request: request, server: server, bot: bot, group: group) {
                    decided.insert(request.id)
                }.id(request.id).reviewCard(inInbox: inTranscript, tint: bot.colours)
            } else if !inTranscript { HerdrPromptCard(bot: bot, group: group) }
            if let error { Text(error).font(.caption).foregroundStyle(AppColor.caution) }
        }
        .onChange(of: inboxes[server.id]) { previous, current in
            let names = store.approvalAgentNames(for: bot, in: group)
            if current?.unavailable == true, let previous, names.contains(where: { previous.requests[$0]?.isEmpty == false }) {
                error = L10n.tr("The approval could not be refreshed.")
            } else if current?.unavailable == false && error == L10n.tr("The approval could not be refreshed.") {
                error = nil
            }
        }
    }
}

struct HerdrApprovalReview: View {
    let request: HerdrClient.Approval
    let server: HerdrServer
    let bot: Bot
    var group: GroupChat? = nil
    var openInboxChat: (() -> Void)?
    var inboxChatName: String?
    var inspect: (() -> Void)?
    var keyboardDecisions = false
    let didDecide: () -> Void

    var body: some View {
        StoreAware { relay in
            HerdrApprovalReviewBody(store: relay.store, request: request, server: server, bot: bot, group: group,
                                    openInboxChat: openInboxChat, inboxChatName: inboxChatName, inspect: inspect,
                                    keyboardDecisions: keyboardDecisions, didDecide: didDecide)
        }
    }
}

private struct HerdrApprovalReviewBody: View {
    let store: AppStore
    let request: HerdrClient.Approval
    let server: HerdrServer
    let bot: Bot
    var group: GroupChat? = nil
    var openInboxChat: (() -> Void)?
    var inboxChatName: String?
    var inspect: (() -> Void)?
    var keyboardDecisions = false
    let didDecide: () -> Void
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            let tool = HerdrClient.Approval.visible(request.tool)
            let folder = HerdrClient.Approval.visible(request.cwd)
            let channelBrand = ChannelBrand.detect(channel: tool, hintText: request.arguments)
            if let openInboxChat {
                Button(action: openInboxChat) {
                    HStack {
                        BotAvatar(bot: bot, size: 20)
                        Text(verbatim: bot.name).font(.headline)
                        if let inboxChatName, inboxChatName != bot.name { Text(verbatim: inboxChatName).font(.caption) }
                        if channelBrand.isKnownIntegration {
                            ChannelBrandPill(brand: channelBrand)
                        }
                        Spacer()
                        Text("\(request.provider) · \(tool)").font(.caption).foregroundStyle(.secondary)
                        Image(systemName: "chevron.right").font(.caption).foregroundStyle(.secondary)
                    }.contentShape(Rectangle())
                }.buttonStyle(.plain).accessibilityLabel(L10n.tr("Open %@ chat", inboxChatName ?? bot.name))
            } else {
                HStack(spacing: 8) {
                    if channelBrand.isKnownIntegration {
                        ChannelBadge(brand: channelBrand, size: 20)
                    }
                    Text((group == nil ? "" : bot.name + " · ") + L10n.tr("%@ requests %@", request.provider, tool)).font(.headline)
                }
            }
            if inspect == nil, let address = request.address, let created = request.createdMs {
                Text("\(request.launchModel ?? L10n.tr("Model unreported")) · \(address)/\(String(created))").font(.caption)
            }
            Text(folder).font(.caption).textSelection(.enabled)
            ScrollView {
                Text(inspect == nil ? HerdrClient.Approval.visible(request.arguments) : request.inboxArguments).font(.body.monospaced()).textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }.frame(maxHeight: 140).fixedSize(horizontal: false, vertical: true)
            if let inspect {
                Button(L10n.tr("Inspect %@ request", tool), action: inspect)
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .help(L10n.tr("Show full arguments and enable decision shortcuts for this request."))
            }
            if let reviewer = request.reviewer {
                VStack(alignment: .leading, spacing: 3) {
                    if inspect != nil, let name = reviewer.botName, reviewer.assessment != nil, reviewer.problem == nil {
                        Text(L10n.tr("Reviewed by %@", HerdrClient.Approval.visible(name))).font(.subheadline.bold())
                    } else {
                        Text(reviewer.title).font(.subheadline.bold())
                    }
                    Text((reviewer.problem ?? reviewer.assessment).map(HerdrClient.Approval.visible) ?? L10n.tr("Reviewing command…"))
                        .font(.callout).textSelection(.enabled)
                }.accessibilityIdentifier("approval.commandReview")
            }
            LibraryFlow {
                if openInboxChat == nil { allowOnce.buttonStyle(.appleProminent) } else { deny }
                if request.canRememberCommandHour == true {
                    Button(L10n.tr("Allow here for 1 hour")) { respond(.rememberCommandHour) }
                        .buttonStyle(.appleSecondary)
                        .help(L10n.tr("Allow this exact command for this bot and folder for one hour."))
                }
                if request.canRememberCommand == true {
                    let label = openInboxChat != nil && !folder.isEmpty ? L10n.tr("Always allow in %@", folder) : L10n.tr("Always allow here")
                    Button { respond(.rememberCommand) } label: {
                        Text(verbatim: label).lineLimit(2).truncationMode(.middle)
                    }
                        .buttonStyle(.appleSecondary)
                        .help(L10n.tr("Save this exact command for this bot and folder. Revoke it in Details → Approvals."))
                }
                if openInboxChat != nil {
                    allowOnce.buttonStyle(.appleProminent)
                } else {
                    deny
                }
            }.controlSize(.small).disabled(busy)
            if let error { Text(error).font(.caption).foregroundStyle(AppColor.caution) }
        }
    }

    private var allowOnce: some View {
        Button(L10n.tr("Allow once")) { respond(.approve) }
            .keyboardShortcut(keyboardDecisions ? KeyboardShortcut(.return, modifiers: .command) : nil)
    }

    private var deny: some View {
        Button(L10n.tr("Deny")) { respond(.deny) }
            .buttonStyle(.appleDestructive)
            .keyboardShortcut(keyboardDecisions ? KeyboardShortcut(.delete, modifiers: .command) : nil)
    }

    private func respond(_ decision: HerdrClient.Decision) {
        guard !busy else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "approval_decision",
                source: "approval_card",
                reason: "already_busy",
                botID: bot.id,
                botName: bot.name
            )
            return
        }
        UIClickDiagnostics.shared.recordUIAction(
            action: "approval_decision",
            source: "approval_card",
            botID: bot.id,
            botName: bot.name,
            target: String(describing: decision)
        )
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                try await store.herdrClient(for: server).decide(request, decision)
                let folder = HerdrClient.Approval.visible(request.cwd)
                let outcome: String
                switch decision {
                case .approve: outcome = "Allowed once"
                case .deny: outcome = "Denied"
                case .rememberCommand: outcome = "Rule saved for " + folder
                case .rememberCommandHour: outcome = "Allowed for 1 hour in " + folder
                }
                store.recordCommandDecision(for: bot, server: server, subject: request.commandPreview ?? HerdrClient.Approval.visible(request.tool),
                                          outcome: outcome, reviewer: request.reviewer, group: group)
                // The person answered: the card leaves the transcript's foot and the chat follows from the newest.
                store.chatScroll.personSent(group?.id ?? bot.id)
                didDecide()
            } catch {
                self.error = error.localizedDescription
                UIClickDiagnostics.shared.recordUIError(
                    domain: "approval",
                    error: error.localizedDescription,
                    action: "approval_decision",
                    botID: bot.id,
                    botName: bot.name,
                    userVisible: true
                )
            }
        }
    }
}

/// Reviewer advice and the person's permission decision have independent outcomes.
struct CommandReviewNote: View {
    let reviewer: HerdrClient.Approval.Reviewer
    var sampleAssessment = false

    private var tint: Color {
        if reviewer.problem != nil { return AppColor.caution }
        return sampleAssessment ? AppColor.good : .secondary
    }

    var body: some View {
        if let result = reviewer.resultText {
            HStack(alignment: .firstTextBaseline, spacing: 5) {
                Image(systemName: sampleAssessment ? "checkmark" : reviewer.problem == nil ? "shield" : "exclamationmark.triangle")
                    .accessibilityHidden(true)
                (Text(verbatim: reviewer.resultTitle).bold() + Text(" · ") + Text(verbatim: result))
                    .textSelection(.enabled)
            }
            .font(.system(.caption, design: .monospaced))
            .foregroundStyle(tint)
            .padding(.horizontal, 9).padding(.vertical, 4)
            .background(tint.opacity(0.09), in: RoundedRectangle(cornerRadius: 6))
            .overlay { RoundedRectangle(cornerRadius: 6).strokeBorder(tint.opacity(0.25)) }
            .accessibilityIdentifier("commandReview.note")
        }
    }
}

struct HerdrCommandRules: View {
    let botID: UUID
    let server: HerdrServer

    var body: some View {
        StoreAware { relay in
            HerdrCommandRulesBody(store: relay.store, botID: botID, server: server)
        }
    }
}

private struct HerdrCommandRulesBody: View {
    let store: AppStore
    @Environment(\.workspaceApprovals) private var inboxes
    let botID: UUID
    let server: HerdrServer
    @State private var rules: [HerdrClient.CommandRule]?
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Scoped rules").font(.caption.weight(.semibold)).foregroundStyle(.secondary).accessibilityAddTraits(.isHeader)
            if let rules, rules.isEmpty, error == nil {
                Text("No saved command rules").font(.caption).foregroundStyle(.secondary)
            }
            ForEach(rules ?? []) { rule in
                VStack(alignment: .leading, spacing: 4) {
                    Text(HerdrClient.Approval.visible(rule.command)).font(.body.monospaced()).textSelection(.enabled)
                    Text(rule.provider + " · " + HerdrClient.Approval.visible(rule.cwd)).font(.caption)
                    if let expires = rule.expiresMs {
                        let end = Date(timeIntervalSince1970: Double(expires) / 1000)
                        Text("Until \(end.formatted(date: .abbreviated, time: .shortened))").font(.caption)
                    }
                    Button("Revoke") {
                        Task {
                            do {
                                try await store.herdrClient(for: server).revokeCommandRule(rule.id)
                                rules?.removeAll { $0.id == rule.id }
                                error = nil
                            } catch { self.error = error.localizedDescription }
                        }
                    }.buttonStyle(.appleDestructive).controlSize(.small)
                }
            }
            if let error { Text(error).font(.caption).foregroundStyle(AppColor.caution) }
        }
        .task(id: inboxes[server.id]?.requests) {
            while !Task.isCancelled {
                do {
                    let result = try await store.herdrClient(for: server).commandRules(for: botID)
                    guard !Task.isCancelled else { return }
                    rules = result
                    error = nil
                } catch HerdrClient.Failure.http(404, _) {
                    guard !Task.isCancelled else { return }
                    rules = nil
                    error = "Update this workspace to use scoped command rules."
                    return
                } catch {
                    guard !Task.isCancelled else { return }
                    self.error = error.localizedDescription
                }
                // A hook can confirm its decision after the request disappears from the inbox.
                let now = Int64(Date.now.timeIntervalSince1970 * 1000)
                let untilExpiry = rules?.compactMap(\.expiresMs).min().map { $0 - now } ?? 8_000
                do { try await Task.sleep(for: .milliseconds(max(500, min(8_000, untilExpiry)))) }
                catch { return }
            }
        }
    }
}

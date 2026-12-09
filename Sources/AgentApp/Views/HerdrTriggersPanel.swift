import SwiftUI

/// The server triggers a bot owns: what each watches, whether it is running, what it last saw,
/// and controls to pause, restart, delete or add one.
struct HerdrTriggersPanel: View {
    let bot: Bot
    let server: HerdrServer
    var inInspector = false
    var collapsible = false
    var sharedError: String? = nil
    var refreshAll = 0
    var reportConnection: (ScheduleSource, String?) -> Void = { _, _ in }

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrTriggersPanelBody(store: relay.store, bot: bot, server: server, inInspector: inInspector,
                                   collapsible: collapsible, sharedError: sharedError,
                                   refreshAll: refreshAll, reportConnection: reportConnection)
        }
    }
}

private struct HerdrTriggersPanelBody: View {
    let store: AppStore
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let bot: Bot
    let server: HerdrServer
    var inInspector = false
    var collapsible = false
    var sharedError: String?
    var refreshAll = 0
    var reportConnection: (ScheduleSource, String?) -> Void = { _, _ in }

    @State private var triggers: [HerdrClient.Trigger]?
    @State private var listError: String?
    @State private var actionError: String?
    @State private var loading = false
    @State private var changing = false
    @State private var refresh = 0
    @State private var creating = false
    @State private var deleting: HerdrClient.Trigger?
    @State private var expanded: Set<Int64> = []
    @State private var expandedPanel = false
    @State private var events: [Int64: [HerdrClient.TriggerEvent]] = [:]
    @State private var eventErrors: [Int64: String] = [:]
    @State private var revealed: HerdrClient.TriggerCreated?

    private var busy: Bool { loading || changing }
    private var isLoading: Bool { loading || (triggers == nil && listError == nil) }
    private var mine: [HerdrClient.Trigger] { (triggers ?? []).filter { $0.ownedBy(bot.id) } }
    private var activeCount: Int { mine.filter { $0.enabled && !$0.circuitOpen }.count }
    private var isExpanded: Bool { !collapsible || expandedPanel || revealed != nil }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            header
            if isExpanded {
                Text("Webhooks, page watchers, email, and GitHub CI events — zero tokens until triggered.")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                if let revealed { secretCard(revealed) }
                if let actionError {
                    StatusCard(kind: .warning, title: "Trigger action failed", detail: actionError, inInspector: inInspector) {}
                }
                if let listError {
                    if listError != sharedError {
                        StatusCard(kind: .warning, title: "Couldn’t load triggers", detail: listError, inInspector: inInspector) {
                            Button("Try again") { refresh += 1 }.disabled(busy)
                        }
                    }
                } else if triggers != nil, mine.isEmpty {
                    Text("No triggers yet. Add one, or ask the bot in chat to watch something.")
                        .font(.callout).foregroundStyle(.secondary)
                } else if !mine.isEmpty {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(mine) { row($0) }
                    }
                }
            }
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.16), value: isExpanded)
        .onChange(of: refreshAll) { refresh += 1 }
        .task(id: refresh) { await load() }
        .sheet(isPresented: $creating) {
            HerdrTriggerEditor(botName: bot.name) { new, secret in
                try await create(new, secret: secret)
            }
        }
        .confirmationDialog("Delete trigger?", isPresented: Binding(
            get: { deleting != nil },
            set: { if !$0 { deleting = nil } }
        ), titleVisibility: .visible, presenting: deleting) { trigger in
            Button("Delete Trigger", role: .destructive) {
                act { client in
                    try await client.deleteTrigger(trigger.id)
                    triggers?.removeAll { $0.id == trigger.id }
                }
            }
        } message: { trigger in
            Text("“\(trigger.name)” stops watching. Its saved password or token stays in the Vault.")
        }
    }

    private var header: some View {
        HStack(spacing: 6) {
            if collapsible {
                Button { expandedPanel.toggle() } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(.secondary)
                            .rotationEffect(.degrees(isExpanded ? 90 : 0))
                            .accessibilityHidden(true)
                        Text("Triggers").font(.subheadline.weight(.semibold))
                        if activeCount > 0 {
                            Text("\(activeCount)")
                                .font(.caption2.monospacedDigit().weight(.semibold))
                                .foregroundStyle(Color.accentColor)
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(Color.accentColor.opacity(0.14), in: Capsule())
                        } else if !mine.isEmpty {
                            Text("\(mine.count)")
                                .font(.caption2.monospacedDigit().weight(.semibold))
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(Color.primary.opacity(0.07), in: Capsule())
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(.isHeader)
                .accessibilityValue(isExpanded ? "Expanded" : "Collapsed")
            } else {
                Text("Triggers").font(.subheadline.weight(.semibold)).accessibilityAddTraits(.isHeader)
                if !mine.isEmpty {
                    Text("\(mine.count)")
                        .font(.caption2.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(Color.primary.opacity(0.07), in: Capsule())
                }
            }
            Spacer(minLength: 4)
            if isLoading {
                ProgressView().controlSize(.mini)
            }
            Button {
                expandedPanel = true
                creating = true
            } label: {
                Label("New", systemImage: "plus")
                    .font(.caption.weight(.medium))
            }
            .buttonStyle(.appleSecondary)
            .controlSize(.mini)
            .disabled(busy || bot.isReadOnlyArchive || triggers == nil)
            .help("New trigger")
            .accessibilityLabel("New trigger")
            Button { refresh += 1 } label: {
                Image(systemName: "arrow.clockwise")
                    .font(.caption.weight(.medium))
                    .frame(width: 22, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .help("Refresh triggers")
            .accessibilityLabel("Refresh triggers")
            .disabled(busy)
        }
    }

    private func row(_ trigger: HerdrClient.Trigger) -> some View {
        let open = expanded.contains(trigger.id)
        return VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: TriggerText.symbol(trigger.sourceKind))
                    .frame(width: 18).foregroundStyle(.secondary).accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(trigger.name).font(.callout.weight(.medium))
                    Text(TriggerText.detail(trigger)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                    Text(timing(trigger)).font(.caption2).foregroundStyle(.secondary)
                }
                Spacer(minLength: 4)
                stateBadge(trigger)
            }
            if trigger.circuitOpen, !trigger.circuitReason.isEmpty {
                Text(trigger.circuitReason).font(.caption).foregroundStyle(AppColor.caution)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) {
                if trigger.circuitOpen {
                    Button("Restart") { act { client in replace(try await client.resetTrigger(trigger.id)) } }
                        .help("Clear the stop and start watching again")
                } else {
                    Button(trigger.enabled ? "Pause" : "Resume") {
                        act { client in replace(try await client.setTriggerEnabled(trigger.id, !trigger.enabled)) }
                    }
                }
                Button(open ? "Hide activity" : "Activity") { toggle(trigger) }
                Spacer()
                Button("Delete", systemImage: "trash", role: .destructive) { deleting = trigger }
                    .labelStyle(.iconOnly).help("Delete trigger")
            }
            .controlSize(.small).disabled(busy)
            if open { activity(trigger) }
        }
        .appleCard(padding: 10, inInspector: inInspector)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(trigger.name), \(TriggerText.kind(trigger.sourceKind)), \(TriggerText.state(trigger))")
    }

    private func stateBadge(_ trigger: HerdrClient.Trigger) -> some View {
        let state = TriggerText.state(trigger)
        let colour: Color = trigger.circuitOpen ? AppColor.caution : (trigger.enabled ? .green : .secondary)
        return Text(state).font(.caption2.weight(.semibold))
            .padding(.horizontal, 6).padding(.vertical, 2)
            .foregroundStyle(colour)
            .background(colour.opacity(0.12), in: Capsule())
    }

    private func timing(_ trigger: HerdrClient.Trigger) -> String {
        var parts: [String] = []
        if trigger.polls {
            let minutes = max(1, trigger.pollIntervalSecs / 60)
            parts.append(minutes == 1 ? "Every minute" : "Every \(minutes) minutes")
            if let checked = trigger.lastCheckedMs {
                parts.append("checked \(Self.relative(checked))")
            }
        }
        parts.append(trigger.lastFiredMs.map { "last fired \(Self.relative($0))" } ?? "never fired")
        parts.append(TriggerText.scope(trigger.remediationScope))
        return parts.joined(separator: " · ")
    }

    @ViewBuilder private func activity(_ trigger: HerdrClient.Trigger) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            if trigger.sourceKind == "webhook",
               let url = HerdrClient.triggerWebhookURL(serverAddress: server.address, path: "/hooks/triggers/\(trigger.id)") {
                Text("Delivery URL").font(.caption.weight(.semibold))
                CopyBox(text: url.absoluteString, copyLabel: "Copy URL", copiedLabel: "Copied", lineLimit: 2)
            }
            if let error = eventErrors[trigger.id] {
                Text(error).font(.caption).foregroundStyle(AppColor.caution)
            } else if let list = events[trigger.id] {
                if list.isEmpty {
                    Text("Nothing has happened yet.").font(.caption).foregroundStyle(.secondary)
                }
                ForEach(list.prefix(10)) { event in
                    VStack(alignment: .leading, spacing: 1) {
                        Text(event.summary).font(.caption).lineLimit(3)
                        Text("\(TriggerText.eventState(event.state)) · \(Self.relative(event.createdMs))"
                             + (event.outcomeSummary.isEmpty ? "" : " · \(event.outcomeSummary)"))
                            .font(.caption2).foregroundStyle(.secondary).lineLimit(2)
                    }
                }
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .padding(.leading, 26)
    }

    private func secretCard(_ created: HerdrClient.TriggerCreated) -> some View {
        StatusCard(kind: .info, title: "Webhook ready",
                   detail: "Give the sender this URL and secret. The secret is shown only now.", inInspector: inInspector) {
            VStack(alignment: .leading, spacing: 6) {
                if let path = created.webhookPath,
                   let url = HerdrClient.triggerWebhookURL(serverAddress: server.address, path: path) {
                    CopyBox(text: url.absoluteString, copyLabel: "Copy URL", copiedLabel: "Copied", lineLimit: 2)
                }
                if let secret = created.webhookSecret {
                    CopyBox(text: secret, copyLabel: "Copy secret", copiedLabel: "Copied", lineLimit: 1)
                }
                if let host = URL(string: server.address)?.host()?.lowercased(),
                   ["127.0.0.1", "localhost", "::1"].contains(host) {
                    Text("Services outside this Mac need a relay or tunnel to reach it.").font(.caption).foregroundStyle(.secondary)
                }
                Button("Done") { revealed = nil }.controlSize(.small)
            }
        }
    }

    private static func relative(_ ms: Int64) -> String {
        Date(timeIntervalSince1970: TimeInterval(ms) / 1000).formatted(.relative(presentation: .named))
    }

    private func client() throws -> HerdrClient { try store.herdrClient(for: server) }

    private func load() async {
        loading = true
        defer { loading = false }
        do {
            let client: HerdrClient
            do { client = try self.client() }
            catch {
                if !Task.isCancelled {
                    listError = error.localizedDescription
                    reportConnection(.triggers, listError)
                }
                return
            }
            let fetched = try await client.triggers()
            try Task.checkCancellation()
            triggers = fetched
            reportConnection(.triggers, nil)
            listError = nil
            for id in expanded { await loadEvents(id) }
        } catch {
            guard !Task.isCancelled else { return }
            reportConnection(.triggers, ScheduleSections.connection(error))
            listError = error.localizedDescription
        }
    }

    private func loadEvents(_ id: Int64) async {
        do {
            events[id] = try await client().triggerEvents(id)
            eventErrors[id] = nil
        } catch {
            eventErrors[id] = error.localizedDescription
        }
    }

    private func toggle(_ trigger: HerdrClient.Trigger) {
        if expanded.remove(trigger.id) == nil {
            expanded.insert(trigger.id)
            Task { await loadEvents(trigger.id) }
        }
    }

    private func replace(_ trigger: HerdrClient.Trigger) {
        if let index = triggers?.firstIndex(where: { $0.id == trigger.id }) { triggers?[index] = trigger }
    }

    private func act(_ work: @escaping (HerdrClient) async throws -> Void) {
        guard !changing else { return }
        changing = true
        actionError = nil
        Task {
            defer { changing = false }
            do { try await work(client()) } catch { actionError = error.localizedDescription }
        }
    }

    private func create(_ new: HerdrClient.NewTrigger, secret: HerdrTriggerEditor.Secret?) async throws {
        let created = try await client().createTrigger(new, secret: secret, owner: bot.id)
        triggers = (triggers ?? []) + [created.trigger]
        if created.webhookSecret != nil { revealed = created }
    }
}

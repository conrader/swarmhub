import SwiftUI

struct HerdrActiveHelpersSection: View {
    var bot: Bot? = nil

    static func scopedOverview(_ overview: HerdrHelperOverview, for bot: Bot?, on server: HerdrServer?) -> HerdrHelperOverview {
        guard let bot else { return overview }
        var filtered = overview
        filtered.rows = overview.rows.filter { $0.bot.id == bot.id }
        filtered.nativeRows = overview.nativeRows.filter { $0.bot.id == bot.id }
        if let server {
            filtered.disconnected = overview.disconnected.filter { $0.id == server.id }
            filtered.checking = overview.checking.filter { $0.id == server.id }
            filtered.unavailable = overview.unavailable.filter { $0.id == server.id }
            filtered.unattributed = overview.unattributed.filter { $0.server.id == server.id }
        }
        return filtered
    }

    var body: some View {
        StoreAware { relay in
            HerdrActiveHelpersSectionBody(store: relay.store, bot: bot)
        }
    }
}

private struct HerdrActiveHelpersSectionBody: View {
    let store: AppStore
    var bot: Bot? = nil

    @State private var details: HerdrHelperOverview.Row?

    var body: some View {
        let server = bot.map { store.herdrServer(for: $0) }
        let _ = {
            if let bot, let server {
                let box = store.herdrPolling.botBox(for: bot.id)
                _ = (box.helpersRevision, box.presenceRevision, store.herdrPolling.rosters.rostersByServer[server.id])
            } else {
                let fleet = store.herdrPolling.fleet
                _ = (fleet.helpersRevision, fleet.presenceRevision, store.herdrPolling.rosters.rostersByServer)
            }
        }()
        let overview = HerdrActiveHelpersSection.scopedOverview(store.herdrHelperOverview, for: bot, on: server)
        if overview.hasBots {
            VStack(alignment: .leading, spacing: 8) {
                Text("Active helpers").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                    .help(bot.map { "Active SwarmHub helper sessions for \($0.name)." }
                          ?? "Active SwarmHub helper sessions for your bots.")
                ForEach(overview.rows) { row in
                    ActiveHelperRow(bot: row.bot, groupName: row.groupName, helper: row.helper, omitBotName: bot != nil) { details = row }
                }
                ForEach(overview.nativeRows) { row in
                    VStack(alignment: .leading, spacing: 3) {
                        Text([bot == nil ? row.bot.name : nil, row.groupName, row.target.title].compactMap { $0 }.joined(separator: " · "))
                            .font(WorkspaceType.row).foregroundStyle(.primary)
                        Text(row.target.detail)
                        Button("Preview output", systemImage: "terminal") {
                            store.previewInInspector(.init(server: row.server, target: row.target), fallbackBot: row.bot)
                        }.controlSize(.small)
                            .accessibilityLabel("Preview output for \(row.target.title), helper of \(row.bot.name)")
                    }.inspectorCard(padding: 8)
                }
                if overview.confirmedEmpty {
                    WorkspaceStatus(title: overview.disconnected.isEmpty ? "No active helpers." : "No active helpers on connected workspaces.", symbol: "person.2")
                }
                ForEach(overview.unattributed, id: \.server.id) { item in
                    Text("Live helpers in other sessions on \(item.server.name): \(item.count)")
                }
                ForEach(overview.disconnected) { server in Text("\(server.name) is disconnected.") }
                ForEach(overview.checking) { server in WorkspaceStatus(title: "Checking \(server.name)…") }
                ForEach(overview.unavailable) { server in Text("Couldn’t read all helper activity on \(server.name).") }
            }
            .font(WorkspaceType.detail).foregroundStyle(AppColor.secondaryText)
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityIdentifier("overview.activeHelpers")
            .sheet(item: $details) { row in
                HerdrHelperView(bot: row.bot, selection: row.id, helper: row.helper,
                                core: store.herdrHelpers[row.id.parent]?.core, groupName: row.groupName) { details = nil }
                    .frame(minWidth: 600, minHeight: 420)
            }
        }
    }
}

private struct ActiveHelperRow: View {
    let bot: Bot
    let groupName: String?
    let helper: HerdrClient.Helper
    var omitBotName = false
    let openDetails: () -> Void

    var body: some View {
        BotStoreAware(bot: bot) { _ in
            ActiveHelperRowBody(bot: bot, groupName: groupName, helper: helper, omitBotName: omitBotName, openDetails: openDetails)
        }
    }
}

private struct ActiveHelperRowBody: View {
    let bot: Bot
    let groupName: String?
    let helper: HerdrClient.Helper
    var omitBotName = false
    let openDetails: () -> Void
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 5) {
                HerdrHelperGlyph(helper: helper)
                Text([omitBotName ? nil : bot.name, groupName, helper.name].compactMap { $0 }.joined(separator: " · ")).font(WorkspaceType.row).foregroundStyle(.primary)
                Spacer(minLength: 4)
                Button("Details", action: openDetails).buttonStyle(.appleSecondary).controlSize(.small)
                    .accessibilityLabel("Details for \(helper.name), helper of \(bot.name)\(groupName.map { " in " + $0 } ?? "")")
            }
            Text(helper.statusLine)
            if let task = helper.assignment, !task.isEmpty {
                Button { expanded.toggle() } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 4) {
                        Image(systemName: expanded ? "chevron.down" : "chevron.right").font(.caption2)
                        Text(verbatim: task).multilineTextAlignment(.leading).lineLimit(expanded ? nil : 1)
                            .fixedSize(horizontal: false, vertical: true)
                    }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                }.buttonStyle(.plain)
                    .accessibilityLabel(expanded ? "Collapse task" : "Show full task")
                    .accessibilityValue(task)
            } else {
                Text("Task unavailable")
            }
        }.inspectorCard(padding: 8)
    }
}

import SwiftUI

struct HerdrActiveHelpersSection: View {
    @EnvironmentObject private var store: AppStore
    var bot: Bot? = nil

    @State private var details: HerdrHelperOverview.Row?

    static func scopedOverview(_ overview: HerdrHelperOverview, for bot: Bot?, on server: HerdrServer?) -> HerdrHelperOverview {
        guard let bot else { return overview }
        var filtered = overview
        filtered.rows = overview.rows.filter { $0.bot.id == bot.id }
        filtered.nativeRows = overview.nativeRows.filter { $0.bot.id == bot.id }
        filtered.codejobs = overview.codejobs.filter { $0.bot.id == bot.id }
        if let server {
            filtered.disconnected = overview.disconnected.filter { $0.id == server.id }
            filtered.checking = overview.checking.filter { $0.id == server.id }
            filtered.unavailable = overview.unavailable.filter { $0.id == server.id }
            filtered.withoutDetachedActivity = overview.withoutDetachedActivity.filter { $0.id == server.id }
            filtered.unattributed = overview.unattributed.filter { $0.server.id == server.id }
        }
        return filtered
    }

    var body: some View {
        let server = bot.map { store.herdrServer(for: $0) }
        let overview = Self.scopedOverview(store.herdrHelperOverview, for: bot, on: server)
        if overview.hasBots {
            VStack(alignment: .leading, spacing: 8) {
                Text("Helpers and detached workers").font(.headline).accessibilityAddTraits(.isHeader)
                    .help(bot.map { "Active helper sessions and detached workers for \($0.name)." }
                          ?? "Active helper sessions and detached sb-codejob workers reported for your bots.")
                ForEach(overview.rows) { row in
                    ActiveHelperRow(bot: row.bot, groupName: row.groupName, helper: row.helper, omitBotName: bot != nil) { details = row }
                }
                ForEach(overview.nativeRows) { row in
                    VStack(alignment: .leading, spacing: 3) {
                        Text([bot == nil ? row.bot.name : nil, row.groupName, row.target.title].compactMap { $0 }.joined(separator: " · "))
                            .font(.callout.weight(.medium)).foregroundStyle(.primary)
                        Text(row.target.detail)
                        Button("Preview output", systemImage: "terminal") {
                            store.previewInInspector(.init(server: row.server, target: row.target), fallbackBot: row.bot)
                        }.controlSize(.small)
                            .accessibilityLabel("Preview output for \(row.target.title), helper of \(row.bot.name)")
                    }.inspectorCard(padding: 8)
                }
                ForEach(overview.codejobs) { row in
                    let server = store.herdrServer(for: row.bot)
                    let target = LiveTerminal(host: row.id.host, job: row.job, botName: row.bot.name)
                    VStack(alignment: .leading, spacing: 3) {
                        Label(bot == nil ? "\(row.bot.name) · \(row.job.title)" : row.job.title, systemImage: "terminal")
                            .font(.callout.weight(.medium)).foregroundStyle(.primary)
                        HStack(spacing: 8) {
                            Button("Open", systemImage: "arrow.right.circle") {
                                store.open(row.bot, helper: .externalCodejob(botID: row.bot.id, host: row.id.host, job: row.job, server: server))
                            }.controlSize(.small).accessibilityLabel("Open \(row.job.title), worker of \(row.bot.name)")
                            if row.job.isWorking {
                                Button("Preview output", systemImage: "terminal") {
                                    store.previewInInspector(TerminalBrowserRequest(server: server, target: target))
                                }.controlSize(.small).accessibilityLabel("Preview output for \(row.job.title), worker of \(row.bot.name)")
                            }
                        }
                        Text(target.detail)
                    }.inspectorCard(padding: 8)
                }
                if overview.confirmedEmpty {
                    Text(overview.withoutDetachedActivity.isEmpty
                         ? (overview.disconnected.isEmpty ? "No active helpers or detached workers." : "No active helpers or detached workers on connected workspaces.")
                         : "No active helpers or reported detached workers on connected workspaces.")
                }
                ForEach(overview.withoutDetachedActivity) { server in
                    Text("Update the workspace on \(server.name) to see detached workers.")
                }
                ForEach(overview.unattributed, id: \.server.id) { item in
                    Text("Live helpers in other sessions on \(item.server.name): \(item.count)")
                }
                ForEach(overview.disconnected) { server in Text("\(server.name) is disconnected.") }
                ForEach(overview.unavailableCodejobHosts.indices, id: \.self) { index in
                    Text("Detached activity incomplete on \(overview.unavailableCodejobHosts[index]).")
                }
                ForEach(overview.checking) { server in Text("Checking \(server.name)…") }
                ForEach(overview.unavailable) { server in Text("Couldn’t read all coding activity on \(server.name).") }
            }
            .font(.callout).foregroundStyle(AppColor.secondaryText)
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
    @ObservedObject var bot: Bot
    let groupName: String?
    let helper: HerdrClient.Helper
    var omitBotName = false
    let openDetails: () -> Void
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 5) {
                HerdrHelperGlyph(helper: helper)
                Text([omitBotName ? nil : bot.name, groupName, helper.name].compactMap { $0 }.joined(separator: " · ")).font(.callout.weight(.medium)).foregroundStyle(.primary)
                Spacer(minLength: 4)
                Button("Details", action: openDetails).buttonStyle(.link)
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

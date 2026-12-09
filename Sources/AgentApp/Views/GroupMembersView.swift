import SwiftUI
import UniformTypeIdentifiers

/// Right panel for a group (P21b item 3): its name, the members with avatar and name, Remove, Add agent and a mute
/// switch on top; who answers, @mentions, the context cap and where each member runs fold under Advanced
/// (`GroupRoutingDetails`). Same store calls as before: nothing about routing changes.
struct GroupInfoPanel: View {
    @EnvironmentObject private var store: AppStore; @ObservedObject var group: GroupChat
    @State private var name = ""
    @State private var workflowBot: Bot?
    @State private var exportError: String?

    private var hasHerdrMembers: Bool {
        store.members(of: group).contains { $0.backend == .herdr }
    }

    private var showingTodos: Bool {
        hasHerdrMembers && store.infoTab == .todos
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 6) {
                if hasHerdrMembers {
                    groupTabBar
                } else {
                    Text(InspectorCopy.members).font(.system(size: 14, weight: .semibold))
                }
                Spacer(minLength: 4)
                if let bot = store.members(of: group).first(where: { $0.backend == .herdr }) {
                    Button("Terminal", systemImage: "terminal") {
                        store.previewInInspector(.init(server: store.herdrServer(for: bot), groupID: group.id))
                    }.controlSize(.small).labelStyle(.iconOnly).help("Show group terminals in Details").accessibilityLabel("Show group terminals in Details")
                }
                CloseDetailsItem()
            }.padding(.horizontal, 12).frame(height: 54).windowDragStrip(probe: "details_header")
            Rectangle().fill(AppColor.separator).frame(height: 0.5)
            ScrollView {
                Group {
                    if showingTodos {
                        GroupTodosPanel(group: group).id(group.id)
                    } else {
                        content
                    }
                }.padding(14).frame(maxWidth: .infinity, alignment: .leading)
            }
        }.frame(minWidth: ChromeMetrics.infoWidth.min, idealWidth: ChromeMetrics.infoWidth.ideal, maxWidth: .infinity).background(AppColor.panel)
            .onAppear { name = group.name }.onChange(of: group.id) { _, _ in name = group.name }
    }

    private var groupTabBar: some View {
        HStack(spacing: 2) {
            groupTabButton(title: InspectorCopy.members, selected: !showingTodos) {
                if store.infoTab == .todos { store.infoTab = .overview }
            }
            groupTabButton(title: AgentInfoTab.todos.rawValue, selected: showingTodos) {
                store.infoTab = .todos
            }
        }
        .padding(2)
        .background(AppColor.selection, in: RoundedRectangle(cornerRadius: 6))
        .overlay { RoundedRectangle(cornerRadius: 6).strokeBorder(AppColor.separator).allowsHitTesting(false) }
    }

    private func groupTabButton(title: String, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 12, weight: selected ? .semibold : .medium))
                .lineLimit(1)
                .padding(.horizontal, 7)
                .padding(.vertical, 5)
                .foregroundStyle(selected ? Color.primary : AppColor.secondaryText)
                .background {
                    if selected {
                        let segment = RoundedRectangle(cornerRadius: 4)
                        segment.fill(AppColor.raised).overlay { segment.strokeBorder(AppColor.outline) }
                    }
                }
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(title)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    private var content: some View {
        let members = store.members(of: group)
        let candidates = store.groupCandidates().filter { !group.memberIDs.contains($0.id) }
        return VStack(alignment: .leading, spacing: 14) {
            VStack(alignment: .leading, spacing: 6) {
                Text(InspectorCopy.groupName).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                HStack {
                    TextField(InspectorCopy.groupName, text: $name).textFieldStyle(.roundedBorder).onSubmit { store.renameGroup(group, to: name) }
                    Button(InspectorCopy.rename) { store.renameGroup(group, to: name) }.disabled(name.trimmingCharacters(in: .whitespaces).isEmpty || name == group.name)
                }
            }
            Text(InspectorCopy.inThisChat(members.count + 1)).font(.headline)
            HStack(spacing: 10) {
                Image(systemName: "person.crop.circle.fill").font(.system(size: 30)).foregroundStyle(.secondary)
                VStack(alignment: .leading) { Text(store.userName); Text(InspectorCopy.owner).font(.caption).foregroundStyle(.secondary) }
            }
            ForEach(members) { bot in
                HStack(spacing: 10) {
                    BotAvatar(bot: bot, size: 30, motion: .list, isWorking: store.isWorking(bot, in: group), facing: .left)
                    VStack(alignment: .leading, spacing: 3) {
                        Text(bot.name)
                        Button("Skills & handoffs…") { workflowBot = bot }
                            .buttonStyle(.link).font(.caption).accessibilityLabel("Skills and handoffs for " + bot.name)
                    }
                    Spacer()
                    Button(InspectorCopy.remove) { store.removeMember(bot.id, from: group) }.buttonStyle(.plain).font(.caption).foregroundStyle(.secondary)
                        .help(InspectorCopy.removeHelp(bot.name)).disabled(!store.isIdle(group))
                }
            }
            Menu {
                ForEach(candidates) { bot in Button(bot.name) { store.addMember(bot, to: group) } }
            } label: { Label(InspectorCopy.addAgent, systemImage: "plus") }.disabled(candidates.isEmpty).fixedSize()
            Toggle(InspectorCopy.mute, isOn: Binding(get: { group.isMuted }, set: { group.isMuted = $0; store.save() })).toggleStyle(.appleSwitchLabelled).controlSize(.small)
            Button("Export Team Pack…", action: exportTeamPack).disabled(members.count < 2)
            if let exportError { Text(exportError).font(.callout).foregroundStyle(.secondary) }
            AdvancedFold { GroupRoutingDetails(members: members) }
        }.sheet(item: $workflowBot) { bot in TeamWorkflowEditor(group: group, bot: bot) }
    }

    private func exportTeamPack() {
        exportError = nil
        do {
            let data = try TeamPack(group: group, store: store).encoded()
            let panel = NSSavePanel()
            panel.allowedContentTypes = [.json]
            panel.nameFieldStringValue = "SwarmHub Team Pack.json"
            panel.message = "Share this group’s bot names, roles, instructions, skills, handoff rules, avatars and model choices."
            panel.begin { answer in
                guard answer == .OK, let url = panel.url else { return }
                do { try data.write(to: url, options: .atomic) }
                catch { exportError = error.localizedDescription }
            }
        } catch { exportError = error.localizedDescription }
    }
}

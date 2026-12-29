import AppKit
import SwiftUI

/// A terminal address can be reused, so targets include the launch time. Opening a preview is read-only.
struct LiveTerminal: Identifiable, Hashable, Codable {
    enum Source: Hashable, Codable {
        case agent(HerdrClient.AgentRef)
        case codexThread(core: String, owner: HerdrClient.AgentRef, thread: String)
        case claudeThread(core: String, owner: HerdrClient.AgentRef, thread: String)
        case opencodeThread(core: String, owner: HerdrClient.AgentRef, thread: String)
        case geminiThread(core: String, owner: HerdrClient.AgentRef, thread: String)

        var child: (runtime: HerdrClient.ChildRuntime, core: String, owner: HerdrClient.AgentRef, thread: String)? {
            switch self {
            case let .codexThread(core, owner, thread): (.codex, core, owner, thread)
            case let .claudeThread(core, owner, thread): (.claude, core, owner, thread)
            case let .opencodeThread(core, owner, thread): (.opencode, core, owner, thread)
            case let .geminiThread(core, owner, thread): (.gemini, core, owner, thread)
            default: nil
            }
        }
    }
    let id: Source
    let title: String
    var detail = ""
    var core: String?

    init(agent: HerdrClient.AgentRef, title: String, detail: String = "", core: String? = nil) {
        id = .agent(agent)
        self.title = title
        self.detail = detail
        self.core = core
    }

    init(thread: HerdrClient.NativeThread, owner: HerdrClient.AgentRef, core: String) {
        id = switch thread.provider {
        case .codex: .codexThread(core: core, owner: owner, thread: thread.id)
        case .claude: .claudeThread(core: core, owner: owner, thread: thread.id)
        case .opencode: .opencodeThread(core: core, owner: owner, thread: thread.id)
        case .gemini: .geminiThread(core: core, owner: owner, thread: thread.id)
        }
        title = thread.name
        detail = thread.sessionDetail
        self.core = core
    }
}

struct TerminalBrowserRequest: Identifiable, Hashable, Codable {
    var id = UUID()
    let server: HerdrServer
    var target: LiveTerminal?
    var groupID: UUID?
    var floating = false
    func hash(into hasher: inout Hasher) { hasher.combine(id) }
}

/// Single canonical Zone 2 Terminal split/menu control (`28pt` `.appleSecondary` grammar).
/// Primary click opens the docked Live Preview in the right column; the trailing chevron menu offers
/// Live Preview, Interactive Terminal (where supported), Floating Window, and All Fleet Terminals.
struct ChatTerminalMenuButton: View {
    let server: HerdrServer
    var target: LiveTerminal? = nil
    var groupID: UUID? = nil
    var label: String = "Terminal"
    var beforePreview: () -> Void = {}
    var openInteractive: (() -> Void)? = nil

    var body: some View {
        StoreAware { relay in
            ChatTerminalMenuButtonBody(
                store: relay.store,
                server: server,
                target: target,
                groupID: groupID,
                label: label,
                beforePreview: beforePreview,
                openInteractive: openInteractive
            )
        }
    }
}

private struct ChatTerminalMenuButtonBody: View {
    @Environment(\.openWindow) private var openWindow
    let store: AppStore
    let server: HerdrServer
    let target: LiveTerminal?
    let groupID: UUID?
    let label: String
    let beforePreview: () -> Void
    let openInteractive: (() -> Void)?
    @State private var primaryHovered = false
    @State private var menuHovered = false

    private var anyHovered: Bool { primaryHovered || menuHovered }

    private func previewDocked() {
        beforePreview()
        store.previewInInspector(TerminalBrowserRequest(server: server, target: target, groupID: groupID))
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        HStack(spacing: 0) {
            if groupID == nil {
                Button(action: previewDocked) {
                    HStack(spacing: 5) {
                        Image(systemName: "terminal")
                            .font(.system(size: 13, weight: .medium))
                        Text(label)
                            .font(.system(size: 12.5, weight: .medium))
                    }
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .padding(.leading, 9)
                    .padding(.trailing, 7)
                    .frame(height: 28)
                    .background(primaryHovered ? Color.primary.opacity(0.055) : Color.clear)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .onHover { primaryHovered = $0 }
                .help(target.map { "Preview \($0.title) live terminal in Details" } ?? "Preview live terminals in Details")
                .accessibilityLabel(target.map { "Terminal for \($0.title)" } ?? label)
                .accessibilityIdentifier("chat.terminal")

                Rectangle()
                    .fill(AppColor.outline.opacity(0.55))
                    .frame(width: 1, height: 14)

            }
            Menu {
                Button("Preview Live Output", systemImage: "sidebar.right", action: previewDocked)
                if let openInteractive {
                    Button("Open Interactive Terminal…", systemImage: "terminal", action: openInteractive)
                }
                Button("Pop Out Floating Window", systemImage: "pip.enter") {
                    openWindow(value: TerminalBrowserRequest(server: server, target: target, groupID: groupID, floating: true))
                }
                Divider()
                Button("All Fleet Terminals…", systemImage: "macwindow.on.rectangle") {
                    openWindow(value: TerminalBrowserRequest(server: server))
                }
            } label: {
                Image(systemName: groupID == nil ? "chevron.down" : "ellipsis.circle")
                    .font(.system(size: groupID == nil ? 9.5 : 14, weight: .semibold))
                    .foregroundStyle(menuHovered ? .primary : .secondary)
                    .frame(width: 24, height: 28)
                    .background(menuHovered ? Color.primary.opacity(0.055) : Color.clear)
                    .contentShape(Rectangle())
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .onHover { menuHovered = $0 }
            .help("Terminal options (Interactive Terminal, Floating Window, All Fleet Terminals)")
            .accessibilityLabel("Terminal options")
            .accessibilityIdentifier("chat.terminal.menu")
        }
        .frame(height: 28)
        .background(AppColor.raised, in: shape)
        .clipShape(shape)
        .overlay {
            shape.strokeBorder(anyHovered ? AppColor.outline : AppColor.outline.opacity(0.65), lineWidth: 1)
                .allowsHitTesting(false)
        }
        .fixedSize()
        .chromeProbe("chat_terminal")
    }
}


struct WorkspaceTerminals: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let request: TerminalBrowserRequest
    let docked: Bool
    @Environment(\.openWindow) private var openWindow
    @State private var windowLocation: TerminalBrowserRequest
    private var location: TerminalBrowserRequest { docked ? request : windowLocation }
    private var server: HerdrServer { location.server }
    private var selected: LiveTerminal? { location.target }
    @State private var terminals: [LiveTerminal] = []
    @State private var problem: String?
    @State private var loaded = false
    @State private var floating: Bool

    init(request: TerminalBrowserRequest, docked: Bool = false) {
        self.docked = docked
        self.request = request
        _windowLocation = State(initialValue: request)
        _floating = State(initialValue: request.floating)
    }

    private func navigate(to target: LiveTerminal?, on server: HerdrServer) {
        let next = TerminalBrowserRequest(id: request.id, server: server, target: target, groupID: request.groupID, floating: floating)
        if docked {
            guard store.inspectorTerminal?.id == request.id else { return }
            store.inspectorTerminal = next
        } else {
            windowLocation = next
        }
    }

    private var group: GroupChat? { store.groups.first { $0.id == request.groupID } }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                if selected != nil {
                    Button { navigate(to: nil, on: server) } label: { Image(systemName: "chevron.left") }
                        .buttonStyle(.appleIcon)
                        .help("All terminals")
                        .accessibilityLabel("All terminals")
                }
                Text(selected?.title ?? group.map { $0.name + " terminals" } ?? "Live terminals")
                    .font(.system(size: 14, weight: .semibold))
                    .lineLimit(1)
                Spacer(minLength: 4)
                // One server: no workspace picker; the server's name says where these terminals are.
                if !docked { Text(server.name).font(.callout).foregroundStyle(.secondary) }
                if docked {
                    Button {
                        openWindow(value: TerminalBrowserRequest(server: server, target: selected, groupID: request.groupID, floating: true))
                    } label: { Image(systemName: "pip.enter") }
                        .buttonStyle(.appleIcon)
                        .help("Open terminal in a floating window").accessibilityLabel("Open floating terminal window")
                    Button {
                        openWindow(value: TerminalBrowserRequest(server: server, target: selected, groupID: request.groupID))
                    } label: { Image(systemName: "macwindow.on.rectangle") }
                        .buttonStyle(.appleIcon)
                        .help("Open terminal preview in a window").accessibilityLabel("Open terminal preview in a window")
                    Button { store.inspectorTerminal = nil } label: { Image(systemName: "xmark") }
                        .buttonStyle(.appleIcon)
                        .help("Back to Details").accessibilityLabel("Back to Details")
                } else {
                    Button {
                        floating.toggle()
                    } label: {
                        Image(systemName: floating ? "pin.fill" : "pin")
                    }
                    .buttonStyle(.appleIcon(active: floating))
                    .help(floating ? "Stop floating above other windows" : "Float above other windows")
                    .accessibilityLabel("Float terminal window")
                    .accessibilityValue(floating ? "On" : "Off")
                    Button("Done") { dismiss() }
                        .buttonStyle(.appleSecondary)
                        .keyboardShortcut(.cancelAction)
                }
            }
            .padding(.horizontal, docked ? 10 : 16)
            .frame(height: 54)
            .windowDragStrip(probe: docked ? "details_header" : "terminals_header")

            Rectangle().fill(AppColor.separator).frame(height: 0.5)

            VStack(alignment: .leading, spacing: 10) {
                if let selected {
                    if let child = selected.id.child {
                        NativeThreadOutput(server: server, runtime: child.runtime, core: child.core, owner: child.owner, thread: child.thread, detail: selected.detail, readable: false) {
                            if docked { store.inspectorTerminal = nil } else { dismiss() }
                        }.id(selected.id)
                    } else {
                        TerminalOutput(server: server, target: selected).id(selected.id)
                    }
                } else {
                    if let problem { Text(problem).foregroundStyle(.secondary) }
                    if terminals.isEmpty {
                        if loaded { ContentUnavailableView("No live terminals", systemImage: "terminal") }
                        else if problem == nil { ProgressView("Reading sessions…") }
                    } else {
                        ScrollView {
                            VStack(alignment: .leading, spacing: 4) {
                                ForEach(terminals) { terminal in
                                    Button {
                                        navigate(to: terminal, on: server)
                                    } label: {
                                        HStack {
                                            Image(systemName: "terminal")
                                            VStack(alignment: .leading) {
                                                Text(terminal.title)
                                                Text(terminal.detail).font(.caption).foregroundStyle(.secondary)
                                            }
                                            Spacer()
                                            Image(systemName: "chevron.right").foregroundStyle(.secondary)
                                        }.padding(7).contentShape(Rectangle())
                                    }.buttonStyle(.plain).accessibilityLabel("Preview " + terminal.title)
                                }
                            }
                        }
                    }
                }
                if selected == nil { Spacer(minLength: 0) }
            }
            .padding(docked ? 10 : 16)
        }
        .background {
            if !docked {
                FloatingWindowLevel(floating: floating)
            }
        }
        .frame(minWidth: docked ? ChromeMetrics.infoWidth.min : 540,
               idealWidth: docked ? nil : 740,
               minHeight: docked ? 180 : 320)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(docked ? "inspector.terminal" : "workspace.terminals")
        .task(id: server.id + (selected == nil ? "-list" : "-preview")) {
            guard selected == nil else { return }
            if server == SampleWorkspace.server {
                terminals = store.bots.filter(SampleWorkspace.isCoordinator).flatMap { bot in
                    store.sidebarRoots(for: bot).flatMap { root in store.sessionRows(under: root, for: bot, includingFolded: true).compactMap(\.terminal) }
                }
                loaded = true
                return
            }
            while !Task.isCancelled {
                do {
                    let client = try store.herdrClient(for: server)
                    guard store.herdrServer(id: server.id) == server else { problem = "The workspace connection changed."; return }
                    let roster = try await client.workspace()
                    try Task.checkCancellation()
                    terminals = rows(roster)
                    loaded = true
                    problem = nil
                } catch {
                    guard !Task.isCancelled else { return }
                    problem = error.localizedDescription
                }
                do { try await Task.sleep(for: .seconds(4)) } catch { return }
            }
        }
    }

    private func rows(_ roster: HerdrClient.Workspace) -> [LiveTerminal] {
        let agents = roster.agents.filter(\.isLive)
        let byRef = Dictionary(agents.map { ($0.ref, $0) }, uniquingKeysWith: { a, _ in a })
        var names: [String: String] = [:]
        for bot in store.bots where bot.backend == .herdr && store.herdrServer(for: bot) == server {
            if let group {
                guard group.memberIDs.contains(bot.id) else { continue }
                for name in store.approvalAgentNames(for: bot, in: group) { names[name] = bot.name }
            } else {
                names[bot.herdrAgentName] = bot.name
            }
        }
        func displayName(_ agent: HerdrClient.Agent) -> String {
            guard let parent = agent.parent else { return names[agent.name] ?? agent.name }
            // Workspace scopes a helper's terminal name to its parent; its sidebar name omits that suffix.
            let suffix = "-" + parent.address
            guard agent.name.hasSuffix(suffix), agent.name.count > suffix.count else { return agent.name }
            return String(agent.name.dropLast(suffix.count))
        }
        var results = agents.compactMap { agent -> LiveTerminal? in
            if request.groupID != nil {
                var root = agent
                var seen = Set<HerdrClient.AgentRef>()
                while let parent = root.parent, let next = byRef[parent], seen.insert(parent).inserted { root = next }
                guard names[root.name] != nil else { return nil }
            }
            let parent = agent.parent.flatMap { byRef[$0] }
            let detail = [parent.map { "Helper of " + displayName($0) }, agent.status?.state, agent.template,
                          agent.hasTerminal ? nil : agent.transportLabel]
                .compactMap { $0 }.joined(separator: " · ")
            return LiveTerminal(agent: agent.ref, title: displayName(agent), detail: detail, core: roster.core)
        }
        let visibleOwners = Set(results.compactMap { terminal -> HerdrClient.AgentRef? in
            if case .agent(let ref) = terminal.id { return ref }
            return nil
        })
        var seenThreads = Set<LiveTerminal.Source>()
        for (parent, list) in store.herdrHelpers where list.core == roster.core && visibleOwners.contains(list.parent) {
            guard let bot = store.bots.first(where: { $0.id == parent.botID }),
                  store.herdrServer(for: bot) == server else { continue }
            for thread in list.nativeThreads where thread.state == "working" {
                let entry = LiveTerminal(thread: thread, owner: list.parent, core: list.core)
                if seenThreads.insert(entry.id).inserted { results.append(entry) }
            }
        }
        return results.sorted { $0.title.localizedStandardCompare($1.title) == .orderedAscending }
    }
}

private struct FloatingWindowLevel: NSViewRepresentable {
    let floating: Bool

    func makeNSView(context: Context) -> LevelView {
        let view = LevelView()
        view.floating = floating
        return view
    }

    func updateNSView(_ view: LevelView, context: Context) {
        view.floating = floating
        view.apply()
    }

    final class LevelView: NSView {
        var floating = false
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            apply()
        }
        func apply() {
            guard let window else { return }
            let target: NSWindow.Level = floating ? .floating : .normal
            if window.level != target { window.level = target }
            if floating {
                window.collectionBehavior.insert(.fullScreenAuxiliary)
            } else {
                window.collectionBehavior.remove(.fullScreenAuxiliary)
            }
        }
    }
}

struct TerminalOutput: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let target: LiveTerminal
    private struct Mirror { let url: URL; let token: String; let ref: HerdrClient.AgentRef; let core: String? }
    @State private var mirror: Mirror?
    @State private var structured: StructuredSession?
    @State private var output: String?
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let problem { Text(problem).font(.callout).foregroundStyle(.secondary) }
            if let structured {
                StructuredSessionActivity(server: server, session: structured)
            } else if let mirror {
                TerminalMirror(url: mirror.url, token: mirror.token, agent: mirror.ref, core: mirror.core) { problem = $0 }
            } else if let output {
                TerminalTextGrid(output: output, readable: false)
            } else if problem == nil { ProgressView("Connecting…") }
        }.task {
            mirror = nil
            structured = nil
            problem = nil
            while !Task.isCancelled {
                do {
                    guard store.herdrServer(id: server.id) == server else {
                        problem = "The workspace connection changed."
                        return
                    }
                    guard case .agent(let ref) = target.id else { return }
                    let client = try store.herdrClient(for: server)
                    let roster = try await client.workspace()
                    try Task.checkCancellation()
                    guard (target.core == nil || roster.core == target.core), let agent = roster.agents.first(where: { $0.ref == ref && $0.isLive }) else {
                        problem = "This terminal session has ended."
                        return
                    }
                    guard agent.hasTerminal else {
                        problem = nil
                        structured = StructuredSession(agent: agent, core: roster.core)
                        return
                    }
                    if roster.terminalPreview == true {
                        let url = try await client.connectedBaseURL().appendingPathComponent("terminal-preview")
                        try Task.checkCancellation()
                        mirror = Mirror(url: url, token: client.token, ref: ref, core: roster.core)
                        return
                    }
                    let text = try await client.screen(of: ref)
                    try Task.checkCancellation()
                    output = text
                    problem = nil
                } catch {
                    guard !Task.isCancelled else { return }
                    problem = error.localizedDescription
                }
                do { try await Task.sleep(for: .seconds(2)) } catch { return }
            }
        }
    }
}

import SwiftUI

private struct NoteProject: Decodable, Identifiable {
    let id: Int
    let name: String
}

private struct NoteRow: Decodable, Identifiable {
    let note, revision, proposal: Int?
    let title: String
    let snippet, authorName, state: String?
    var id: String { proposal.map { "proposal-\($0)" } ?? "note-\(note ?? 0)" }
    var caption: String {
        if let note, let revision { return "Note #\(note) · Revision \(revision)" }
        return [proposal.map { "Proposal #\($0)" }, authorName, state?.capitalized].compactMap { $0 }.joined(separator: " · ")
    }
}

private struct NoteProvenance: Decodable {
    let system, recordId: String
    let sourceProject, revision: String?
    let createdMs, updatedMs: Int64?
    let links, attachmentSha256: [String]

    var details: String {
        var lines = ["Source system: " + system, "Record ID: " + recordId]
        if let sourceProject { lines.append("Source project: " + sourceProject) }
        if let revision { lines.append("Source revision: " + revision) }
        if let createdMs { lines.append("Created (Unix ms): \(createdMs)") }
        if let updatedMs { lines.append("Updated (Unix ms): \(updatedMs)") }
        lines += links.map { "Link: " + $0 }
        lines += attachmentSha256.map { "Attachment SHA-256: " + $0 }
        return lines.joined(separator: "\n")
    }
}

private struct NoteContent: Decodable {
    let provenance: NoteProvenance?
    let body, source, authorName, approvedBy, state: String?
    let note, base, revision, proposal: Int?

    var reviewSummary: String? {
        guard let proposal, let state, state != "pending" else { return nil }
        let label = "Proposal #\(proposal) · \(state.capitalized)"
        guard let note, let revision else { return label }
        return "\(label) · Note #\(note) · Revision \(revision)"
    }
}

struct ProjectNoteLibrary: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let server: HerdrServer
    @State private var projects: [NoteProject]?
    @State private var project: Int?
    @State private var error: String?
    @State private var retry = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Second Brain").font(WorkspaceType.title).accessibilityAddTraits(.isHeader)
                    Text("Project notes").font(WorkspaceType.detail).foregroundStyle(AppColor.secondaryText)
                }
                Spacer()
                Button("Done") { dismiss() }.buttonStyle(.appleSecondary).keyboardShortcut(.cancelAction)
            }
            if let error {
                Text(error).foregroundStyle(AppColor.failure).textSelection(.enabled)
                Button("Retry") { retry += 1 }
            } else if let projects {
                if projects.isEmpty {
                    WorkspaceStatus(title: "No projects available.", symbol: "folder")
                } else {
                    Picker("Project", selection: $project) {
                        ForEach(projects) { Text($0.name).tag(Optional($0.id)) }
                    }
                    if let project {
                        ProjectNoteList(server: server, project: project).id(project)
                    }
                }
            } else { WorkspaceStatus(title: "Loading projects…") }
            Spacer(minLength: 0)
        }
        .padding().frame(minWidth: 620, idealWidth: 820, minHeight: 460, idealHeight: 620)
        .background(AppColor.panel)
        .task(id: retry) {
            error = nil
            do {
                let rows: [NoteProject] = try await store.herdrClient(for: server).get("/api/library/note-projects")
                try Task.checkCancellation()
                projects = rows
                project = rows.first?.id
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }
}

private struct ProjectNoteList: View {
    private enum Section: Hashable {
        case notes, pending, reviewed, stats
    }

    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let project: Int
    @State private var section = Section.notes
    @State private var query = ""
    @State private var retry = 0
    @State private var rows: [NoteRow]?
    @State private var selected: NoteRow?
    @State private var problem: String?
    @FocusState private var searchFocused: Bool

    private var path: String { "/api/projects/\(project)" }
    private var searchPath: String? {
        switch section {
        case .pending: return path + "/note-proposals"
        case .reviewed: return path + "/note-proposals?reviewed=true"
        case .stats: return nil
        case .notes: break
        }
        var components = URLComponents()
        components.queryItems = [URLQueryItem(name: "q", value: query)]
        return path + "/notes?" + (components.percentEncodedQuery ?? "").replacingOccurrences(of: "+", with: "%2B")
    }

    private var emptyMessage: String {
        switch section {
        case .notes: "No matching notes."
        case .pending: "No proposals to review."
        case .reviewed: "No reviewed proposals."
        case .stats: ""
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Picker("View", selection: $section) {
                Text("Approved notes").tag(Section.notes)
                Text("Review proposals").tag(Section.pending)
                Text("Reviewed proposals").tag(Section.reviewed)
                Text("Stats & Activity").tag(Section.stats)
            }.pickerStyle(.segmented)
            if section == .stats {
                ProjectNoteStatsView(server: server, project: project) { noteId, title in
                    selected = NoteRow(
                        note: noteId,
                        revision: nil,
                        proposal: nil,
                        title: title,
                        snippet: nil,
                        authorName: nil,
                        state: nil
                    )
                }
            } else {
                if section == .notes {
                    TextField("Search approved notes or enter a note ID", text: $query)
                        .focused($searchFocused).accessibilityLabel("Search approved notes")
                        .onCommand(Selector(("performTextFinderAction:"))) { searchFocused = true }
                }
                if let problem {
                    Text(problem).foregroundStyle(AppColor.failure).textSelection(.enabled)
                    Button("Retry") { retry += 1 }
                } else if let rows {
                    if rows.isEmpty {
                        WorkspaceStatus(title: emptyMessage, symbol: section == .notes ? "doc.text.magnifyingglass" : "tray")
                    } else {
                        List(rows) { row in
                            Button { selected = row } label: {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(row.title).font(WorkspaceType.heading)
                                    Text(row.caption).font(.callout).foregroundStyle(AppColor.secondaryText)
                                    if let snippet = row.snippet { Text(snippet).font(WorkspaceType.detail).lineLimit(2) }
                                }
                                .multilineTextAlignment(.leading)
                                .padding(.vertical, 6)
                                .frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                            }.buttonStyle(.plain)
                            .listRowBackground(AppColor.raised)
                        }
                        .listStyle(.plain)
                        .scrollContentBackground(.hidden)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10))
                    }
                } else { WorkspaceStatus(title: "Loading…") }
            }
        }
        .task(id: "\(retry)/\(searchPath ?? "stats")") {
            guard let searchPath else { return }
            problem = nil
            rows = nil
            do {
                if section == .notes && !query.isEmpty { try await Task.sleep(for: .milliseconds(200)) }
                let loaded: [NoteRow] = try await store.herdrClient(for: server).get(searchPath)
                try Task.checkCancellation()
                rows = loaded
            } catch { if !Task.isCancelled { problem = error.localizedDescription } }
        }
        .sheet(item: $selected) { row in
            ProjectNoteReader(server: server, project: project, row: row) { retry += 1 }
        }
    }
}

private struct ProjectNoteReader: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let server: HerdrServer
    let project: Int
    let row: NoteRow
    let reviewed: () -> Void
    @State private var content: NoteContent?
    @State private var error: String?
    @State private var decisionProblem: String?
    @State private var deciding = false
    @State private var retry = 0

    private var path: String {
        let root = "/api/projects/\(project)"
        if let id = row.proposal { return root + "/note-proposals/\(id)" }
        if let revision = row.revision { return root + "/notes/\(row.note ?? 0)?revision=\(revision)" }
        return root + "/notes/\(row.note ?? 0)"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(row.title).font(WorkspaceType.title).accessibilityAddTraits(.isHeader)
                Spacer()
                Button("Done") { dismiss() }.buttonStyle(.appleSecondary).keyboardShortcut(.cancelAction)
            }
            if let error {
                Text(error).foregroundStyle(AppColor.failure).textSelection(.enabled)
                Button("Reload") { retry += 1 }
            } else if let summary = content?.reviewSummary {
                Text(summary).textSelection(.enabled)
            } else if let content, let author = content.authorName, let body = content.body, let source = content.source {
                Text(author + " · " + (content.approvedBy.map { "Approved by " + $0 } ?? "Private proposal"))
                if let note = content.note, let revision = content.revision ?? content.base {
                    Text("Note #\(note) · Revision \(revision)").font(.caption)
                }
                ScrollView {
                    Text(verbatim: body)
                        .font(.system(size: ReadingMetrics.typeSize)).lineSpacing(3)
                        .textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                        .modifier(ReadingInset()).padding(.vertical, 14)
                }
                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10))
                Text("Source: \(source)").textSelection(.enabled)
                if let provenance = content.provenance {
                    DisclosureGroup("Source record details") {
                        ScrollView { Text(verbatim: provenance.details).textSelection(.enabled) }
                            .frame(maxHeight: 140)
                    }
                }
                if row.proposal != nil {
                    if let decisionProblem { Text(decisionProblem).textSelection(.enabled) }
                    HStack {
                        Button("Approve for project") { decide(true) }
                        Button("Decline proposal") { decide(false) }
                    }.disabled(deciding)
                }
            } else { WorkspaceStatus(title: "Opening…") }
        }
        .padding().frame(minWidth: 460, idealWidth: 620, minHeight: 320, idealHeight: 460)
        .background(AppColor.panel)
        .task(id: retry) {
            error = nil
            content = nil
            do {
                let loaded: NoteContent = try await store.herdrClient(for: server).get(path)
                try Task.checkCancellation()
                content = loaded
                if loaded.reviewSummary != nil { reviewed() }
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }

    private func decide(_ approve: Bool) {
        guard !deciding else { return }
        deciding = true
        decisionProblem = nil
        Task {
            defer { deciding = false }
            do {
                let receipt: NoteContent = try await store.herdrClient(for: server).post(path, ["approve": approve])
                content = receipt
                reviewed()
            } catch {
                decisionProblem = error.localizedDescription
                retry += 1
            }
        }
    }
}

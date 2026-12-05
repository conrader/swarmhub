import SwiftUI

private struct NoteProject: Decodable, Identifiable {
    let id: Int
    let name: String
}

private struct NoteRow: Decodable, Identifiable {
    let note, revision, proposal: Int?
    let title: String
    let snippet, author_name: String?
    var id: String { proposal.map { "proposal-\($0)" } ?? "note-\(note ?? 0)" }
    var caption: String {
        if let note, let revision { return "Note #\(note) · Revision \(revision)" }
        return author_name ?? ""
    }
}

private struct NoteProvenance: Decodable {
    let system, record_id: String
    let source_project, revision: String?
    let created_ms, updated_ms: Int64?
    let links, attachment_sha256: [String]

    var details: String {
        var lines = ["Source system: " + system, "Record ID: " + record_id]
        if let source_project { lines.append("Source project: " + source_project) }
        if let revision { lines.append("Source revision: " + revision) }
        if let created_ms { lines.append("Created (Unix ms): \(created_ms)") }
        if let updated_ms { lines.append("Updated (Unix ms): \(updated_ms)") }
        lines += links.map { "Link: " + $0 }
        lines += attachment_sha256.map { "Attachment SHA-256: " + $0 }
        return lines.joined(separator: "\n")
    }
}

private struct NoteContent: Decodable {
    let provenance: NoteProvenance?
    let title, body, source, author_name: String
    let approved_by: String?
    let note, base, revision: Int?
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
                Text("Project notes").font(.headline)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let error {
                Text(error).textSelection(.enabled)
                Button("Retry") { retry += 1 }
            } else if let projects {
                if projects.isEmpty {
                    Text("No projects available.").foregroundStyle(.secondary)
                } else {
                    Picker("Project", selection: $project) {
                        ForEach(projects) { Text($0.name).tag(Optional($0.id)) }
                    }
                    if let project {
                        ProjectNoteList(server: server, project: project).id(project)
                    }
                }
            } else { ProgressView("Loading projects…") }
            Spacer(minLength: 0)
        }
        .padding().frame(minWidth: 480, idealWidth: 640, minHeight: 360, idealHeight: 480)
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
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let project: Int
    @State private var pending = false
    @State private var query = ""
    @State private var retry = 0
    @State private var rows: [NoteRow]?
    @State private var selected: NoteRow?
    @State private var problem: String?
    @FocusState private var searchFocused: Bool

    private var path: String { "/api/projects/\(project)" }
    private var searchPath: String {
        if pending { return path + "/note-proposals" }
        var components = URLComponents()
        components.queryItems = [URLQueryItem(name: "q", value: query)]
        return path + "/notes?" + (components.percentEncodedQuery ?? "").replacingOccurrences(of: "+", with: "%2B")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Picker("View", selection: $pending) {
                Text("Approved notes").tag(false)
                Text("Review proposals").tag(true)
            }.pickerStyle(.segmented)
            if !pending {
                TextField("Search approved notes or enter a note ID", text: $query)
                    .focused($searchFocused).accessibilityLabel("Search approved notes")
                    .onCommand(Selector(("performTextFinderAction:"))) { searchFocused = true }
            }
            if let problem {
                Text(problem).textSelection(.enabled)
                Button("Retry") { retry += 1 }
            } else if let rows {
                if rows.isEmpty {
                    Text(pending ? "No proposals to review." : "No matching notes.").foregroundStyle(.secondary)
                } else {
                    List(rows) { row in
                        Button { selected = row } label: {
                            VStack(alignment: .leading, spacing: 3) {
                                Text(row.title).font(.headline)
                                Text(row.caption).font(.caption).foregroundStyle(.secondary)
                                if let snippet = row.snippet { Text(snippet).lineLimit(2) }
                            }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                        }.buttonStyle(.plain)
                    }
                }
            } else { ProgressView("Loading…") }
        }
        .task(id: "\(retry)/\(searchPath)") {
            problem = nil
            rows = nil
            do {
                if !pending && !query.isEmpty { try await Task.sleep(for: .milliseconds(200)) }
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
    @State private var deciding = false
    @State private var retry = 0

    private var path: String {
        let root = "/api/projects/\(project)"
        if let id = row.proposal { return root + "/note-proposals/\(id)" }
        return root + "/notes/\(row.note ?? 0)?revision=\(row.revision ?? 0)"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(row.title).font(.headline)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let error {
                Text(error).textSelection(.enabled)
                Button("Reload") { retry += 1 }
            } else if let content {
                Text(content.author_name + " · " + (content.approved_by.map { "Approved by " + $0 } ?? "Private proposal"))
                if let note = content.note, let revision = content.revision ?? content.base {
                    Text("Note #\(note) · Revision \(revision)").font(.caption)
                }
                ScrollView {
                    Text(verbatim: content.body).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                }
                Text("Source: \(content.source)").textSelection(.enabled)
                if let provenance = content.provenance {
                    DisclosureGroup("Source record details") {
                        ScrollView { Text(verbatim: provenance.details).textSelection(.enabled) }
                            .frame(maxHeight: 140)
                    }
                }
                if row.proposal != nil {
                    HStack {
                        Button("Approve for project") { decide(true) }
                        Button("Decline proposal") { decide(false) }
                    }.disabled(deciding)
                }
            } else { ProgressView("Opening…") }
        }
        .padding().frame(minWidth: 460, idealWidth: 620, minHeight: 320, idealHeight: 460)
        .task(id: retry) {
            error = nil
            content = nil
            do {
                let loaded: NoteContent = try await store.herdrClient(for: server).get(path)
                try Task.checkCancellation()
                content = loaded
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }

    private func decide(_ approve: Bool) {
        struct Receipt: Decodable { let state: String }
        guard !deciding else { return }
        deciding = true
        Task {
            defer { deciding = false }
            do {
                let _: Receipt = try await store.herdrClient(for: server).post(path, ["approve": approve])
                reviewed()
                dismiss()
            } catch { self.error = error.localizedDescription }
        }
    }
}

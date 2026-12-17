import SwiftUI

struct PublishedBriefCard: View {
    @Environment(\.timeZone) private var timeZone
    let title: String
    let excerpt: String
    let revision: Int?
    let routineAt: Date?
    let open: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: title + " · Published Page").font(.headline)
                Spacer(minLength: 4)
                if let routineAt {
                    let time = routineAt.formatted(Date.FormatStyle(date: .omitted, time: .shortened, timeZone: timeZone))
                    Text("Routine · \(time)").font(.caption.monospaced()).foregroundStyle(.secondary)
                }
            }
            let lines = excerpt.split(whereSeparator: \.isNewline).filter { !$0.allSatisfy(\.isWhitespace) }
            let summary = lines.first.map { SidebarFragment.plain(String($0)) == title } == true ? lines.dropFirst() : lines[...]
            if !summary.isEmpty {
                ProseBlock(text: summary.prefix(3).joined(separator: "\n"))
                    .environment(\.transcriptRow, nil)
            }
            HStack {
                Button("Open Page", action: open).accessibilityLabel("Open " + title)
                if let revision { Text("Revision \(revision)").font(.caption).foregroundStyle(.secondary) }
            }
        }
        .padding(12).frame(maxWidth: .infinity, alignment: .leading)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 8))
        .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(AppColor.separator) }
        .accessibilityElement(children: .contain).accessibilityIdentifier("page.preview")
    }
}

struct WorkspacePageReader: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let link: WorkspacePageLink
    @State private var page: HerdrClient.PublishedPage?
    @State private var error: String?
    @State private var retry = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                VStack(alignment: .leading) {
                    Text(page?.title ?? link.title).font(.headline)
                    if let revision = link.revision { Text("Revision \(revision)").font(.caption).foregroundStyle(.secondary) }
                }
                Spacer()
                if let page {
                    CopyButton(text: page.markdown, subject: page.title, iconOnly: false)
                }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let page {
                ScrollView { ProseBlock(text: page.markdown).frame(maxWidth: .infinity, alignment: .leading).textSelection(.enabled) }
            } else if let error {
                Text(error).foregroundStyle(AppColor.caution).textSelection(.enabled)
                Button("Retry") { retry += 1 }
            } else { ProgressView("Opening Page…") }
            Spacer(minLength: 0)
        }.padding().frame(minWidth: 480, idealWidth: 640, minHeight: 360, idealHeight: 480).background(AppColor.panel)
        .task(id: retry) {
            error = nil
            do {
                if link.serverID == SampleWorkspace.server.id,
                   let match = store.sampleBriefs.first(where: { $0.pageID == link.pageID && (link.revision == nil || link.revision == $0.revision) }),
                   let body = match.excerpt {
                    page = .init(title: match.title, markdown: body)
                    return
                }
                guard let server = store.herdrServer(id: link.serverID) else {
                    throw BackendError.unavailable("The workspace that published this Page is no longer configured.")
                }
                let result = try await store.herdrClient(for: server).publishedPage(id: link.pageID, revision: link.revision)
                try Task.checkCancellation()
                page = result
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }
}

struct WorkspacePageLibrary: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    @State var serverID: String
    @State var query: String
    @State private var page: WorkspacePageLink?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Published Pages").font(.headline)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            // One server: THE server's Pages; the sample workspace, while its bots show, is the only other choice.
            if store.bots.contains(where: { $0.sampleProfile != nil && !$0.isHidden }) {
                Picker("Workspace", selection: $serverID) {
                    Text(SampleWorkspace.server.name).tag(SampleWorkspace.server.id)
                    Text(store.theHerdrServer.name).tag(store.theHerdrServer.id)
                }
            }
            TextField("Search Pages in this workspace", text: $query)
            if serverID == SampleWorkspace.server.id {
                if let brief = store.sampleBriefs.first, let id = brief.pageID,
                   brief.matchesPage(query.trimmingCharacters(in: .whitespacesAndNewlines)) {
                    Button(brief.title) { page = .init(serverID: serverID, pageID: id, revision: brief.revision, title: brief.title) }
                } else { Text("No matching Pages.") }
            } else if let server = store.herdrServer(id: serverID) {
                let term = query.trimmingCharacters(in: .whitespacesAndNewlines)
                WorkspacePageList(server: server, term: term) { summary in
                    page = .init(serverID: server.id, pageID: summary.id, revision: nil, title: summary.title)
                }.id(server.id).id(term)
            } else { Text("Choose a workspace to see its Pages.") }
            Spacer(minLength: 0)
        }.padding().frame(width: 520, height: 400).background(AppColor.panel)
        .sheet(item: $page) { WorkspacePageReader(link: $0) }
    }
}

private struct WorkspacePageList: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let term: String
    let open: (HerdrClient.PageSummary) -> Void
    @State private var results: [HerdrClient.PageSummary]?
    @State private var error: String?
    @State private var retry = 0

    var body: some View {
        Group {
            if let error {
                Text(error).foregroundStyle(AppColor.caution).textSelection(.enabled)
                Button("Retry") { retry += 1 }
            } else if let results {
                if results.isEmpty { Text(term.isEmpty ? "No Pages published in this workspace." : "No matching Pages.").foregroundStyle(.secondary) }
                else {
                    List(results) { item in
                        Button { open(item) } label: {
                            Label(item.title, systemImage: item.pinned == true ? "pin" : "doc.richtext")
                                .frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                        }.buttonStyle(.plain)
                    }.scrollContentBackground(.hidden)
                }
            } else { ProgressView("Loading Pages…") }
        }.task(id: retry) {
            error = nil
            do {
                if !term.isEmpty { try await Task.sleep(for: .milliseconds(200)) }
                let response = try await store.herdrClient(for: server).workspacePages(matching: term)
                try Task.checkCancellation()
                results = response
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }
}

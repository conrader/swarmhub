import SwiftUI
import Quartz

struct HerdrReplyFiles: View {
    let messageID: UUID
    let results: HerdrReplyResults
    var localMedia: [ReplyMediaLink] = []

    var body: some View {
        let attachments = results.items.filter { $0.kind == .file }.map {
            ReplyAttachment($0, messageID: messageID, serverID: results.serverID)
        } + localMedia.filter { results.publication(forLink: $0.url) == nil }.map {
            ReplyAttachment($0.url, messageID: messageID)
        }
        VStack(alignment: .leading, spacing: 8) {
            if !attachments.isEmpty {
                StoreAware { relay in
                    ChatReplyAttachmentCards(store: relay.store, attachments: attachments)
                }
            }
            ForEach(results.items.filter { $0.kind != .file }) { item in
                switch item.kind {
                case .memory:
                    HerdrMemoryProposalCard(serverID: results.serverID, journalID: item.id)
                case .emailDraft:
                    HerdrEmailDraftCardView(
                        serverID: results.serverID,
                        journalID: Int64(item.id),
                        session: item.emailSession,
                        initialState: item.emailState.flatMap(HerdrEmailDraft.State.init(rawValue:))
                    )
                case .page, .file:
                    PublishedPageRow(serverID: results.serverID, item: item)
                }
            }
        }
        .id(results.serverID)
    }
}

struct ChatReplyAttachmentCards: View {
    let store: AppStore
    let attachments: [ReplyAttachment]

    var body: some View {
        let groups = ChatAttachmentGroups(attachments)
        VStack(alignment: .leading, spacing: 8) {
            ChatPhotoGallery(store: store, images: groups.images)
            ForEach(groups.videos) { video in
                ChatVideoAttachmentCard(store: store, attachment: video)
            }
            ForEach(groups.files) { file in
                ChatFileAttachmentCard(store: store, attachment: file)
            }
        }
    }
}

private struct HerdrMemoryProposalCard: View {
    let serverID: String
    let journalID: Int

    var body: some View {
        StoreAware { relay in
            HerdrMemoryProposalCardBody(store: relay.store, serverID: serverID, journalID: journalID)
        }
    }
}

private struct HerdrMemoryProposalCardBody: View {
    let store: AppStore
    let serverID: String
    let journalID: Int
    @State private var proposal: HerdrClient.MemoryProposal?
    @State private var draft = ""
    @State private var loading = true
    @State private var acting = false
    @State private var statusText: String?
    @State private var error: String?
    @State private var reloadToken = 0
    @FocusState private var editorFocused: Bool

    private var server: HerdrServer? { store.herdrServer(id: serverID) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if loading {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text("Loading memory suggestion…").font(.caption).foregroundStyle(.secondary)
                }
            } else if let proposal {
                switch proposal.state {
                case "saved":
                    Label(
                        proposal.profile.map { "Saved to \($0.name)’s standing instructions" } ?? "Saved to standing instructions",
                        systemImage: "checkmark.circle.fill"
                    )
                    .font(.callout.weight(.medium)).foregroundStyle(.green)
                case "dismissed":
                    Label("Memory suggestion dismissed", systemImage: "xmark.circle")
                        .font(.caption).foregroundStyle(.secondary)
                default:
                    HStack(spacing: 6) {
                        Image(systemName: "sparkles").foregroundStyle(Color.accentColor)
                        Text("Memory suggestion").font(.callout.weight(.semibold))
                        if let profile = proposal.profile {
                            Text(profile.name)
                                .font(.caption2.weight(.medium))
                                .padding(.horizontal, 6).padding(.vertical, 2)
                                .background(AppColor.separator.opacity(0.45), in: Capsule())
                                .foregroundStyle(.secondary)
                        }
                        Spacer(minLength: 0)
                        if let remaining = proposal.profile?.remainingBytes {
                            Text("\(draft.utf8.count) / \(min(512, remaining)) B")
                                .font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                    ZStack(alignment: .topLeading) {
                        Text(draft.isEmpty ? "Standing instruction to remember" : draft + "\n")
                            .font(.callout)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.horizontal, 11)
                            .padding(.vertical, 8)
                            .fixedSize(horizontal: false, vertical: true)
                            .hidden()
                        TextEditor(text: $draft)
                            .focused($editorFocused)
                            .font(.callout)
                            .scrollContentBackground(.hidden)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 6)
                            .disabled(acting)
                            .opacity(acting ? 0.55 : 1)
                            .accessibilityLabel("Standing instruction to remember")
                        if draft.isEmpty {
                            Text("Standing instruction to remember")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 11)
                                .padding(.vertical, 8)
                                .allowsHitTesting(false)
                        }
                    }
                    .frame(minHeight: 72, maxHeight: 180, alignment: .topLeading)
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .editorOutline(focused: editorFocused, corner: 8)
                    if let error {
                        Text(error).font(.caption).foregroundStyle(AppColor.caution)
                    }
                    HStack(spacing: 8) {
                        Button {
                            Task { await saveProposal() }
                        } label: {
                            if acting { ProgressView().controlSize(.small) }
                            else { Text("Save to instructions") }
                        }
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(acting || proposal.profile == nil || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        Button("Dismiss") {
                            Task { await dismissProposal() }
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(acting)
                        if proposal.profile == nil {
                            Text("Waiting for agent profile…").font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            } else if let statusText {
                Text(statusText).font(.caption).foregroundStyle(.secondary)
            } else if let error {
                HStack(spacing: 8) {
                    Text(error).font(.caption).foregroundStyle(.secondary)
                    Button("Retry") { reloadToken += 1 }.controlSize(.small)
                }
            }
        }
        .padding(10)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(AppColor.separator, lineWidth: 1))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("chat.memoryProposal")
        .task(id: reloadToken) {
            await loadProposal()
        }
    }

    private func loadProposal() async {
        loading = true
        error = nil
        statusText = nil
        defer { loading = false }
        guard let server else {
            statusText = "Memory suggestion (server unavailable)."
            return
        }
        do {
            let client = try store.herdrClient(for: server)
            let loaded = try await client.memoryProposal(messageID: journalID)
            proposal = loaded
            if let text = loaded.text, draft.isEmpty { draft = text }
        } catch HerdrClient.Failure.http(404, _) {
            statusText = "Update this workspace server to review memory suggestions inline."
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func saveProposal() async {
        guard let server, let profileID = proposal?.profile?.id else { return }
        let cleaned = draft.replacingOccurrences(of: "\n", with: " ").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleaned.isEmpty else { return }
        acting = true
        error = nil
        defer { acting = false }
        do {
            let client = try store.herdrClient(for: server)
            try await client.saveMemoryProposal(messageID: journalID, profileID: profileID, text: cleaned)
            proposal = HerdrClient.MemoryProposal(text: nil, state: "saved", profile: proposal?.profile)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func dismissProposal() async {
        guard let server else { return }
        acting = true
        error = nil
        defer { acting = false }
        do {
            let client = try store.herdrClient(for: server)
            try await client.dismissMemoryProposal(messageID: journalID)
            proposal = HerdrClient.MemoryProposal(text: nil, state: "dismissed", profile: proposal?.profile)
        } catch {
            self.error = error.localizedDescription
        }
    }
}

final class PublishedLocalFile: Sendable {
    let url: URL
    private let ownsDirectory: Bool

    init(cachedURL: URL) {
        self.url = cachedURL
        self.ownsDirectory = false
    }

    init(data: Data, title: String) throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        let name = (title as NSString).lastPathComponent
        url = directory.appendingPathComponent(name.isEmpty || name.hasPrefix(".") || name == "/" ? "Published file" : name)
        ownsDirectory = true
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        do { try data.write(to: url, options: .atomic) }
        catch { try? FileManager.default.removeItem(at: directory); throw error }
    }

    init(copying source: URL, title: String) throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        url = directory.appendingPathComponent(title)
        ownsDirectory = true
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        do { try FileManager.default.copyItem(at: source, to: url) }
        catch {
            try? FileManager.default.removeItem(at: directory)
            throw error
        }
    }

    deinit {
        if ownsDirectory {
            try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
        }
    }
}

private struct PublishedPageRow: View {
    let serverID: String
    let item: HerdrPublishedResult
    @State private var showing = false

    var body: some View {
        Group {
            if let excerpt = item.excerpt {
                PublishedBriefCard(title: item.title, excerpt: excerpt, revision: item.revision, routineAt: item.routineAt) { showing = true }
            } else {
                Button { showing = true } label: {
                    Label("Open " + item.title, systemImage: "doc.richtext").lineLimit(1).help(item.title)
                }
            }
        }
        .sheet(isPresented: $showing) {
            if let id = item.pageID {
                WorkspacePageReader(link: .init(serverID: serverID, pageID: id, revision: item.revision, title: item.title))
            }
        }
    }
}

struct HerdrResultSheet: View {
    /// A file the reply published, or one it only linked to in its bot's own folder on the server.
    enum Source {
        case published(messageID: UUID, serverID: String, item: HerdrPublishedResult)
        case linked(LinkedBotFile)
    }

    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    let source: Source
    let preview: PublishedLocalFile?
    @State private var downloaded: PublishedLocalFile?
    @State private var videoSource: ChatVideoSource?
    @State private var textPreview: TextFilePreviewState = .pending
    let imagePreview: URL?
    @State private var originalAction: OriginalAction?

    private enum OriginalAction { case open, save }

    private var publishedKind: ChatMediaKind? {
        guard case .published(_, _, let item) = source else { return nil }
        return ChatMediaKind(filename: item.title)
    }
    private var file: URL? { (preview ?? downloaded)?.url }
    private var canFetchOriginal: Bool {
        if case .linked(let video) = videoSource {
            return video.length <= HerdrClient.TaskFile.maxBytes
        }
        return file != nil || publishedKind == .video
    }
    @State private var error: String?

    init(messageID: UUID, serverID: String, item: HerdrPublishedResult, preview: PublishedLocalFile?, imagePreview: URL? = nil) {
        source = .published(messageID: messageID, serverID: serverID, item: item)
        self.preview = preview
        self.imagePreview = imagePreview
    }

    init(linked: LinkedBotFile, preview: PublishedLocalFile?, video: LinkedVideo? = nil) {
        source = .linked(linked)
        _videoSource = State(initialValue: video.map(ChatVideoSource.linked))
        self.preview = preview
        imagePreview = nil
    }

    private var title: String {
        switch source {
        case .published(_, _, let item): item.title
        case .linked(let linked): linked.name
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(title).font(.headline).lineLimit(1)
                Spacer()
                if case .text(let content) = textPreview {
                    CopyButton(text: content.text, subject: title, iconOnly: false)
                }
                if canFetchOriginal, PublishedFileOpening.canOpenExternally(filename: title) {
                    Button("Open in Default App") { withOriginal(.open) }
                        .disabled(originalAction != nil)
                        .help("Opens a copy of \(title) in the app macOS uses for this kind of file")
                }
                if canFetchOriginal {
                    Button("Save a copy…") { withOriginal(.save) }.disabled(originalAction != nil)
                }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let error { Text(error).foregroundStyle(AppColor.caution).textSelection(.enabled) }
            if let videoSource {
                ChatVideo(source: videoSource).frame(minHeight: 300, idealHeight: 440)
            } else if let file {
                switch textPreview {
                case .text(let content):
                    TextFilePreviewBody(content: content)
                case .nonText:
                    HerdrFilePreview(url: file)
                case .pending:
                    ProgressView("Opening…")
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else if let imagePreview {
                PreparedImage(source: .file(imagePreview), bounds: CGSize(width: 720, height: 440))
                if error == nil { ProgressView("Loading full-resolution image…").controlSize(.small) }
            } else if error == nil {
                ProgressView("Opening…")
            }
            if originalAction != nil { ProgressView("Downloading original…").controlSize(.small) }
            if videoSource == nil && file == nil {
                Spacer(minLength: 0)
            }
        }.padding().frame(minWidth: 480, idealWidth: 700, minHeight: 360, idealHeight: 520)
        .task { await loadPreview() }
        .task(id: file) {
            guard let file else {
                textPreview = .pending
                return
            }
            if publishedKind != nil {
                textPreview = .nonText
                return
            }
            textPreview = .pending
            let name = title
            let loaded = await Task.detached(priority: .userInitiated) {
                TextFilePreview.load(from: file, filename: name)
            }.value
            guard !Task.isCancelled else { return }
            textPreview = loaded.map { .text($0) } ?? .nonText
        }
        .task(id: originalAction) {
            guard let action = originalAction else { return }
            error = nil
            await loadOriginal()
            if !Task.isCancelled, let file { perform(action, on: file) }
            originalAction = nil
        }
    }

    private func loadPreview() async {
        guard videoSource == nil else { return }
        guard file == nil, publishedKind == .video, case .published(_, let serverID, let item) = source else {
            await loadOriginal()
            return
        }
        do {
            let resolved = try await store.publishedVideoSource(item, serverID: serverID)
            try Task.checkCancellation()
            videoSource = resolved
            if case .url(let cached) = resolved { downloaded = PublishedLocalFile(cachedURL: cached) }
        } catch {
            if !Task.isCancelled { self.error = error.localizedDescription }
        }
    }

    private func withOriginal(_ action: OriginalAction) {
        if let file { perform(action, on: file) }
        else { originalAction = action }
    }

    private func perform(_ action: OriginalAction, on file: URL) {
        switch action {
        case .open: openExternally(file)
        case .save: save(file)
        }
    }

    private func loadOriginal() async {
        guard file == nil else { return }
        do {
            switch source {
            case .published(let messageID, let serverID, let item):
                if ChatMediaKind(filename: item.title) != nil {
                    let cached = try await store.publishedReplyFileURL(item, messageID: messageID, serverID: serverID)
                    try Task.checkCancellation()
                    downloaded = PublishedLocalFile(cachedURL: cached)
                } else {
                    let data = try await store.publishedReplyFile(item, messageID: messageID, serverID: serverID)
                    try Task.checkCancellation()
                    downloaded = try PublishedLocalFile(data: data, title: title)
                }
            case .linked(let linked):
                let data = try await store.linkedBotFile(linked)
                try Task.checkCancellation()
                downloaded = try PublishedLocalFile(data: data, title: title)
            }
        } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
    }

    private func openExternally(_ file: URL) {
        do {
            let folder = switch source {
            case .published(_, _, let item): String(item.id)
            case .linked(let linked): linked.keptFolder
            }
            ExternalLink.open(try PublishedFileOpening.keptCopy(of: file, folder: folder, filename: title))
        } catch { self.error = error.localizedDescription }
    }

    private func save(_ file: URL) {
        let panel = NSSavePanel()
        let suggested = (title as NSString).lastPathComponent
        panel.nameFieldStringValue = suggested.isEmpty || suggested.hasPrefix(".") || suggested == "/" ? file.lastPathComponent : suggested
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do { try Data(contentsOf: file, options: .mappedIfSafe).write(to: url, options: .atomic) }
        catch { self.error = error.localizedDescription }
    }
}

private struct HerdrFilePreview: NSViewRepresentable {
    let url: URL
    func makeNSView(context: Context) -> QLPreviewView {
        let view = QLPreviewView(frame: .zero, style: .normal)!
        view.autostarts = false
        view.previewItem = url as NSURL
        return view
    }
    func updateNSView(_ view: QLPreviewView, context: Context) {
        if (view.previewItem as? URL) != url {
            view.previewItem = url as NSURL
        }
    }
}

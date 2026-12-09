import SwiftUI
import Quartz

struct HerdrReplyFiles: View {
    let messageID: UUID
    let results: HerdrReplyResults
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(results.items) { item in
                if item.kind == .memory {
                    HerdrMemoryProposalCard(serverID: results.serverID, journalID: item.id)
                } else {
                    PublishedResultRow(messageID: messageID, serverID: results.serverID, item: item)
                }
            }
        }.id(results.serverID)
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

final class PublishedLocalFile {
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

    deinit {
        if ownsDirectory {
            try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
        }
    }
}

private struct PublishedResultRow: View {
    let messageID: UUID
    let serverID: String
    let item: HerdrPublishedResult

    var body: some View {
        StoreAware { relay in
            PublishedResultRowBody(store: relay.store, messageID: messageID, serverID: serverID, item: item)
        }
    }
}

private struct PublishedResultRowBody: View {
    let store: AppStore
    let messageID: UUID
    let serverID: String
    let item: HerdrPublishedResult
    @State private var imageURL: URL?
    @State private var videoSource: ChatVideoSource?
    @State private var loadedKey: LoadKey?
    @State private var error: String?
    @State private var showing = false
    @State private var retry = 0

    private struct LoadKey: Equatable {
        let serverID: String
        let itemID: Int
        let retry: Int
    }

    private var kind: ChatMediaKind? { item.kind == .file ? ChatMediaKind(filename: item.title) : nil }
    private var currentKey: LoadKey { LoadKey(serverID: serverID, itemID: item.id, retry: retry) }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if let kind {
                switch kind {
                case .image:
                    if let imageURL {
                        Button { showing = true } label: {
                            PreparedImage(source: .file(imageURL), bounds: CGSize(width: 420, height: 300))
                        }.buttonStyle(.plain).accessibilityLabel(item.title)
                    } else if let error {
                        Text(error).font(.caption)
                        Button("Retry preview") { retry += 1 }
                    } else {
                        ProgressView("Loading preview…").controlSize(.small)
                    }
                case .video:
                    if let videoSource {
                        ChatVideo(source: videoSource).frame(maxWidth: 420).frame(height: 208).accessibilityLabel(item.title)
                    } else if let error {
                        Text(error).font(.caption)
                        Button("Retry preview") { retry += 1 }
                    } else {
                        ProgressView("Loading preview…").controlSize(.small)
                    }
                }
            }
            if item.kind == .page, let excerpt = item.excerpt {
                PublishedBriefCard(title: item.title, excerpt: excerpt, revision: item.revision, routineAt: item.routineAt) { showing = true }
            } else {
                Button { showing = true } label: {
                    Label("Open \(item.title)", systemImage: item.kind == .page ? "doc.richtext" : kind == .video ? "film" : kind == .image ? "photo" : "paperclip")
                }
            }
        }
        .task(id: currentKey) {
            guard let kind, loadedKey != currentKey else { return }
            error = nil
            do {
                switch kind {
                case .image:
                    let url = try await store.publishedImagePreviewURL(item, maxPixels: 840, messageID: messageID, serverID: serverID)
                    try Task.checkCancellation()
                    imageURL = url
                    loadedKey = currentKey
                case .video:
                    let resolved = try store.publishedVideoSource(item, serverID: serverID)
                    if let cached = await PublishedMediaCache.shared.cachedFileURL(
                        for: item, storeURL: store.fileURL, server: resolved.server, token: resolved.client.token
                    ) {
                        try Task.checkCancellation()
                        videoSource = .url(cached)
                    } else {
                        try Task.checkCancellation()
                        videoSource = .published(
                            cacheKey: resolved.cacheKey,
                            filename: item.title,
                            item: item,
                            storeURL: store.fileURL,
                            server: resolved.server,
                            client: resolved.client
                        )
                    }
                    loadedKey = currentKey
                }
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
        .sheet(isPresented: $showing) {
            if item.kind == .page, let id = item.pageID {
                WorkspacePageReader(link: .init(serverID: serverID, pageID: id, revision: item.revision, title: item.title))
            } else {
                // Pass a cached local file only if it is the full-res video already on disk; otherwise let
                // HerdrResultSheet load the lossless full-res original (from cache or network) for preview/save.
                let fullPreview: PublishedLocalFile? = if case .url(let cached) = videoSource {
                    PublishedLocalFile(cachedURL: cached)
                } else { nil }
                HerdrResultSheet(messageID: messageID, serverID: serverID, item: item, preview: fullPreview)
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
    private var file: URL? { (preview ?? downloaded)?.url }
    @State private var error: String?

    init(messageID: UUID, serverID: String, item: HerdrPublishedResult, preview: PublishedLocalFile?) {
        source = .published(messageID: messageID, serverID: serverID, item: item)
        self.preview = preview
    }

    init(linked: LinkedBotFile, preview: PublishedLocalFile?) {
        source = .linked(linked)
        self.preview = preview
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
                Text(title).font(.headline)
                Spacer()
                if let file, PublishedFileOpening.canOpenExternally(filename: title) {
                    Button("Open in Default App") { openExternally(file) }
                        .help("Opens a copy of \(title) in the app macOS uses for this kind of file")
                }
                if let file { Button("Save a copy…") { save(file) } }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let error { Text(error).foregroundStyle(AppColor.caution).textSelection(.enabled) }
            if let file { HerdrFilePreview(url: file) }
            else if error == nil { ProgressView("Opening…") }
            Spacer(minLength: 0)
        }.padding().frame(minWidth: 480, idealWidth: 640, minHeight: 360, idealHeight: 480)
        .task { await load() }

    }

    private func load() async {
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
    func updateNSView(_ view: QLPreviewView, context: Context) {}
}

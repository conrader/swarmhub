import AppKit
import Darwin
import QuickLook
import SwiftUI

struct ReplyAttachment: Identifiable {
    enum Source: Hashable {
        case published(server: String, item: Int)
        case local(URL)
    }

    let id: Source
    let filename: String
    let messageID: UUID
    let publication: HerdrPublishedResult?
    let extraRoots: [URL]

    init(_ item: HerdrPublishedResult, messageID: UUID, serverID: String) {
        id = .published(server: serverID, item: item.id)
        filename = item.title
        self.messageID = messageID
        publication = item
        extraRoots = []
    }

    init(_ url: URL, messageID: UUID, extraRoots: [URL] = []) {
        id = .local(url)
        filename = url.lastPathComponent
        self.messageID = messageID
        publication = nil
        self.extraRoots = extraRoots
    }

    var kind: ChatMediaKind? { ChatMediaKind(filename: filename) }
    var fileExtension: String { (filename as NSString).pathExtension.uppercased() }

    @MainActor
    func original(in store: AppStore) async throws -> URL {
        switch id {
        case .published(let server, _):
            guard let publication else { throw CocoaError(.fileNoSuchFile) }
            return try await store.publishedReplyFileURL(publication, messageID: messageID, serverID: server)
        case .local(let url):
            return try await PublishedMediaCache.shared.localFile(url, message: messageID, storeURL: store.fileURL, extraRoots: extraRoots)
        }
    }

    @MainActor
    func revealInFinder(in store: AppStore) async throws {
        let file = try await original(in: store)
        try Task.checkCancellation()
        ExternalLink.revealInFinder(file)
    }

    @MainActor
    func imagePreview(in store: AppStore, maxPixels: Int) async throws -> URL {
        if case .published(let server, _) = id, let publication {
            return try await store.publishedImagePreviewURL(publication, maxPixels: maxPixels, messageID: messageID, serverID: server)
        }
        return try await original(in: store)
    }

    @MainActor
    func videoSource(in store: AppStore) async throws -> ChatVideoSource {
        if case .published(let server, _) = id, let publication {
            return try await store.publishedVideoSource(publication, serverID: server)
        }
        return .url(try await original(in: store))
    }

    @MainActor
    func publishedClient(in store: AppStore) -> (HerdrServer, HerdrClient)? {
        guard case .published(let serverID, _) = id, let server = store.herdrServer(id: serverID),
              let client = try? store.herdrClient(for: server) else { return nil }
        return (server, client)
    }

    @MainActor
    func size(in store: AppStore) async -> Int64? {
        if let (_, client) = publishedClient(in: store), let publication {
            let path = "/api/library/files/\(publication.id)/download"
            guard let request = try? client.request(path, method: "HEAD", body: nil),
                  let (_, response) = try? await client.rawMedia(request),
                  let response, (200..<300).contains(response.statusCode), response.expectedContentLength >= 0 else { return nil }
            return response.expectedContentLength
        }
        guard case .local = id, let file = try? await original(in: store) else { return nil }
        return Self.size(of: file)
    }

    static func size(of url: URL) -> Int64? {
        (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize).map(Int64.init)
    }

    static func format(size: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: size, countStyle: .file)
    }
}

struct ChatAttachmentGroups {
    var images: [ReplyAttachment] = []
    var videos: [ReplyAttachment] = []
    var files: [ReplyAttachment] = []

    init(_ attachments: [ReplyAttachment]) {
        for attachment in attachments {
            switch attachment.kind {
            case .image: images.append(attachment)
            case .video: videos.append(attachment)
            case nil: files.append(attachment)
            }
        }
    }

    static func columns(for count: Int) -> Int {
        switch count {
        case ...1: 1
        case 2, 4: 2
        default: 3
        }
    }

    static func nextIndex(from index: Int, by offset: Int, count: Int) -> Int {
        guard count > 0 else { return 0 }
        return min(max(index + offset, 0), count - 1)
    }
}

actor ChatAttachmentFileActions {
    static let shared = ChatAttachmentFileActions()

    static func safeName(_ filename: String) -> String {
        let leaf = (filename.replacingOccurrences(of: "\\", with: "/") as NSString).lastPathComponent
        let name = leaf.components(separatedBy: .controlCharacters).joined().trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, !name.hasPrefix("."), name != "/" else { return "Attachment" }
        return name.replacingOccurrences(of: ":", with: "-")
    }

    func save(_ source: URL, filename: String, directory: URL? = nil) throws -> URL {
        let fm = FileManager.default
        let downloads = try directory ?? fm.url(for: .downloadsDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
        let staging = downloads.appendingPathComponent(".swarmhub-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: staging, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? fm.removeItem(at: staging) }
        let copy = staging.appendingPathComponent("attachment")
        let original = try Self.regularFile(source)
        try fm.copyItem(at: original, to: copy)
        let (stem, ext) = Self.filenameParts(filename)
        var suffix = 1
        while true {
            try Task.checkCancellation()
            let serial = suffix == 1 ? "" : " (\(suffix))"
            let target = downloads.appendingPathComponent(stem + serial + ext)
            // Both paths share a filesystem. An exclusive link publishes the complete copy at once.
            let failure = copy.withUnsafeFileSystemRepresentation { copyPath in
                target.withUnsafeFileSystemRepresentation { targetPath -> Int32 in
                    guard let copyPath, let targetPath else { return EINVAL }
                    return Darwin.link(copyPath, targetPath) == 0 ? 0 : errno
                }
            }
            if failure == 0 { return target }
            guard failure == EEXIST else {
                throw NSError(domain: NSPOSIXErrorDomain, code: Int(failure), userInfo: [NSFilePathErrorKey: target.path])
            }
            suffix += 1
        }
    }

    private static func regularFile(_ source: URL) throws -> URL {
        let original = source.resolvingSymlinksInPath()
        guard try original.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
            throw CocoaError(.fileReadUnsupportedScheme)
        }
        return original
    }

    private static func filenameParts(_ filename: String) -> (stem: String, extensionSuffix: String) {
        let name = safeName(filename) as NSString
        let ext = prefix(name.pathExtension, byteLimit: 32)
        let stem = prefix(name.deletingPathExtension, byteLimit: 200)
        return (stem.isEmpty ? "Attachment" : stem, ext.isEmpty ? "" : "." + ext)
    }

    private static func prefix(_ value: String, byteLimit: Int) -> String {
        var bytes = 0
        return String(value.prefix { character in
            bytes += String(character).utf8.count
            return bytes <= byteLimit
        })
    }

    func quickLookCopy(_ source: URL, filename: String) throws -> PublishedLocalFile {
        let (stem, ext) = Self.filenameParts(filename)
        return try PublishedLocalFile(copying: Self.regularFile(source), title: stem + ext)
    }
}

struct ChatAttachmentActions: View {
    private enum Action: Equatable { case copy, save, preview }

    let attachment: ReplyAttachment
    let store: AppStore
    var copyImage = false
    var openLabel = "Open Lightbox"
    var open: (() -> Void)?
    @State private var action: Action?
    @State private var saved: URL?
    @State private var previewFile: PublishedLocalFile?
    @State private var previewURL: URL?
    @State private var textPreviewItem: LocalTextFilePreviewItem?
    @State private var error: String?

    var body: some View {
        HStack(spacing: 5) {
            if let open {
                actionButton(openLabel, icon: "arrow.up.left.and.arrow.down.right", perform: open)
            }
            if copyImage {
                actionButton("Copy Image", icon: "document.on.document") { action = .copy }
                    .disabled(action != nil)
            }
            if let saved {
                Button {
                    ExternalLink.revealInFinder(saved)
                } label: {
                    Label("Saved", systemImage: "checkmark").font(.caption2.weight(.medium))
                }
                .foregroundStyle(.green)
                .help("Reveal in Finder")
                .accessibilityLabel("Saved. Reveal in Finder")
            } else {
                actionButton("Save to Downloads", icon: "arrow.down.to.line") { action = .save }
                    .disabled(action != nil)
            }
            actionButton("Quick Look", icon: "eye") { action = .preview }.disabled(action != nil)
            if action != nil { ProgressView().controlSize(.mini) }
            if let error {
                actionButton("Show attachment error", icon: "exclamationmark.circle") { showError = true }
                    .foregroundStyle(.orange).help(error)
            }
        }
        .buttonStyle(.borderless)
        .quickLookPreview($previewURL)
        .sheet(item: $textPreviewItem) { item in
            LocalTextFilePreviewSheet(item: item)
        }
        .onChange(of: previewURL) { _, url in
            if url == nil { previewFile = nil }
        }
        .alert("Attachment action failed", isPresented: $showError) {
            Button("OK") {}
        } message: { Text(error ?? "") }
        .task(id: action) {
            guard let action else { return }
            defer { self.action = nil }
            error = nil
            do {
                let original = try await attachment.original(in: store)
                try Task.checkCancellation()
                switch action {
                case .save:
                    saved = try await ChatAttachmentFileActions.shared.save(original, filename: attachment.filename)
                case .preview:
                    if attachment.kind == nil {
                        let name = attachment.filename
                        let loaded = await Task.detached(priority: .userInitiated) {
                            TextFilePreview.load(from: original, filename: name)
                        }.value
                        try Task.checkCancellation()
                        if let loaded {
                            let folderKey: String = switch attachment.id {
                            case .published(_, let item): String(item)
                            case .local: "local-\(attachment.messageID.uuidString)"
                            }
                            textPreviewItem = LocalTextFilePreviewItem(
                                title: attachment.filename,
                                fileURL: original,
                                folderKey: folderKey,
                                content: loaded
                            )
                            return
                        }
                    }
                    let file = try await ChatAttachmentFileActions.shared.quickLookCopy(original, filename: attachment.filename)
                    try Task.checkCancellation()
                    previewFile = file
                    previewURL = file.url
                case .copy:
                    guard let image = await PreparedImageCache.shared.image(.file(original), pixels: 0) else {
                        throw CocoaError(.fileReadCorruptFile)
                    }
                    try Task.checkCancellation()
                    let pasteboard = NSPasteboard.general
                    pasteboard.clearContents()
                    pasteboard.writeObjects([NSImage(cgImage: image, size: .zero)])
                }
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }

    @State private var showError = false

    private func actionButton(_ title: String, icon: String, perform: @escaping () -> Void) -> some View {
        Button(action: perform) {
            Image(systemName: icon).frame(width: 23, height: 23)
        }
        .help(title)
        .accessibilityLabel(title)
    }
}

struct ChatAttachmentLightbox: View {
    let store: AppStore
    let images: [ReplyAttachment]
    @Environment(\.dismiss) private var dismiss
    @Environment(\.displayScale) private var scale
    @FocusState private var focused: Bool
    @State private var index: Int

    init(store: AppStore, images: [ReplyAttachment], index: Int) {
        self.store = store
        self.images = images
        _index = State(initialValue: index)
    }

    var body: some View {
        VStack(spacing: 12) {
            HStack(spacing: 12) {
                Button("Previous photo", systemImage: "chevron.left") { move(-1) }
                    .labelStyle(.iconOnly).help("Previous photo").disabled(index == 0)
                Text("\(index + 1) / \(images.count)").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                Button("Next photo", systemImage: "chevron.right") { move(1) }
                    .labelStyle(.iconOnly).help("Next photo").disabled(index >= images.count - 1)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if images.indices.contains(index) {
                ChatLightboxPhoto(store: store, attachment: images[index], scale: scale)
                    .id(images[index].id)
            }
        }
        .padding(16)
        .frame(minWidth: 620, idealWidth: 880, minHeight: 420, idealHeight: 660)
        .focusable()
        .focusEffectDisabled()
        .focused($focused)
        .onAppear { focused = true }
        .onKeyPress(.leftArrow) { move(-1); return .handled }
        .onKeyPress(.rightArrow) { move(1); return .handled }
    }

    private func move(_ offset: Int) {
        index = ChatAttachmentGroups.nextIndex(from: index, by: offset, count: images.count)
        focused = true
    }
}

private struct ChatLightboxPhoto: View {
    let store: AppStore
    let attachment: ReplyAttachment
    let scale: CGFloat
    @State private var bitmap: CGImage?
    @State private var error: String?
    @State private var zoom: Zoom = .fit

    private enum Zoom: String, CaseIterable {
        case fit = "Fit", actual = "100%", double = "200%"
    }

    var body: some View {
        VStack(spacing: 12) {
            ZStack {
                Color.black.opacity(0.9)
                if let bitmap {
                    let image = Image(decorative: bitmap, scale: scale).resizable()
                    if zoom == .fit {
                        image.scaledToFit().padding(12)
                    } else {
                        let factor: CGFloat = zoom == .double ? 2 : 1
                        ScrollView([.horizontal, .vertical]) {
                            image.frame(width: CGFloat(bitmap.width) * factor / scale,
                                        height: CGFloat(bitmap.height) * factor / scale)
                        }
                    }
                } else {
                    ChatMediaStatus(kind: .image, error: error).foregroundStyle(.white)
                }
            }
            .clipShape(RoundedRectangle(cornerRadius: 12))
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(attachment.filename).font(.callout.weight(.semibold)).lineLimit(1)
                    if let bitmap {
                        Text("\(bitmap.width) × \(bitmap.height) px")
                            .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                    }
                }
                Spacer()
                Picker("Zoom", selection: $zoom) {
                    ForEach(Zoom.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                }
                .labelsHidden().pickerStyle(.segmented).fixedSize()
                ChatAttachmentActions(attachment: attachment, store: store, copyImage: true)
            }
        }
        .task {
            do {
                let url = try await attachment.original(in: store)
                let result = await PreparedImageCache.shared.image(.file(url), pixels: 0)
                try Task.checkCancellation()
                guard let result else { throw CocoaError(.fileReadCorruptFile) }
                bitmap = result
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }
}

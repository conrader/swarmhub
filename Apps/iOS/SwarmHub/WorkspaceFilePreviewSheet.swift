import ImageIO
import QuickLook
import SwiftUI
import UIKit

/// Private temporary file for QuickLook previewing or iOS Share Sheet export; cleans up automatically on deinit.
final class TemporaryPreviewFile: Sendable {
    let url: URL
    private let directory: URL

    init(data: Data, filename: String) throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(
            "swarmhub-preview-\(UUID().uuidString)",
            isDirectory: true
        )
        let safeName = Self.sanitizedFilename(filename)
        let fileURL = dir.appendingPathComponent(safeName)
        try FileManager.default.createDirectory(
            at: dir,
            withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o700]
        )
        do {
            try data.write(to: fileURL, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        } catch {
            try? FileManager.default.removeItem(at: dir)
            throw error
        }
        self.directory = dir
        self.url = fileURL
    }

    init(emptyFilename filename: String) throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(
            "swarmhub-preview-\(UUID().uuidString)",
            isDirectory: true
        )
        let safeName = Self.sanitizedFilename(filename)
        let fileURL = dir.appendingPathComponent(safeName)
        try FileManager.default.createDirectory(
            at: dir,
            withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o700]
        )
        guard FileManager.default.createFile(
            atPath: fileURL.path,
            contents: nil,
            attributes: [.posixPermissions: 0o600]
        ) else {
            try? FileManager.default.removeItem(at: dir)
            throw CocoaError(.fileWriteUnknown)
        }
        self.directory = dir
        self.url = fileURL
    }

    private static func sanitizedFilename(_ filename: String) -> String {
        let base = (filename as NSString).lastPathComponent
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "\0", with: "")
        if base.isEmpty || base == "." || base == ".." {
            return "file"
        }
        return base
    }

    deinit {
        try? FileManager.default.removeItem(at: directory)
    }
}

/// Safe text decoder for text/code/markdown file previews (rejects binary payloads).
enum WorkspaceTextDecoder {
    private static let binarySignatures: [[UInt8]] = [
        Array("%PDF-".utf8),
        Array("bplist00".utf8),
        [0x50, 0x4B, 0x03, 0x04],
        [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
        [0xFF, 0xD8, 0xFF],
    ]

    static func decode(_ data: Data) -> String? {
        if data.isEmpty { return "" }
        if binarySignatures.contains(where: { data.starts(with: $0) }) { return nil }
        if data.starts(with: [0xFF, 0xFE]) || data.starts(with: [0xFE, 0xFF]) {
            guard var text = String(data: data, encoding: .utf16) else { return nil }
            if text.hasPrefix("\u{FEFF}") { text.removeFirst() }
            return containsBinaryControlScalars(text) ? nil : text
        }
        guard !data.contains(0), var text = String(data: data, encoding: .utf8) else { return nil }
        if text.hasPrefix("\u{FEFF}") { text.removeFirst() }
        return containsBinaryControlScalars(text) ? nil : text
    }

    private static func containsBinaryControlScalars(_ text: String) -> Bool {
        for scalar in text.unicodeScalars {
            let v = scalar.value
            if v < 0x20, v != 0x09, v != 0x0A, v != 0x0C, v != 0x0D, v != 0x1B {
                return true
            }
        }
        return false
    }
}

/// Decodes raster images including animated GIFs via `CGImageSource`.
enum WorkspaceImageDecoder {
    static func decode(_ data: Data) -> UIImage? {
        if let source = CGImageSourceCreateWithData(data as CFData, nil) {
            let count = CGImageSourceGetCount(source)
            if count > 1 {
                var frames: [UIImage] = []
                frames.reserveCapacity(count)
                var totalDuration: Double = 0
                for index in 0..<count {
                    guard let cgImage = CGImageSourceCreateImageAtIndex(source, index, nil) else { continue }
                    frames.append(UIImage(cgImage: cgImage))
                    totalDuration += frameDuration(source: source, index: index)
                }
                if frames.count > 1 {
                    return UIImage.animatedImage(with: frames, duration: max(totalDuration, 0.1))
                }
            }
        }
        return UIImage(data: data)
    }

    private static func frameDuration(source: CGImageSource, index: Int) -> Double {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any],
              let gif = properties[kCGImagePropertyGIFDictionary] as? [CFString: Any]
        else { return 0.1 }
        let unclamped = gif[kCGImagePropertyGIFUnclampedDelayTime] as? Double
        let clamped = gif[kCGImagePropertyGIFDelayTime] as? Double
        let value = unclamped ?? clamped ?? 0.1
        return value < 0.02 ? 0.1 : value
    }
}

/// Pinch-to-zoom and double-tap zoomable raster image view using `UIScrollView`.
struct ZoomableImageView: UIViewRepresentable {
    let image: UIImage

    @MainActor final class Coordinator: NSObject, UIScrollViewDelegate {
        let imageView = UIImageView()
        weak var scrollView: UIScrollView?

        func viewForZooming(in scrollView: UIScrollView) -> UIView? {
            imageView
        }

        func scrollViewDidZoom(_ scrollView: UIScrollView) {
            centerImage(in: scrollView)
        }

        func centerImage(in scrollView: UIScrollView) {
            let boundsSize = scrollView.bounds.size
            var frame = imageView.frame
            frame.origin.x = frame.size.width < boundsSize.width ? (boundsSize.width - frame.size.width) / 2 : 0
            frame.origin.y = frame.size.height < boundsSize.height ? (boundsSize.height - frame.size.height) / 2 : 0
            imageView.frame = frame
        }

        @objc func handleDoubleTap(_ gesture: UITapGestureRecognizer) {
            guard let scrollView else { return }
            if scrollView.zoomScale > 1.05 {
                scrollView.setZoomScale(1.0, animated: true)
            } else {
                let point = gesture.location(in: imageView)
                let scale: CGFloat = 2.5
                let width = scrollView.bounds.width / scale
                let height = scrollView.bounds.height / scale
                let rect = CGRect(x: point.x - width / 2, y: point.y - height / 2, width: width, height: height)
                scrollView.zoom(to: rect, animated: true)
            }
        }
    }

    private final class ContainerScrollView: UIScrollView {
        var onLayout: ((UIScrollView) -> Void)?
        override func layoutSubviews() {
            super.layoutSubviews()
            onLayout?(self)
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeUIView(context: Context) -> UIScrollView {
        let scrollView = ContainerScrollView()
        scrollView.delegate = context.coordinator
        scrollView.minimumZoomScale = 1.0
        scrollView.maximumZoomScale = 6.0
        scrollView.showsHorizontalScrollIndicator = false
        scrollView.showsVerticalScrollIndicator = false
        scrollView.bouncesZoom = true
        scrollView.backgroundColor = .systemBackground

        let imageView = context.coordinator.imageView
        imageView.contentMode = .scaleAspectFit
        imageView.image = image
        imageView.isUserInteractionEnabled = true
        scrollView.addSubview(imageView)

        context.coordinator.scrollView = scrollView
        let doubleTap = UITapGestureRecognizer(
            target: context.coordinator,
            action: #selector(Coordinator.handleDoubleTap(_:))
        )
        doubleTap.numberOfTapsRequired = 2
        scrollView.addGestureRecognizer(doubleTap)

        let coordinator = context.coordinator
        scrollView.onLayout = { view in
            guard view.zoomScale <= 1.01 else {
                coordinator.centerImage(in: view)
                return
            }
            if coordinator.imageView.frame.size != view.bounds.size {
                coordinator.imageView.frame = view.bounds
                view.contentSize = view.bounds.size
            }
            coordinator.centerImage(in: view)
        }
        return scrollView
    }

    func updateUIView(_ scrollView: UIScrollView, context: Context) {
        if context.coordinator.imageView.image !== image {
            context.coordinator.imageView.image = image
            scrollView.setZoomScale(1.0, animated: false)
            context.coordinator.imageView.frame = scrollView.bounds
            scrollView.contentSize = scrollView.bounds.size
            context.coordinator.centerImage(in: scrollView)
        }
    }
}

/// Native iOS QuickLook preview for PDFs and other office/document files.
struct QuickLookPreviewView: UIViewControllerRepresentable {
    let url: URL

    @MainActor final class Coordinator: NSObject, QLPreviewControllerDataSource {
        var url: URL
        init(url: URL) { self.url = url }

        func numberOfPreviewItems(in controller: QLPreviewController) -> Int { 1 }
        func previewController(_ controller: QLPreviewController, previewItemAt index: Int) -> any QLPreviewItem {
            url as NSURL
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator(url: url) }

    func makeUIViewController(context: Context) -> QLPreviewController {
        let controller = QLPreviewController()
        controller.dataSource = context.coordinator
        return controller
    }

    func updateUIViewController(_ controller: QLPreviewController, context: Context) {
        if context.coordinator.url != url {
            context.coordinator.url = url
            controller.reloadData()
        }
    }
}

/// Presents iOS Share Sheet (`UIActivityViewController`) for a local temporary file.
private struct ActivityShareSheet: UIViewControllerRepresentable {
    let url: URL

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: [url], applicationActivities: nil)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}

/// Request identifying a tapped file link in chat to present in `WorkspaceFilePreviewSheet`.
struct WorkspaceFilePreviewRequest: Identifiable, Equatable, Sendable {
    let id = UUID()
    let target: WorkspaceFileTarget
    let kind: WorkspaceFileKind
    let displayName: String
}

/// Full-featured in-app preview sheet for bot/workspace images, streaming videos, HTML files, text, and documents.
struct WorkspaceFilePreviewSheet: View {
    let request: WorkspaceFilePreviewRequest
    let api: WorkspaceAPI
    let cachedWorkspaceRoot: String?

    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL

    private enum LoadState {
        case loading
        case image(UIImage)
        case svgHTML(String)
        case html(String)
        case video(ProbedWorkspaceVideo)
        case text(String)
        case document(URL)
        case failed(String)
    }

    @State private var loadState: LoadState = .loading
    @State private var videoPlaybackStatus: VideoPlaybackStatus = .loading
    @State private var webLoading = false
    @State private var displayTitle: String
    @State private var tempFile: TemporaryPreviewFile?
    @State private var showShareSheet = false
    @State private var shareDownloadProgress: Double?
    @State private var shareError: String?
    @State private var shareTask: Task<Void, Never>?
    @State private var reloadToken = 0
    @State private var copiedText = false

    init(request: WorkspaceFilePreviewRequest, api: WorkspaceAPI, cachedWorkspaceRoot: String?) {
        self.request = request
        self.api = api
        self.cachedWorkspaceRoot = cachedWorkspaceRoot
        _displayTitle = State(initialValue: request.displayName)
    }

    private var canShare: Bool {
        switch loadState {
        case .loading, .failed: return false
        default: return true
        }
    }

    var body: some View {
        NavigationStack {
            ZStack {
                contentView
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .navigationTitle(displayTitle)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                ToolbarItemGroup(placement: .primaryAction) {
                    if case .text(let content) = loadState {
                        Button {
                            UIPasteboard.general.string = content
                            copiedText = true
                            Task {
                                try? await Task.sleep(for: .seconds(1.5))
                                copiedText = false
                            }
                        } label: {
                            Image(systemName: copiedText ? "checkmark" : "doc.on.doc")
                        }
                        .accessibilityLabel(copiedText ? "Copied" : "Copy text")
                    }
                    if canShare {
                        Button {
                            triggerShare()
                        } label: {
                            if shareDownloadProgress != nil {
                                ProgressView().controlSize(.small)
                            } else {
                                Image(systemName: "square.and.arrow.up")
                            }
                        }
                        .disabled(shareDownloadProgress != nil)
                        .accessibilityLabel("Share")
                    }
                }
            }
        }
        .task(id: reloadToken) {
            await loadPreview()
        }
        .onDisappear {
            shareTask?.cancel()
            shareTask = nil
        }
        .sheet(isPresented: $showShareSheet) {
            if let fileURL = tempFile?.url {
                ActivityShareSheet(url: fileURL)
                    .ignoresSafeArea()
            }
        }
        .alert("Couldn’t prepare file to share", isPresented: Binding(
            get: { shareError != nil },
            set: { if !$0 { shareError = nil } }
        )) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(shareError ?? "")
        }
    }

    @ViewBuilder
    private var contentView: some View {
        switch loadState {
        case .loading:
            VStack(spacing: 12) {
                ProgressView()
                Text("Loading \(displayTitle)…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            .padding()

        case .image(let image):
            ZoomableImageView(image: image)
                .ignoresSafeArea(edges: .bottom)

        case .svgHTML(let html):
            ZStack {
                SandboxedHTMLWebView(
                    html: html,
                    allowsJavaScript: false,
                    injectViewportIfMissing: false,
                    onLoadingChanged: { webLoading = $0 },
                    onError: { loadState = .failed($0) }
                )
                if webLoading {
                    ProgressView()
                }
            }
            .ignoresSafeArea(edges: .bottom)

        case .html(let html):
            ZStack {
                SandboxedHTMLWebView(
                    html: html,
                    allowsJavaScript: true,
                    injectViewportIfMissing: true,
                    onLoadingChanged: { webLoading = $0 },
                    onError: { loadState = .failed($0) },
                    onExternalLink: { url in openURL(url) }
                )
                if webLoading {
                    ProgressView()
                }
            }
            .ignoresSafeArea(edges: .bottom)

        case .video(let video):
            videoContentView(video)

        case .text(let content):
            ScrollView([.vertical]) {
                Text(content)
                    .font(.system(.footnote, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding()
            }

        case .document(let url):
            QuickLookPreviewView(url: url)
                .ignoresSafeArea(edges: .bottom)

        case .failed(let message):
            ContentUnavailableView {
                Label("Couldn’t open file", systemImage: "exclamationmark.triangle")
            } description: {
                Text(message)
            } actions: {
                Button("Try again") {
                    reloadToken += 1
                }
                .buttonStyle(.borderedProminent)
            }
        }
    }

    @ViewBuilder
    private func videoContentView(_ video: ProbedWorkspaceVideo) -> some View {
        if !video.nativelyPlayable {
            unsupportedVideoFallback(
                video: video,
                reason: "This video format (.\((video.filename as NSString).pathExtension.lowercased())) cannot be played natively on iOS."
            )
        } else if case .failed(let message) = videoPlaybackStatus {
            unsupportedVideoFallback(video: video, reason: message)
        } else {
            ZStack {
                Color.black.ignoresSafeArea(edges: .bottom)
                StreamingVideoPlayerView(video: video, api: api, status: $videoPlaybackStatus)
                    .ignoresSafeArea(edges: .bottom)
                if videoPlaybackStatus == .loading {
                    VStack(spacing: 10) {
                        ProgressView().tint(.white)
                        Text("Buffering video…")
                            .font(.subheadline)
                            .foregroundStyle(.white.opacity(0.85))
                    }
                    .padding(16)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
                }
            }
        }
    }

    private func unsupportedVideoFallback(video: ProbedWorkspaceVideo, reason: String) -> some View {
        let sizeText = ByteCountFormatter.string(fromByteCount: video.length, countStyle: .file)
        return ContentUnavailableView {
            Label("Video preview unavailable", systemImage: "film")
        } description: {
            VStack(spacing: 6) {
                Text(reason)
                Text("\(video.filename) · \(sizeText)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let progress = shareDownloadProgress {
                    VStack(spacing: 6) {
                        ProgressView(value: progress)
                            .frame(maxWidth: 220)
                        Text("Preparing copy… \(Int((progress * 100).rounded()))%")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    .padding(.top, 8)
                }
            }
        } actions: {
            HStack(spacing: 12) {
                if video.nativelyPlayable {
                    Button("Retry") {
                        videoPlaybackStatus = .loading
                        reloadToken += 1
                    }
                    .buttonStyle(.bordered)
                }
                if shareDownloadProgress != nil {
                    Button("Cancel", role: .cancel) {
                        shareTask?.cancel()
                        shareTask = nil
                        shareDownloadProgress = nil
                    }
                    .buttonStyle(.bordered)
                } else {
                    Button {
                        triggerShare()
                    } label: {
                        Label("Share / Open in App", systemImage: "square.and.arrow.up")
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
        }
    }

    private func loadPreview() async {
        loadState = .loading
        videoPlaybackStatus = .loading
        webLoading = false
        tempFile = nil

        do {
            let resolved = try await api.resolveTarget(request.target, cachedWorkspaceRoot: cachedWorkspaceRoot)
            try Task.checkCancellation()

            if request.kind.isVideo || WorkspaceFileKind.supportsLinkedVideo(resolved.filename) {
                let probed = try await api.probeVideo(for: resolved)
                try Task.checkCancellation()
                displayTitle = probed.filename
                loadState = .video(probed)
                return
            }

            let downloaded = try await api.fileData(for: resolved)
            try Task.checkCancellation()
            displayTitle = downloaded.filename

            let effectiveKind = WorkspaceFileKind.classify(filename: downloaded.filename)
            let saved = try TemporaryPreviewFile(data: downloaded.data, filename: downloaded.filename)
            tempFile = saved

            switch effectiveKind {
            case .image(let isSVG):
                if isSVG {
                    guard let html = HTMLDocumentLoader.svgDocumentHTML(for: downloaded.data) else {
                        loadState = .failed("This SVG image could not be read.")
                        return
                    }
                    loadState = .svgHTML(html)
                } else if let uiImage = WorkspaceImageDecoder.decode(downloaded.data) {
                    loadState = .image(uiImage)
                } else {
                    loadState = .document(saved.url)
                }

            case .html:
                guard let html = HTMLDocumentLoader.decodeHTML(from: downloaded.data) else {
                    loadState = .failed("This HTML document could not be decoded.")
                    return
                }
                loadState = .html(html)

            case .text:
                if let text = WorkspaceTextDecoder.decode(downloaded.data) {
                    loadState = .text(text)
                } else {
                    loadState = .document(saved.url)
                }

            case .video:
                let probed = try await api.probeVideo(for: resolved)
                try Task.checkCancellation()
                loadState = .video(probed)

            case .document:
                let ext = (downloaded.filename as NSString).pathExtension.lowercased()
                if ext.isEmpty, let text = WorkspaceTextDecoder.decode(downloaded.data) {
                    loadState = .text(text)
                } else {
                    loadState = .document(saved.url)
                }
            }
        } catch {
            if !Task.isCancelled {
                loadState = .failed(error.localizedDescription)
            }
        }
    }

    private func triggerShare() {
        if tempFile != nil {
            showShareSheet = true
            return
        }
        guard case .video(let video) = loadState else { return }
        shareTask?.cancel()
        shareDownloadProgress = 0
        shareTask = Task {
            do {
                let file = try await api.downloadVideoToTemporaryFile(video) { progress in
                    Task { @MainActor in
                        shareDownloadProgress = progress
                    }
                }
                guard !Task.isCancelled else { return }
                tempFile = file
                shareDownloadProgress = nil
                showShareSheet = true
            } catch {
                guard !Task.isCancelled else { return }
                shareDownloadProgress = nil
                shareError = error.localizedDescription
            }
        }
    }
}

/// Intercepts chat link taps and opens workspace/bot files in `WorkspaceFilePreviewSheet`
/// while preserving external `https://` links and showing safety alerts for refused paths.
private struct WorkspaceFileLinkModifier: ViewModifier {
    @Environment(MobileStore.self) private var store
    let bot: Bot
    let connection: UUID

    @State private var previewRequest: WorkspaceFilePreviewRequest?
    @State private var refusedLink: (name: String, reason: String)?

    func body(content: Content) -> some View {
        content
            .environment(\.openURL, OpenURLAction { url in
                let api = connection == store.connectionID ? store.api : nil
                let workspaceRoot = connection == store.connectionID ? store.workspace?.workspaceRoot : nil
                switch ChatLinkResolver.resolve(
                    url,
                    botID: bot.id,
                    workspaceRoot: workspaceRoot,
                    serverBaseURL: api?.base
                ) {
                case .openFile(let target, let kind):
                    guard api != nil else {
                        refusedLink = (target.filename, "Connect to the workspace server to open this file.")
                        return .handled
                    }
                    previewRequest = WorkspaceFilePreviewRequest(
                        target: target,
                        kind: kind,
                        displayName: target.filename
                    )
                    return .handled
                case .external:
                    return .systemAction
                case .ignored:
                    return .handled
                case .refused(let name, let reason):
                    refusedLink = (name, reason)
                    return .handled
                }
            })
            .sheet(item: $previewRequest) { request in
                if let api = connection == store.connectionID ? store.api : nil {
                    WorkspaceFilePreviewSheet(
                        request: request,
                        api: api,
                        cachedWorkspaceRoot: store.workspace?.workspaceRoot
                    )
                }
            }
            .alert(
                "Couldn’t open \(refusedLink?.name ?? "link")",
                isPresented: Binding(
                    get: { refusedLink != nil },
                    set: { if !$0 { refusedLink = nil } }
                )
            ) {
                Button("OK", role: .cancel) {}
            } message: {
                Text(refusedLink?.reason ?? "")
            }
    }
}

extension View {
    func workspaceFileLinkHandler(bot: Bot, connection: UUID) -> some View {
        modifier(WorkspaceFileLinkModifier(bot: bot, connection: connection))
    }
}

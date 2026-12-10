import AVKit
import SwiftUI
import UniformTypeIdentifiers

enum ChatMediaKind {
    case image, video

    init?(filename: String) {
        guard let type = UTType(filenameExtension: (filename as NSString).pathExtension) else { return nil }
        if type.conforms(to: .image) { self = .image }
        else if type.conforms(to: .movie) { self = .video }
        else { return nil }
    }
}

/// Stable source identity for `ChatVideo` so unrelated SwiftUI transcript re-renders never recreate
/// `AVPlayer` or re-fetch video bytes.
enum ChatVideoSource: Equatable {
    case url(URL)
    case published(
        cacheKey: String,
        filename: String,
        item: HerdrPublishedResult,
        storeURL: URL,
        server: HerdrServer,
        client: HerdrClient
    )

    var identityKey: String {
        switch self {
        case .url(let url): "url|\(url.absoluteString)"
        case .published(let cacheKey, let filename, _, _, _, _): "published|\(cacheKey)|\(filename)"
        }
    }

    static func == (lhs: ChatVideoSource, rhs: ChatVideoSource) -> Bool {
        lhs.identityKey == rhs.identityKey
    }
}

/// Streams a published Herdr video progressively into `AVURLAsset` via HTTP `Range` (`206 Partial Content`)
/// over the dedicated media `URLSession`, falling back seamlessly to `200 OK` servers and persisting completed
/// clips into `PublishedMediaCache` so subsequent opens play straight from disk.
final class HerdrVideoResourceLoader: NSObject, AVAssetResourceLoaderDelegate, @unchecked Sendable {
    static let scheme = "swarmhub-video"
    /// Chunk size for open-ended Range requests so playback begins after the first chunk arrives.
    static let chunkSize: Int64 = 512 * 1024
    /// Maximum total size kept in the in-memory completion assembler before skipping write-back.
    private static let maxAssembleBytes: Int64 = 32 * 1024 * 1024

    let queue = DispatchQueue(label: "swarmhub.chat-video-loader", qos: .userInitiated)
    private let item: HerdrPublishedResult
    private let filename: String
    private let storeURL: URL
    private let server: HerdrServer
    private let client: HerdrClient
    private let cache: PublishedMediaCache
    private let fallbackUTI: String
    private let cacheKey: String

    // All mutable state below is accessed strictly on `queue`.
    private var totalLength: Int64?
    private var resolvedUTI: String?
    private var fullData: Data?
    private var persistedToDisk = false
    private var chunks: [Int64: Data] = [:]
    private var activeTasks: [ObjectIdentifier: Task<Void, Never>] = [:]

    init(
        item: HerdrPublishedResult,
        filename: String,
        storeURL: URL,
        server: HerdrServer,
        client: HerdrClient,
        cache: PublishedMediaCache = .shared
    ) {
        self.item = item
        self.filename = filename
        self.storeURL = storeURL
        self.server = server
        self.client = client
        self.cache = cache
        self.fallbackUTI = Self.uti(forFilename: filename)
        self.cacheKey = PublishedMediaCache.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token)
        super.init()
    }

    static func assetURL(serverID: String, itemID: Int, filename: String) -> URL {
        let safeName = (filename as NSString).lastPathComponent
        let encoded = safeName.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? "video.mp4"
        return URL(string: "\(scheme)://artifact/\(serverID)/\(itemID)/\(encoded)")
            ?? URL(string: "\(scheme)://artifact/0/\(itemID)/video.mp4")!
    }

    static func uti(forFilename filename: String) -> String {
        let ext = (filename as NSString).pathExtension
        if !ext.isEmpty, let type = UTType(filenameExtension: ext) {
            return type.identifier
        }
        return UTType.mpeg4Movie.identifier
    }

    static func uti(forMIMEType mime: String?) -> String? {
        guard let raw = mime?.split(separator: ";").first?.trimmingCharacters(in: .whitespaces).lowercased(),
              !raw.isEmpty, raw != "application/octet-stream",
              let type = UTType(mimeType: raw) else { return nil }
        return type.identifier
    }

    func makeAsset() -> AVURLAsset {
        let asset = AVURLAsset(url: Self.assetURL(serverID: server.id, itemID: item.id, filename: filename))
        asset.resourceLoader.setDelegate(self, queue: queue)
        return asset
    }

    func cancelAll() {
        queue.async { [self] in
            for task in activeTasks.values { task.cancel() }
            activeTasks.removeAll()
        }
    }

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        shouldWaitForLoadingOfRequestedResource loadingRequest: AVAssetResourceLoadingRequest
    ) -> Bool {
        dispatchPrecondition(condition: .onQueue(queue))
        if let fullData {
            fulfill(loadingRequest, fromFullData: fullData)
            return true
        }
        let id = ObjectIdentifier(loadingRequest)
        let dataRequest = loadingRequest.dataRequest
        let startOffset = dataRequest?.currentOffset ?? dataRequest?.requestedOffset ?? 0
        let requestedLength = Int64(dataRequest?.requestedLength ?? 0)
        let toEnd = dataRequest?.requestsAllDataToEndOfResource ?? false
        let needsInfoOnly = dataRequest == nil || (requestedLength == 0 && !toEnd)
        let knownTotal = totalLength

        let task = Task { [weak self] in
            guard let self else { return }
            await self.serve(
                loadingRequest: loadingRequest,
                requestID: id,
                startOffset: startOffset,
                requestedLength: requestedLength,
                toEnd: toEnd,
                needsInfoOnly: needsInfoOnly,
                knownTotal: knownTotal
            )
        }
        activeTasks[id] = task
        return true
    }

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        didCancel loadingRequest: AVAssetResourceLoadingRequest
    ) {
        dispatchPrecondition(condition: .onQueue(queue))
        let id = ObjectIdentifier(loadingRequest)
        activeTasks.removeValue(forKey: id)?.cancel()
    }

    private func serve(
        loadingRequest: AVAssetResourceLoadingRequest,
        requestID: ObjectIdentifier,
        startOffset: Int64,
        requestedLength: Int64,
        toEnd: Bool,
        needsInfoOnly: Bool,
        knownTotal: Int64?
    ) async {
        defer {
            queue.async { [weak self] in
                self?.activeTasks.removeValue(forKey: requestID)
            }
        }
        do {
            // A parallel request may have completed the file since this request started.
            if let existing = await cachedFullDataOnQueue() {
                queue.async { [weak self] in
                    guard let self, !loadingRequest.isCancelled else { return }
                    self.fulfill(loadingRequest, fromFullData: existing)
                }
                return
            }

            if needsInfoOnly {
                let slice: HerdrClient.MediaSliceResponse? = if knownTotal == nil {
                    try await cache.videoSlice(cacheKey: cacheKey, id: item.id, range: 0...1, client: client)
                } else { nil }
                try Task.checkCancellation()
                queue.async { [weak self] in
                    guard let self, !loadingRequest.isCancelled else { return }
                    if let slice {
                        if slice.isPartial { self.recordSlice(slice) }
                        else { self.recordFullData(slice.data, mimeType: slice.contentType) }
                    }
                    if let length = self.totalLength {
                        self.populateInfo(loadingRequest, totalLength: length, mimeType: nil)
                    }
                    loadingRequest.finishLoading()
                }
                return
            }

            var cursor = startOffset
            var remaining = toEnd ? (knownTotal.map { max(0, $0 - cursor) } ?? Int64.max) : max(0, requestedLength)
            var total = knownTotal

            while remaining > 0 {
                try Task.checkCancellation()
                let span = min(remaining, Self.chunkSize)
                let end: Int64
                if let total {
                    guard cursor < total else { break }
                    end = cursor + min(span, total - cursor) - 1
                } else {
                    end = cursor + span - 1
                }
                guard end >= cursor else { break }

                let slice = try await cache.videoSlice(cacheKey: cacheKey, id: item.id, range: cursor...end, client: client)
                try Task.checkCancellation()

                if !slice.isPartial {
                    // Older server or mock returned 200 OK with the complete payload: cache it and answer directly.
                    queue.async { [weak self] in
                        guard let self, !loadingRequest.isCancelled else { return }
                        self.recordFullData(slice.data, mimeType: slice.contentType)
                        self.fulfill(loadingRequest, fromFullData: slice.data)
                    }
                    return
                }

                total = slice.totalLength
                let received = slice.data
                let finished = received.isEmpty || (cursor + Int64(received.count) >= slice.totalLength)
                let nextCursor = cursor + Int64(received.count)
                if toEnd {
                    remaining = max(0, slice.totalLength - nextCursor)
                } else {
                    remaining = max(0, remaining - Int64(received.count))
                }
                cursor = nextCursor

                let shouldFinish = finished || remaining == 0
                queue.async { [weak self] in
                    guard let self, !loadingRequest.isCancelled else { return }
                    self.recordSlice(slice)
                    self.populateInfo(loadingRequest, totalLength: slice.totalLength, mimeType: slice.contentType)
                    if !received.isEmpty {
                        loadingRequest.dataRequest?.respond(with: received)
                    }
                    if shouldFinish {
                        loadingRequest.finishLoading()
                    }
                }
                if shouldFinish { return }
            }

            queue.async {
                if !loadingRequest.isCancelled && !loadingRequest.isFinished {
                    loadingRequest.finishLoading()
                }
            }
        } catch {
            if Task.isCancelled { return }
            queue.async {
                if !loadingRequest.isCancelled && !loadingRequest.isFinished {
                    loadingRequest.finishLoading(with: error)
                }
            }
        }
    }

    private func cachedFullDataOnQueue() async -> Data? {
        await withCheckedContinuation { continuation in
            queue.async { [weak self] in
                continuation.resume(returning: self?.fullData)
            }
        }
    }

    private func populateInfo(_ loadingRequest: AVAssetResourceLoadingRequest, totalLength: Int64, mimeType: String?) {
        dispatchPrecondition(condition: .onQueue(queue))
        self.totalLength = totalLength
        if let uti = Self.uti(forMIMEType: mimeType) { resolvedUTI = uti }
        guard let info = loadingRequest.contentInformationRequest else { return }
        info.contentType = resolvedUTI ?? fallbackUTI
        info.contentLength = totalLength
        info.isByteRangeAccessSupported = true
    }

    private func recordFullData(_ data: Data, mimeType: String?) {
        dispatchPrecondition(condition: .onQueue(queue))
        fullData = data
        totalLength = Int64(data.count)
        if let uti = Self.uti(forMIMEType: mimeType) { resolvedUTI = uti }
        chunks.removeAll()
        persistOnce(data)
    }

    private func recordSlice(_ slice: HerdrClient.MediaSliceResponse) {
        dispatchPrecondition(condition: .onQueue(queue))
        totalLength = slice.totalLength
        if let uti = Self.uti(forMIMEType: slice.contentType) { resolvedUTI = uti }
        guard !persistedToDisk, slice.totalLength > 0, slice.totalLength <= Self.maxAssembleBytes, !slice.data.isEmpty else {
            return
        }
        if (chunks[slice.rangeStart]?.count ?? 0) < slice.data.count {
            chunks[slice.rangeStart] = slice.data
        }
        // Check coverage before allocating or copying. Most paused clips remain partial.
        let sorted = chunks.sorted { $0.key < $1.key }
        var cursor: Int64 = 0
        for (start, data) in sorted {
            if start > cursor { return }
            cursor = max(cursor, start + Int64(data.count))
        }
        guard cursor == slice.totalLength else { return }
        var assembled = Data(capacity: Int(slice.totalLength))
        for (start, data) in sorted {
            let skip = assembled.count - Int(start)
            if skip < data.count { assembled.append(data.dropFirst(skip)) }
        }
        fullData = assembled
        chunks.removeAll()
        persistOnce(assembled)
    }

    private func persistOnce(_ data: Data) {
        dispatchPrecondition(condition: .onQueue(queue))
        guard !persistedToDisk else { return }
        persistedToDisk = true
        let item = self.item, storeURL = self.storeURL, server = self.server, token = self.client.token, cache = self.cache
        Task.detached(priority: .utility) {
            await cache.store(data, for: item, storeURL: storeURL, server: server, token: token)
        }
    }

    private func fulfill(_ loadingRequest: AVAssetResourceLoadingRequest, fromFullData data: Data) {
        dispatchPrecondition(condition: .onQueue(queue))
        guard !loadingRequest.isCancelled, !loadingRequest.isFinished else { return }
        populateInfo(loadingRequest, totalLength: Int64(data.count), mimeType: nil)
        if let dataRequest = loadingRequest.dataRequest {
            let offset = Int(max(0, dataRequest.currentOffset))
            if offset < data.count {
                let end = dataRequest.requestsAllDataToEndOfResource
                    ? data.count
                    : min(data.count, offset + max(0, dataRequest.requestedLength))
                if end > offset {
                    let slice = data.subdata(in: offset..<end)
                    dataRequest.respond(with: slice)
                }
            }
        }
        loadingRequest.finishLoading()
    }
}

/// AVKit supplies playback, scrubbing, volume and full-screen controls; opening a conversation never starts audio.
struct ChatVideo: View {
    let source: ChatVideoSource
    @State private var status = PlaybackStatus.loading
    @State private var attempt = 0

    fileprivate enum PlaybackStatus: Equatable { case loading, ready, failed }

    init(url: URL) {
        self.source = .url(url)
    }

    init(source: ChatVideoSource) {
        self.source = source
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 10)
        ZStack {
            ChatVideoPlayer(source: source, status: $status)
                .id(attempt)
                .accessibilityHidden(status != .ready)
                .allowsHitTesting(status == .ready)
            if status != .ready {
                AppColor.raised
                if status == .failed {
                    ChatMediaStatus(kind: .video, error: "Video preview unavailable") {
                        status = .loading
                        attempt += 1
                    }
                } else {
                    ChatMediaStatus(kind: .video)
                }
            }
        }
        .clipShape(shape)
        .overlay { shape.strokeBorder(AppColor.separator, lineWidth: 1).allowsHitTesting(false) }
        .onChange(of: source.identityKey) { _, _ in status = .loading }
    }
}

private struct ChatVideoPlayer: NSViewRepresentable {
    let source: ChatVideoSource
    @Binding var status: ChatVideo.PlaybackStatus

    @MainActor final class Coordinator {
        var sourceKey: String = ""
        var loader: HerdrVideoResourceLoader?
        var displayObservation: NSKeyValueObservation?
        var itemObservation: NSKeyValueObservation?
        var generation = UUID()

        func invalidate() {
            generation = UUID()
            displayObservation = nil
            itemObservation = nil
            loader?.cancelAll()
            loader = nil
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> AVPlayerView {
        let view = AVPlayerView()
        view.controlsStyle = .inline
        view.showsFullScreenToggleButton = true
        configure(view, coordinator: context.coordinator)
        return view
    }

    func updateNSView(_ view: AVPlayerView, context: Context) {
        guard context.coordinator.sourceKey != source.identityKey else { return }
        configure(view, coordinator: context.coordinator)
    }

    static func dismantleNSView(_ view: AVPlayerView, coordinator: Coordinator) {
        coordinator.invalidate()
        view.player?.pause()
        view.player = nil
        coordinator.sourceKey = ""
    }

    private func configure(_ view: AVPlayerView, coordinator: Coordinator) {
        coordinator.invalidate()
        view.player?.pause()
        coordinator.sourceKey = source.identityKey
        let playerItem: AVPlayerItem
        switch source {
        case .url(let url):
            playerItem = AVPlayerItem(url: url)
        case .published(_, let filename, let item, let storeURL, let server, let client):
            let loader = HerdrVideoResourceLoader(
                item: item,
                filename: filename,
                storeURL: storeURL,
                server: server,
                client: client
            )
            playerItem = AVPlayerItem(asset: loader.makeAsset())
            // Buffer just enough for instant poster frame + smooth playback start instead of eagerly
            // pulling all 6 MB across the SSH tunnel for every paused clip in the transcript.
            playerItem.preferredForwardBufferDuration = 2.0
            coordinator.loader = loader
        }
        let generation = coordinator.generation
        let status = $status
        coordinator.displayObservation = view.observe(\.isReadyForDisplay, options: [.initial, .new]) { @Sendable [weak coordinator] view, _ in
            Task { @MainActor in
                guard coordinator?.generation == generation, view.isReadyForDisplay,
                      status.wrappedValue != .failed else { return }
                status.wrappedValue = .ready
            }
        }
        coordinator.itemObservation = playerItem.observe(\.status, options: [.initial, .new]) { @Sendable [weak coordinator] item, _ in
            Task { @MainActor in
                guard coordinator?.generation == generation else { return }
                switch item.status {
                case .failed:
                    status.wrappedValue = .failed
                case .readyToPlay:
                    if let tracks = try? await item.asset.loadTracks(withMediaType: .video),
                       tracks.isEmpty, coordinator?.generation == generation,
                       status.wrappedValue != .failed {
                        // A movie container can hold audio only and will never display a video frame.
                        status.wrappedValue = .ready
                    }
                default:
                    break
                }
            }
        }
        view.player = AVPlayer(playerItem: playerItem)
    }
}

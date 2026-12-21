import AVKit
import SwiftUI
import UniformTypeIdentifiers

enum ChatMediaKind {
    case image, video

    init?(filename: String) {
        guard let type = UTType(filenameExtension: (filename as NSString).pathExtension.lowercased()) else { return nil }
        if type.conforms(to: .image) { self = .image }
        else if type.conforms(to: .movie) { self = .video }
        else { return nil }
    }
}

/// The validated file revision from the opening range request. Linked files can change
/// between seeks, so they never share the publication cache or spool.
struct LinkedVideo: Sendable {
    /// Match the bridge's video containers. A movie UTI alone also matches source files such as .ts.
    static func supports(_ filename: String) -> Bool {
        ["mp4", "m4v", "mov", "webm", "mkv", "avi", "ogv"].contains((filename as NSString).pathExtension.lowercased())
    }

    let file: LinkedBotFile
    let client: HerdrClient
    let length: Int64
    let etag: String?
}

/// Stable source identity for `ChatVideo` so unrelated SwiftUI transcript re-renders never recreate
/// `AVPlayer` or re-fetch video bytes.
enum ChatVideoSource: Equatable {
    case url(URL)
    case linked(LinkedVideo)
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
        case .linked(let video): "linked|\(video.file.id)|\(video.etag ?? "")"
        case .url(let url): "url|\(url.absoluteString)"
        case .published(let cacheKey, let filename, _, _, _, _): "published|\(cacheKey)|\(filename)"
        }
    }

    static func == (lhs: ChatVideoSource, rhs: ChatVideoSource) -> Bool {
        lhs.identityKey == rhs.identityKey
    }
}

/// Streams authenticated video ranges into AVURLAsset. Only immutable publications support
/// legacy 200 responses and replay from PublishedMediaCache.
final class HerdrVideoResourceLoader: NSObject, AVAssetResourceLoaderDelegate, @unchecked Sendable {
    static let scheme = "swarmhub-video"
    static let chunkSize = 256 * 1024

    let queue = DispatchQueue(label: "swarmhub.chat-video-loader", qos: .userInitiated)
    private let publication: (item: HerdrPublishedResult, storeURL: URL, server: HerdrServer, cache: PublishedMediaCache)?
    private let linked: LinkedVideo?
    private let resource: HerdrClient.VideoResource
    private let assetURL: URL
    private let client: HerdrClient
    private let fallbackUTI: String

    // All mutable state below is accessed strictly on `queue`.
    private var totalLength: Int64?
    private var resolvedMIME: String?
    private let spool = VideoSpool()
    private var activeTasks: [ObjectIdentifier: Task<Void, Never>] = [:]

    init(
        item: HerdrPublishedResult,
        filename: String,
        storeURL: URL,
        server: HerdrServer,
        client: HerdrClient,
        cache: PublishedMediaCache = .shared
    ) {
        publication = (item, storeURL, server, cache)
        linked = nil
        resource = .published(item.id)
        assetURL = Self.assetURL(serverID: server.id, itemID: item.id, filename: filename)
        self.client = client
        self.fallbackUTI = Self.uti(forFilename: filename)
        super.init()
    }

    init(linked video: LinkedVideo) {
        publication = nil
        linked = video
        resource = .linked(video.file)
        client = video.client
        // AVFoundation only sees an opaque identifier and extension, never the API URL or credentials.
        let ext = (video.file.name as NSString).pathExtension
        assetURL = URL(string: "\(Self.scheme)://linked/\(UUID().uuidString)")!.appendingPathExtension(ext)
        fallbackUTI = Self.uti(forFilename: video.file.name)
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
        let asset = AVURLAsset(url: assetURL)
        asset.resourceLoader.setDelegate(self, queue: queue)
        return asset
    }

    func cancelAll() {
        queue.async { [self] in
            for task in activeTasks.values { task.cancel() }
            activeTasks.removeAll()
            spool.cancel()
        }
    }

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        shouldWaitForLoadingOfRequestedResource loadingRequest: AVAssetResourceLoadingRequest
    ) -> Bool {
        dispatchPrecondition(condition: .onQueue(queue))
        let id = ObjectIdentifier(loadingRequest)
        let data = loadingRequest.dataRequest
        let start = data.map { max($0.currentOffset, $0.requestedOffset) } ?? 0
        let (endExclusive, overflow) = data.map { $0.requestedOffset.addingReportingOverflow(Int64($0.requestedLength)) }
            ?? (0, false)
        let end: Int64? = data?.requestsAllDataToEndOfResource == true ? nil : (overflow ? .max : endExclusive - 1)
        let infoOnly = end.map { $0 < start } ?? false
        let knownInfo = totalLength.map { ($0, resolvedMIME) }

        let task = Task { [weak self] in
            guard let self else { return }
            defer { queue.sync { _ = activeTasks.removeValue(forKey: id) } }
            do {
                if infoOnly, let knownInfo {
                    queue.sync { self.populateInfo(loadingRequest, totalLength: knownInfo.0, mimeType: knownInfo.1) }
                } else {
                    try await loadBytes(
                        start: infoOnly ? 0 : start, end: infoOnly ? 1 : end,
                        onInfo: { length, mimeType in
                            self.populateInfo(loadingRequest, totalLength: length, mimeType: mimeType)
                        },
                        onData: { chunk in
                            if !infoOnly, self.activeTasks[id] != nil,
                               !loadingRequest.isCancelled, !loadingRequest.isFinished {
                                loadingRequest.dataRequest?.respond(with: chunk)
                            }
                        }
                    )
                }
                finish(loadingRequest, requestID: id, error: nil)
            } catch {
                finish(loadingRequest, requestID: id, error: error)
            }
        }
        activeTasks[id] = task
        return true
    }

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        didCancel loadingRequest: AVAssetResourceLoadingRequest
    ) {
        dispatchPrecondition(condition: .onQueue(queue))
        activeTasks.removeValue(forKey: ObjectIdentifier(loadingRequest))?.cancel()
    }

    private func finish(_ request: AVAssetResourceLoadingRequest, requestID: ObjectIdentifier, error: Error?) {
        guard !Task.isCancelled else { return }
        queue.sync {
            guard activeTasks[requestID] != nil, !request.isCancelled, !request.isFinished else { return }
            if let error { request.finishLoading(with: error) }
            else { request.finishLoading() }
        }
    }

    // Callbacks are serialized on the resource-loader queue, so delivery applies backpressure
    // and AVFoundation never sees a pile of queued, video-sized chunks.
    func loadBytes(
        start: Int64, end: Int64?,
        onInfo: (Int64, String?) -> Void,
        onData: (Data) -> Void
    ) async throws {
        if let publication,
           let file = await publication.cache.cachedFileURL(for: publication.item, storeURL: publication.storeURL,
                                                            server: publication.server, token: client.token),
           let handle = try? FileHandle(forReadingFrom: file) {
            defer { try? handle.close() }
            let length = Int64(try handle.seekToEnd())
            let mime = queue.sync { resolvedMIME }
            try Task.checkCancellation()
            queue.sync { onInfo(length, mime) }
            let limit = min(length, end.map { $0 == .max ? $0 : $0 + 1 } ?? length)
            guard start < limit else { return }
            try handle.seek(toOffset: UInt64(start))
            var remaining = limit - start
            while remaining > 0 {
                try Task.checkCancellation()
                guard let chunk = try handle.read(upToCount: Int(min(Int64(Self.chunkSize), remaining))),
                      !chunk.isEmpty else { throw URLError(.cannotDecodeContentData) }
                queue.sync { onData(chunk) }
                remaining -= Int64(chunk.count)
            }
            return
        }

        let (bytes, response) = try await client.videoBytes(resource, start: start, end: end)
        let transfer = bytes.task
        defer { transfer.cancel() }
        try await withTaskCancellationHandler {
            try await consume(bytes, response: response, start: start, end: end, onInfo: onInfo, onData: onData)
        } onCancel: {
            transfer.cancel()
        }
    }

    private func consume(
        _ bytes: URLSession.AsyncBytes, response: HTTPURLResponse, start: Int64, end: Int64?,
        onInfo: (Int64, String?) -> Void, onData: (Data) -> Void
    ) async throws {
        let mime = response.mimeType
        let partial = response.statusCode == 206
        let total: Int64?
        let expectedEnd: Int64?
        if partial {
            let range = try HerdrClient.checkedRange(response, start: start, end: end)
            if let linked, range.total != linked.length || response.value(forHTTPHeaderField: "ETag") != linked.etag {
                throw HerdrClient.Failure.http(206, "The video changed on the server. Reopen it to play the new version.")
            }
            total = range.total
            expectedEnd = range.end + 1
        } else {
            // A server ignoring Range sends the complete representation from byte zero.
            let contentLength = response.value(forHTTPHeaderField: "Content-Length").flatMap { Int64($0) }
                ?? response.expectedContentLength
            total = contentLength >= 0 ? contentLength : nil
            expectedEnd = total
        }

        try Task.checkCancellation()
        if let total { queue.sync { onInfo(total, mime) } }

        let deliveryEnd = end.map { $0 == .max ? $0 : $0 + 1 } ?? .max
        let cacheable = publication != nil && (total.map { $0 <= VideoSpool.limit } ?? true)
        var position = partial ? start : 0
        // For a large 200 fallback we can stop once the seek is satisfied.
        let stop = !partial && !cacheable ? min(deliveryEnd, expectedEnd ?? .max) : expectedEnd
        let firstChunkSize = Self.chunkSize / 4
        var chunk = Data(capacity: firstChunkSize)
        var flushAt = Int(min(Int64(firstChunkSize), (stop ?? .max) - position))

        func flush() throws {
            try Task.checkCancellation()
            let next = position + Int64(chunk.count)
            guard expectedEnd.map({ next <= $0 }) ?? true else { throw URLError(.cannotDecodeContentData) }
            queue.sync {
                let from = max(start, position)
                let to = min(deliveryEnd, next)
                if from < to {
                    if from == position && to == next { onData(chunk) }
                    else { onData(chunk.subdata(in: Int(from - position)..<Int(to - position))) }
                }
                if cacheable { spool.write(chunk, offset: position) }
            }
            position = next
            flushAt = Int(min(Int64(Self.chunkSize), (stop ?? .max) - position))
            chunk = Data(capacity: flushAt)
        }

        if flushAt > 0 {
            for try await byte in bytes {
                chunk.append(byte)
                if chunk.count == flushAt {
                    try flush()
                    if flushAt == 0 { break }
                }
            }
        }
        if !chunk.isEmpty { try flush() }
        try Task.checkCancellation()
        if let stop, position != stop { throw URLError(.cannotDecodeContentData) }
        let length = total ?? position
        if total == nil { queue.sync { onInfo(length, mime) } }
        if cacheable, let publication, let file = queue.sync(execute: { spool.takeCompleted(length: length) }) {
            defer { try? FileManager.default.removeItem(at: file) }
            await publication.cache.storeVideo(at: file, length: length, for: publication.item,
                                               storeURL: publication.storeURL, server: publication.server, token: client.token)
        }
    }

    private func populateInfo(_ loadingRequest: AVAssetResourceLoadingRequest, totalLength: Int64, mimeType: String?) {
        dispatchPrecondition(condition: .onQueue(queue))
        guard activeTasks[ObjectIdentifier(loadingRequest)] != nil,
              !loadingRequest.isFinished, !loadingRequest.isCancelled else { return }
        self.totalLength = totalLength
        if let mimeType { resolvedMIME = mimeType }
        guard let info = loadingRequest.contentInformationRequest else { return }
        info.contentType = Self.uti(forMIMEType: resolvedMIME) ?? fallbackUTI
        info.contentLength = totalLength
        info.isByteRangeAccessSupported = true
    }

    /// Sparse, private staging file shared by overlapping AVFoundation reads. Only complete coverage is published.
    private final class VideoSpool {
        static let limit: Int64 = 64 * 1024 * 1024
        private var file: (URL, FileHandle)?
        private var coverage: [Range<Int64>] = []
        private var disabled = false

        deinit { discard() }

        func write(_ data: Data, offset: Int64) {
            guard !disabled, !data.isEmpty, offset + Int64(data.count) <= Self.limit else { return }
            do {
                if file == nil {
                    let url = FileManager.default.temporaryDirectory.appending(path: "swarmhub-video-\(UUID().uuidString)")
                    guard FileManager.default.createFile(atPath: url.path, contents: nil, attributes: [.posixPermissions: 0o600]) else {
                        disabled = true
                        return
                    }
                    do { file = (url, try FileHandle(forWritingTo: url)) }
                    catch { try? FileManager.default.removeItem(at: url); throw error }
                }
                guard let (_, handle) = file else { return }
                try handle.seek(toOffset: UInt64(offset))
                try handle.write(contentsOf: data)
                var range = offset..<(offset + Int64(data.count))
                let first = coverage.firstIndex { $0.upperBound >= range.lowerBound } ?? coverage.endIndex
                var last = first
                while last < coverage.endIndex, coverage[last].lowerBound <= range.upperBound {
                    range = min(range.lowerBound, coverage[last].lowerBound)..<max(range.upperBound, coverage[last].upperBound)
                    last += 1
                }
                coverage.replaceSubrange(first..<last, with: [range])
            } catch {
                disabled = true
                discard()
            }
        }

        func takeCompleted(length: Int64) -> URL? {
            guard coverage.count == 1, coverage.first == 0..<length, let (url, handle) = file else { return nil }
            disabled = true
            do { try handle.close() }
            catch { discard(); return nil }
            file = nil
            return url
        }

        func cancel() {
            disabled = true
            discard()
        }

        private func discard() {
            if let (url, handle) = file {
                try? handle.close()
                try? FileManager.default.removeItem(at: url)
                file = nil
            }
        }
    }
}

/// Retains playback while a card moves between its inline and theater views.
@MainActor final class ChatVideoPlayback {
    fileprivate var player: AVPlayer?
    fileprivate var loader: HerdrVideoResourceLoader?
    fileprivate weak var view: AVPlayerView?

    func pause() { player?.pause() }

    fileprivate func reset() {
        pause()
        loader?.cancelAll()
        loader = nil
        player = nil
    }

    deinit { loader?.cancelAll() }
}

/// AVKit supplies playback, scrubbing, volume and full-screen controls; the attachment card mounts this view on demand.
struct ChatVideo: View {
    let source: ChatVideoSource
    let autoplay: Bool
    let playback: ChatVideoPlayback?
    let onMetadata: (@MainActor @Sendable (ChatVideoDetails) -> Void)?
    @State private var status = PlaybackStatus.loading
    @State private var attempt = 0

    fileprivate enum PlaybackStatus: Equatable { case loading, ready, failed }

    init(url: URL, autoplay: Bool = false) {
        self.init(source: .url(url), autoplay: autoplay)
    }

    init(source: ChatVideoSource, autoplay: Bool = false, playback: ChatVideoPlayback? = nil, onMetadata: (@MainActor @Sendable (ChatVideoDetails) -> Void)? = nil) {
        self.source = source
        self.autoplay = autoplay
        self.playback = playback
        self.onMetadata = onMetadata
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 10)
        ZStack {
            ChatVideoPlayer(source: source, autoplay: autoplay, playback: playback, onMetadata: onMetadata, status: $status)
                .id(attempt)
                .accessibilityHidden(status != .ready)
                .allowsHitTesting(status == .ready)
            if status != .ready {
                AppColor.raised
                if status == .failed {
                    ChatMediaStatus(kind: .video, error: "Video preview unavailable") {
                        playback?.reset()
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
    let autoplay: Bool
    let playback: ChatVideoPlayback?
    let onMetadata: (@MainActor @Sendable (ChatVideoDetails) -> Void)?
    @Binding var status: ChatVideo.PlaybackStatus

    @MainActor final class Coordinator {
        var sourceKey: String = ""
        var loader: HerdrVideoResourceLoader?
        var sharedPlayback: ChatVideoPlayback?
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
        if let shared = coordinator.sharedPlayback {
            if shared.view === view { shared.view = nil }
        } else {
            view.player?.pause()
        }
        view.player = nil
        coordinator.sharedPlayback = nil
        coordinator.sourceKey = ""
    }

    private func configure(_ view: AVPlayerView, coordinator: Coordinator) {
        coordinator.invalidate()
        if coordinator.sharedPlayback == nil { view.player?.pause() }
        coordinator.sharedPlayback = playback
        coordinator.sourceKey = source.identityKey
        let player: AVPlayer
        let playerItem: AVPlayerItem
        let isNewPlayer: Bool
        if let sharedPlayer = playback?.player, let sharedItem = sharedPlayer.currentItem {
            player = sharedPlayer
            playerItem = sharedItem
            isNewPlayer = false
        } else {
            playerItem = makePlayerItem(coordinator: coordinator)
            player = AVPlayer(playerItem: playerItem)
            playback?.player = player
            isNewPlayer = true
        }
        if let playback {
            if playback.view !== view { playback.view?.player = nil }
            playback.view = view
        }
        let generation = coordinator.generation
        let status = $status
        let onMetadata = onMetadata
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
                    if let onMetadata {
                        let details = await ChatVideoDetails.read(item.asset)
                        if coordinator?.generation == generation { onMetadata(details) }
                    }
                default:
                    break
                }
            }
        }
        view.player = player
        if autoplay, isNewPlayer { player.play() }
    }

    private func makePlayerItem(coordinator: Coordinator) -> AVPlayerItem {
        let loader: HerdrVideoResourceLoader
        switch source {
        case .url(let url):
            return AVPlayerItem(url: url)
        case .linked(let video):
            loader = HerdrVideoResourceLoader(linked: video)
        case .published(_, let filename, let item, let storeURL, let server, let client):
            loader = HerdrVideoResourceLoader(
                item: item,
                filename: filename,
                storeURL: storeURL,
                server: server,
                client: client
            )
        }
        let playerItem = AVPlayerItem(asset: loader.makeAsset())
        playerItem.preferredForwardBufferDuration = 2.0
        if let playback {
            playback.loader = loader
        } else {
            coordinator.loader = loader
        }
        return playerItem
    }
}

struct ChatVideoDetails: Sendable {
    var duration: String?
    var resolution: String?

    static func read(_ asset: AVAsset) async -> Self {
        var result = Self()
        if let time = try? await asset.load(.duration), time.seconds.isFinite,
           time.seconds >= 0, time.seconds < Double(Int.max) {
            let seconds = Int(time.seconds)
            result.duration = String(format: "%lld:%02lld", Int64(seconds / 60), Int64(seconds % 60))
        }
        if let tracks = try? await asset.loadTracks(withMediaType: .video),
           let track = tracks.first,
           let (size, transform) = try? await track.load(.naturalSize, .preferredTransform) {
            let bounds = CGRect(origin: .zero, size: size).applying(transform)
            if bounds.width.isFinite, bounds.height.isFinite,
               bounds.width > 0, bounds.height > 0,
               bounds.width < CGFloat(Int.max), bounds.height < CGFloat(Int.max) {
                result.resolution = "\(Int(bounds.width.rounded())) × \(Int(bounds.height.rounded()))"
            }
        }
        return result
    }
}

actor ChatLocalVideoPosters {
    struct Preview: Sendable {
        let image: CGImage?
        let details: ChatVideoDetails
    }

    private final class Entry {
        let preview: Preview
        init(_ preview: Preview) { self.preview = preview }
    }

    static let shared = ChatLocalVideoPosters()
    private let cache: NSCache<NSString, Entry> = {
        let cache = NSCache<NSString, Entry>()
        cache.totalCostLimit = 24 * 1024 * 1024
        cache.countLimit = 64
        return cache
    }()

    func preview(_ file: URL) async -> Preview {
        let values = try? file.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey])
        let key = "\(values?.contentModificationDate?.timeIntervalSince1970 ?? 0)/\(values?.fileSize ?? 0)/\(file.path)" as NSString
        if let hit = cache.object(forKey: key) { return hit.preview }
        let asset = AVURLAsset(url: file)
        let generator = AVAssetImageGenerator(asset: asset)
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: 840, height: 480)
        let image = try? await generator.image(at: .zero).image
        let details = await ChatVideoDetails.read(asset)
        let preview = Preview(image: image, details: details)
        if let image { cache.setObject(Entry(preview), forKey: key, cost: image.bytesPerRow * image.height) }
        return preview
    }
}

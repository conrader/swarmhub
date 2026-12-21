import AVFoundation
import AVKit
import SwiftUI
import UniformTypeIdentifiers

/// Streams authenticated byte-range video chunks from `WorkspaceAPI` directly into `AVURLAsset`
/// without buffering large (>8 MB) videos in memory or exposing server credentials to AVFoundation.
final class WorkspaceVideoResourceLoader: NSObject, AVAssetResourceLoaderDelegate, @unchecked Sendable {
    static let scheme = "swarmhub-video"
    static let chunkSize = 256 * 1024

    let queue = DispatchQueue(label: "swarmhub.ios.video-loader", qos: .userInitiated)
    let video: ProbedWorkspaceVideo
    let api: WorkspaceAPI
    let assetURL: URL
    private let fallbackUTI: String

    // All mutable state below is accessed strictly on `queue`.
    private var totalLength: Int64?
    private var resolvedMIME: String?
    private var activeTasks: [ObjectIdentifier: Task<Void, Never>] = [:]

    init(video: ProbedWorkspaceVideo, api: WorkspaceAPI) {
        self.video = video
        self.api = api
        let ext = (video.filename as NSString).pathExtension.lowercased()
        let base = URL(string: "\(Self.scheme)://stream/\(UUID().uuidString)")!
        self.assetURL = ext.isEmpty ? base : base.appendingPathExtension(ext)
        self.fallbackUTI = Self.uti(forFilename: video.filename)
        self.totalLength = video.length
        self.resolvedMIME = video.contentType
        super.init()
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
              let type = UTType(mimeType: raw)
        else { return nil }
        return type.identifier
    }

    func makeAsset() -> AVURLAsset {
        let asset = AVURLAsset(url: assetURL)
        asset.resourceLoader.setDelegate(self, queue: queue)
        return asset
    }

    func cancelAll() {
        queue.async { [self] in
            for task in activeTasks.values {
                task.cancel()
            }
            activeTasks.removeAll()
        }
    }

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        shouldWaitForLoadingOfRequestedResource loadingRequest: AVAssetResourceLoadingRequest
    ) -> Bool {
        dispatchPrecondition(condition: .onQueue(queue))
        let id = ObjectIdentifier(loadingRequest)
        let dataRequest = loadingRequest.dataRequest
        let start = dataRequest.map { max($0.currentOffset, $0.requestedOffset) } ?? 0
        let (endExclusive, overflow) = dataRequest.map {
            $0.requestedOffset.addingReportingOverflow(Int64($0.requestedLength))
        } ?? (0, false)
        let end: Int64? = dataRequest?.requestsAllDataToEndOfResource == true
            ? nil
            : (overflow ? .max : endExclusive - 1)
        let infoOnly = end.map { $0 < start } ?? false
        let knownInfo = totalLength.map { ($0, resolvedMIME) }

        let task = Task { [weak self] in
            guard let self else { return }
            defer { queue.sync { _ = activeTasks.removeValue(forKey: id) } }
            do {
                if infoOnly, let knownInfo {
                    queue.sync {
                        self.populateInfo(loadingRequest, totalLength: knownInfo.0, mimeType: knownInfo.1)
                    }
                } else {
                    try await loadBytes(
                        start: infoOnly ? 0 : start,
                        end: infoOnly ? 1 : end,
                        onInfo: { length, mimeType in
                            self.populateInfo(loadingRequest, totalLength: length, mimeType: mimeType)
                        },
                        onData: { chunk in
                            if !infoOnly,
                               self.activeTasks[id] != nil,
                               !loadingRequest.isCancelled,
                               !loadingRequest.isFinished
                            {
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
            if let error {
                request.finishLoading(with: error)
            } else {
                request.finishLoading()
            }
        }
    }

    /// Fetches and progressively delivers a byte range. Callbacks execute serialized on `queue`.
    func loadBytes(
        start: Int64,
        end: Int64?,
        onInfo: (Int64, String?) -> Void,
        onData: (Data) -> Void
    ) async throws {
        let (bytes, response) = try await api.videoRangeBytes(for: video.target, start: start, end: end)
        let transfer = bytes.task
        defer { transfer.cancel() }
        try await withTaskCancellationHandler {
            try await consume(
                bytes,
                response: response,
                start: start,
                end: end,
                onInfo: onInfo,
                onData: onData
            )
        } onCancel: {
            transfer.cancel()
        }
    }

    private func consume(
        _ bytes: URLSession.AsyncBytes,
        response: HTTPURLResponse,
        start: Int64,
        end: Int64?,
        onInfo: (Int64, String?) -> Void,
        onData: (Data) -> Void
    ) async throws {
        let mime = response.mimeType
        let partial = response.statusCode == 206
        let total: Int64?
        let expectedEnd: Int64?

        if partial {
            let range = try WorkspaceAPI.checkedRange(response, start: start, end: end)
            if video.target.isMutableLinkedFile,
               range.total != video.length || response.value(forHTTPHeaderField: "ETag") != video.etag
            {
                throw WorkspaceAPI.Failure.http(
                    206,
                    "The video changed on the server. Reopen it to play the new version."
                )
            }
            total = range.total
            expectedEnd = range.end + 1
        } else {
            let contentLength = response.value(forHTTPHeaderField: "Content-Length").flatMap(Int64.init)
                ?? response.expectedContentLength
            total = contentLength >= 0 ? contentLength : nil
            expectedEnd = total
        }

        try Task.checkCancellation()
        if let total {
            queue.sync { onInfo(total, mime) }
        }

        let deliveryEnd = end.map { $0 == .max ? $0 : $0 + 1 } ?? .max
        var position = partial ? start : 0
        let stop = !partial ? min(deliveryEnd, expectedEnd ?? .max) : expectedEnd
        let firstChunkSize = Self.chunkSize / 4
        var chunk = Data(capacity: firstChunkSize)
        var flushAt = Int(min(Int64(firstChunkSize), (stop ?? .max) - position))

        func flush() throws {
            try Task.checkCancellation()
            let next = position + Int64(chunk.count)
            guard expectedEnd.map({ next <= $0 }) ?? true else {
                throw URLError(.cannotDecodeContentData)
            }
            queue.sync {
                let from = max(start, position)
                let to = min(deliveryEnd, next)
                if from < to {
                    if from == position && to == next {
                        onData(chunk)
                    } else {
                        onData(chunk.subdata(in: Int(from - position)..<Int(to - position)))
                    }
                }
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
        if let stop, position != stop {
            throw URLError(.cannotDecodeContentData)
        }
        if total == nil {
            queue.sync { onInfo(position, mime) }
        }
    }

    private func populateInfo(
        _ loadingRequest: AVAssetResourceLoadingRequest,
        totalLength: Int64,
        mimeType: String?
    ) {
        dispatchPrecondition(condition: .onQueue(queue))
        guard activeTasks[ObjectIdentifier(loadingRequest)] != nil,
              !loadingRequest.isFinished,
              !loadingRequest.isCancelled
        else { return }
        self.totalLength = totalLength
        if let mimeType { resolvedMIME = mimeType }
        guard let info = loadingRequest.contentInformationRequest else { return }
        info.contentType = Self.uti(forMIMEType: resolvedMIME) ?? fallbackUTI
        info.contentLength = totalLength
        info.isByteRangeAccessSupported = true
    }
}

enum VideoPlaybackStatus: Equatable, Sendable {
    case loading
    case ready
    case failed(String)
}

/// Native iOS `AVPlayerViewController` backed by `WorkspaceVideoResourceLoader` for true byte-range streaming & seeking.
struct StreamingVideoPlayerView: UIViewControllerRepresentable {
    let video: ProbedWorkspaceVideo
    let api: WorkspaceAPI
    @Binding var status: VideoPlaybackStatus

    @MainActor final class Coordinator {
        var identity: String = ""
        var loader: WorkspaceVideoResourceLoader?
        var player: AVPlayer?
        var statusObservation: NSKeyValueObservation?
        var generation = UUID()

        func tearDown() {
            generation = UUID()
            statusObservation = nil
            player?.pause()
            player?.replaceCurrentItem(with: nil)
            player = nil
            loader?.cancelAll()
            loader = nil
            identity = ""
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeUIViewController(context: Context) -> AVPlayerViewController {
        let controller = AVPlayerViewController()
        controller.allowsPictureInPicturePlayback = false
        controller.showsPlaybackControls = true
        configure(controller, coordinator: context.coordinator)
        return controller
    }

    func updateUIViewController(_ controller: AVPlayerViewController, context: Context) {
        let key = "\(video.target.streamRoute)|\(video.etag ?? "")|\(video.length)"
        guard context.coordinator.identity != key else { return }
        configure(controller, coordinator: context.coordinator)
    }

    static func dismantleUIViewController(_ controller: AVPlayerViewController, coordinator: Coordinator) {
        controller.player = nil
        coordinator.tearDown()
    }

    private func configure(_ controller: AVPlayerViewController, coordinator: Coordinator) {
        coordinator.tearDown()
        let key = "\(video.target.streamRoute)|\(video.etag ?? "")|\(video.length)"
        coordinator.identity = key

        try? AVAudioSession.sharedInstance().setCategory(.playback, mode: .moviePlayback)
        try? AVAudioSession.sharedInstance().setActive(true)

        let loader = WorkspaceVideoResourceLoader(video: video, api: api)
        let asset = loader.makeAsset()
        let item = AVPlayerItem(asset: asset)
        item.preferredForwardBufferDuration = 2.0
        let player = AVPlayer(playerItem: item)
        player.automaticallyWaitsToMinimizeStalling = true

        coordinator.loader = loader
        coordinator.player = player

        let generation = coordinator.generation
        let statusBinding = $status
        coordinator.statusObservation = item.observe(\.status, options: [.initial, .new]) { @Sendable [weak coordinator] observedItem, _ in
            let itemStatus = observedItem.status
            let errorMessage = observedItem.error?.localizedDescription
            Task { @MainActor in
                guard coordinator?.generation == generation else { return }
                switch itemStatus {
                case .readyToPlay:
                    statusBinding.wrappedValue = .ready
                    coordinator?.player?.play()
                case .failed:
                    statusBinding.wrappedValue = .failed(
                        errorMessage ?? "This video format or codec cannot be played on iOS."
                    )
                default:
                    break
                }
            }
        }

        controller.player = player
    }
}

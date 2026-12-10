import AppKit
import AVKit
import SwiftUI
import Testing
@testable import AgentApp

/// Minimal HTTP/1.1 mock protocol supporting custom response headers (206 Partial Content, Content-Range, Accept-Ranges).
private final class RangeMockURLProtocol: URLProtocol, @unchecked Sendable {
    struct Reply: Sendable {
        let status: Int
        let headers: [String: String]
        let body: Data
    }

    typealias Handler = @Sendable (URLRequest) -> Reply?
    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: Handler] = [:]
    nonisolated(unsafe) private static var logs: [String: [URLRequest]] = [:]

    static let stops = AwaitableLog<String>()
    static let starts = AwaitableLog<String>()

    static func serve(_ handler: @escaping Handler) -> (host: String, session: URLSession) {
        let host = "range-\(UUID().uuidString.lowercased()).test"
        lock.lock()
        handlers[host] = handler
        logs[host] = []
        lock.unlock()
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [RangeMockURLProtocol.self]
        return (host, URLSession(configuration: config))
    }

    static func recorded(_ host: String) -> [URLRequest] {
        lock.lock()
        defer { lock.unlock() }
        return logs[host] ?? []
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let host = request.url?.host ?? ""
        Self.lock.lock()
        let handler = Self.handlers[host]
        Self.logs[host, default: []].append(request)
        Self.lock.unlock()

        Self.starts.append(host)
        guard let reply = handler?(request) else { return }
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: reply.status,
            httpVersion: "HTTP/1.1",
            headerFields: reply.headers
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        if !reply.body.isEmpty {
            client?.urlProtocol(self, didLoad: reply.body)
        }
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {
        if let host = request.url?.host { Self.stops.append(host) }
    }
}

@Suite struct MediaPreviewPerformanceTests {
    @Test func dedicatedMediaSessionIsIsolatedFromURLSessionShared() {
        #expect(HerdrClient.mediaSession !== URLSession.shared)
        #expect(HerdrClient.mediaSession.configuration.httpMaximumConnectionsPerHost >= 4)

        let defaultClient = HerdrClient(baseURL: URL(string: "http://127.0.0.1:8787")!, token: "tok")
        #expect(defaultClient.effectiveMediaSession === HerdrClient.mediaSession)

        let customSession = URLSession(configuration: .ephemeral)
        let injectedClient = HerdrClient(baseURL: URL(string: "http://127.0.0.1:8787")!, token: "tok", session: customSession)
        #expect(injectedClient.effectiveMediaSession === customSession)
    }

    @Test func parsesContentRangeHeadersCleanly() {
        let parsed = HerdrClient.parseContentRange("bytes 0-65535/6289673")
        #expect(parsed?.start == 0)
        #expect(parsed?.end == 65535)
        #expect(parsed?.total == 6289673)
        #expect(HerdrClient.parseContentRange("bytes */6289673") == nil)
        #expect(HerdrClient.parseContentRange("invalid") == nil)
        #expect(HerdrClient.parseContentRange(nil) == nil)
    }

    @Test func publishedFileSliceRejects206WithoutValidContentRange() async throws {
        let missingHeaderServer = RangeMockURLProtocol.serve { _ in
            RangeMockURLProtocol.Reply(
                status: 206,
                headers: ["Content-Type": "video/mp4"],
                body: Data("partial".utf8)
            )
        }
        let missingClient = HerdrClient(
            baseURL: URL(string: "http://\(missingHeaderServer.host)")!,
            token: "tok",
            session: missingHeaderServer.session
        )
        do {
            _ = try await missingClient.publishedFileSlice(id: 7, range: 0...6)
            Issue.record("Expected 206 without Content-Range to throw HerdrClient.Failure")
        } catch let error as HerdrClient.Failure {
            if case .http(206, _) = error {} else {
                Issue.record("Unexpected Failure case: \(error)")
            }
        }

        let malformedHeaderServer = RangeMockURLProtocol.serve { _ in
            RangeMockURLProtocol.Reply(
                status: 206,
                headers: ["Content-Type": "video/mp4", "Content-Range": "bytes */100"],
                body: Data("partial".utf8)
            )
        }
        let malformedClient = HerdrClient(
            baseURL: URL(string: "http://\(malformedHeaderServer.host)")!,
            token: "tok",
            session: malformedHeaderServer.session
        )
        do {
            _ = try await malformedClient.publishedFileSlice(id: 7, range: 0...6)
            Issue.record("Expected 206 with malformed Content-Range to throw HerdrClient.Failure")
        } catch let error as HerdrClient.Failure {
            if case .http(206, _) = error {} else {
                Issue.record("Unexpected Failure case: \(error)")
            }
        }
    }

    @Test func partialVideoReadsAreReusedOnlyForTheSameArtifactAndCredential() async throws {
        let http = RangeMockURLProtocol.serve { _ in
            .init(status: 206, headers: ["Content-Range": "bytes 0-1/1048576"], body: Data([1, 2]))
        }
        let store = temporaryStore()
        defer { try? FileManager.default.removeItem(at: store.deletingLastPathComponent()) }
        let cache = PublishedMediaCache(directory: store.deletingLastPathComponent().appending(path: "cache"))
        let server = HerdrServer(id: "video", name: "Video", kind: .address, address: "http://\(http.host)")
        let endpoint = try #require(URL(string: server.address))
        let item = try #require(HerdrPublishedResult(.init(id: 7, kind: "artifact", text: "", detail: "clip.mp4")))

        for token in ["same", "same", "other"] {
            let client = HerdrClient(baseURL: endpoint, token: token, session: http.session)
            let key = PublishedMediaCache.cacheKey(for: item, storeURL: store, server: server, token: token)
            let result = try await cache.videoSlice(cacheKey: key, id: item.id, range: 0...1, client: client)
            #expect(result.data == Data([1, 2]))
            #expect(await cache.cachedFileURL(for: item, storeURL: store, server: server, token: token) == nil)
        }
        #expect(RangeMockURLProtocol.recorded(http.host).count == 2)
    }

    @Test func publishedFileSliceRejectsMismatchedRangeBodies() async throws {
        let http = RangeMockURLProtocol.serve { _ in
            .init(status: 206, headers: ["Content-Range": "bytes 0-9/100"], body: Data([1, 2]))
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "tok", session: http.session)
        await #expect(throws: HerdrClient.Failure.self) {
            _ = try await client.publishedFileSlice(id: 7, range: 0...9)
        }
    }

    @Test func publishedMediaCacheCancelsRangeDownloadWhenItsOnlyWaiterCancels() async throws {
        let http = RangeMockURLProtocol.serve { _ in nil }
        defer { http.session.invalidateAndCancel() }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "tok", session: http.session)
        let cache = PublishedMediaCache()
        let waiter = Task { try await cache.videoSlice(cacheKey: "clip", id: 7, range: 0...6, client: client) }
        defer { waiter.cancel() }

        try await RangeMockURLProtocol.starts.wait { $0.contains(http.host) }
        waiter.cancel()
        try await RangeMockURLProtocol.stops.wait { $0.contains(http.host) }
        switch await waiter.result {
        case .failure(let error): #expect(error is CancellationError)
        case .success: Issue.record("The cancelled waiter returned a response")
        }
    }

    @Test func publishedMediaCacheCoalescesConcurrentFetchesUsesExtensionAndServesThumbnails() async throws {
        let store = temporaryStore()
        let dir = store.deletingLastPathComponent().appending(path: "media-cache")
        defer { try? FileManager.default.removeItem(at: dir.deletingLastPathComponent()) }

        let thumbPayload = Data("small-thumb".utf8)
        let fullPayload = Data("full-resolution-image-bytes".utf8)
        let http = MockHTTPProtocol.serve { req in
            switch req.url?.path {
            case "/api/library/files/71/download":
                (200, MockHTTPProtocol.Delayed(after: .milliseconds(80), status: 200, body: fullPayload))
            case "/api/library/files/72/image":
                (200, thumbPayload)
            case "/api/library/files/72/download":
                (200, fullPayload)
            default:
                (404, [:])
            }
        }
        let server = HerdrServer(id: "s1", name: "Studio", kind: .address, address: "http://\(http.host)")
        let client = HerdrClient(baseURL: URL(string: server.address)!, token: "tok", session: http.session)
        let cache = PublishedMediaCache(directory: dir)

        let videoItem = try #require(HerdrPublishedResult(.init(id: 71, kind: "artifact", text: "", detail: "clip.mp4")))
        let msg = UUID()

        // Concurrent downloads for the same artifact coalesce into one HTTP request.
        async let u1 = cache.fileURL(for: videoItem, in: msg, storeURL: store, server: server, client: client)
        async let u2 = cache.fileURL(for: videoItem, in: msg, storeURL: store, server: server, client: client)
        let (firstURL, secondURL) = try await (u1, u2)
        #expect(firstURL == secondURL)
        #expect(firstURL.pathExtension == "mp4")
        #expect(try Data(contentsOf: firstURL) == fullPayload)
        let videoHits = MockHTTPProtocol.recorded(http.host).filter { $0.url?.path == "/api/library/files/71/download" }
        #expect(videoHits.count == 1)

        // Cached lookup hits disk directly with zero extra network calls.
        let cached = await cache.cachedFileURL(for: videoItem, storeURL: store, server: server, token: client.token)
        #expect(cached == firstURL)

        // Image preview prefers fast server thumbnail endpoint and caches it on disk.
        let pngItem = try #require(HerdrPublishedResult(.init(id: 72, kind: "artifact", text: "", detail: "hero.png")))
        let thumbURL = try await cache.imagePreviewURL(for: pngItem, maxPixels: 840, in: msg, storeURL: store, server: server, client: client)
        #expect(thumbURL.pathExtension == "png")
        #expect(try Data(contentsOf: thumbURL) == thumbPayload)
        let thumbHits = MockHTTPProtocol.recorded(http.host).filter { $0.url?.path == "/api/library/files/72/image" }
        #expect(thumbHits.count == 1)
        // Second call hits cache with zero extra requests.
        _ = try await cache.imagePreviewURL(for: pngItem, maxPixels: 840, in: msg, storeURL: store, server: server, client: client)
        #expect(MockHTTPProtocol.recorded(http.host).filter { $0.url?.path == "/api/library/files/72/image" }.count == 1)
    }

    @Test func remoteImageCachePersistsAndDeduplicatesExternalImages() async throws {
        let dir = FileManager.default.temporaryDirectory.appending(path: "remote-img-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let body = Data("png-bytes".utf8)
        let http = MockHTTPProtocol.serve { _ in (200, body) }
        let cache = PublishedMediaCache(directory: dir)
        let url = URL(string: "http://\(http.host)/banner.png")!

        let first = try await cache.remoteImageURL(for: url, session: http.session)
        let second = try await cache.remoteImageURL(for: url, session: http.session)
        #expect(first == second)
        #expect(try Data(contentsOf: first) == body)
        #expect(MockHTTPProtocol.recorded(http.host).count == 1)
    }

    @Test func preparedImageCacheDownsamplesLargeImagesOffMainThread() async throws {
        let dir = FileManager.default.temporaryDirectory.appending(path: "downsample-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let rep = try #require(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 2000, pixelsHigh: 1000,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        let png = try #require(rep.representation(using: .png, properties: [:]))
        let file = dir.appending(path: "4k-render.png")
        try png.write(to: file)

        let downsampled = try #require(await PreparedImageCache.shared.image(.file(file), pixels: 320))
        #expect(downsampled.width <= 320)
        #expect(downsampled.height <= 160)
    }

    @MainActor @Test func videoResourceLoaderStreams206RangesAndSurvivesSwiftUIRerendersWithoutRefetch() async throws {
        let clipURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appending(path: "Fixtures/chat-media/clip.mp4")
        let clipData = try Data(contentsOf: clipURL)
        let total = clipData.count

        let rangeServer = RangeMockURLProtocol.serve { req in
            if let rangeHeader = req.value(forHTTPHeaderField: "Range"),
               rangeHeader.hasPrefix("bytes=") {
                let spec = rangeHeader.dropFirst(6)
                let bounds = spec.split(separator: "-", maxSplits: 1)
                let start = Int(bounds[0]) ?? 0
                let end = min(total - 1, bounds.count > 1 && !bounds[1].isEmpty ? (Int(bounds[1]) ?? total - 1) : total - 1)
                let slice = clipData.subdata(in: start..<(end + 1))
                return RangeMockURLProtocol.Reply(
                    status: 206,
                    headers: [
                        "Content-Type": "video/mp4",
                        "Accept-Ranges": "bytes",
                        "Content-Range": "bytes \(start)-\(end)/\(total)",
                        "Content-Length": "\(slice.count)",
                    ],
                    body: slice
                )
            }
            return RangeMockURLProtocol.Reply(
                status: 200,
                headers: ["Content-Type": "video/mp4", "Accept-Ranges": "bytes", "Content-Length": "\(total)"],
                body: clipData
            )
        }

        let storeURL = temporaryStore()
        defer { try? FileManager.default.removeItem(at: storeURL.deletingLastPathComponent()) }
        let server = HerdrServer(id: "stream-srv", name: "Stream", kind: .address, address: "http://\(rangeServer.host)")
        let client = HerdrClient(baseURL: URL(string: server.address)!, token: "tok", session: rangeServer.session)
        let item = try #require(HerdrPublishedResult(.init(id: 99, kind: "artifact", text: "", detail: "clip.mp4")))
        let key = PublishedMediaCache.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token)
        let videoSource = ChatVideoSource.published(
            cacheKey: key, filename: item.title, item: item, storeURL: storeURL, server: server, client: client
        )

        final class RerenderDriver: ObservableObject {
            @Published var tick = 0
        }
        struct HostView: View {
            @ObservedObject var driver: RerenderDriver
            let source: ChatVideoSource
            var body: some View {
                VStack {
                    Text("tick-\(driver.tick)")
                    ChatVideo(source: source).frame(width: 320, height: 180)
                }
            }
        }

        _ = NSApplication.shared
        let driver = RerenderDriver()
        let host = NSHostingView(rootView: HostView(driver: driver, source: videoSource))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 360, height: 240),
            styleMask: [.borderless], backing: .buffered, defer: true
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.contentView = nil; window.close() }

        func findPlayerView(in view: NSView) -> AVPlayerView? {
            if let pv = view as? AVPlayerView { return pv }
            for sub in view.subviews { if let found = findPlayerView(in: sub) { return found } }
            return nil
        }

        try await waitUntil {
            host.layoutSubtreeIfNeeded()
            return findPlayerView(in: host)?.player?.currentItem?.status == .readyToPlay
        }
        let playerView = try #require(findPlayerView(in: host))
        let originalPlayer = try #require(playerView.player)
        let requestsBeforeRerender = RangeMockURLProtocol.recorded(rangeServer.host)
        #expect(!requestsBeforeRerender.isEmpty)
        #expect(requestsBeforeRerender.allSatisfy { $0.value(forHTTPHeaderField: "Range") != nil })

        // Trigger unrelated SwiftUI transcript re-renders: AVPlayer instance must NOT be recreated or re-fetched.
        for i in 1...5 {
            driver.tick = i
            host.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(findPlayerView(in: host)?.player === originalPlayer)
        #expect(RangeMockURLProtocol.recorded(rangeServer.host).count == requestsBeforeRerender.count)

        // Verify Range-streamed playback actually advances time.
        originalPlayer.play()
        try await waitUntil { originalPlayer.currentTime().seconds > 0 }
        originalPlayer.pause()
    }
}

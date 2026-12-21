import AppKit
import AVKit
import SwiftUI
import Testing
@testable import AgentApp

/// Minimal HTTP/1.1 mock protocol supporting custom response headers (206 Partial Content, Content-Range, Accept-Ranges).
final class RangeMockURLProtocol: URLProtocol, @unchecked Sendable {
    struct Reply: Sendable {
        let status: Int
        let headers: [String: String]
        let body: Data
        var finishes = true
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
        if reply.finishes { client?.urlProtocolDidFinishLoading(self) }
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

    @MainActor @Test func clickingRemoteVideoStreamsIntoTheResultSheetBeforeEOF() async throws {
        // Generate a valid large movie by appending an MP4 free-space box to the tiny playable fixture.
        // Leave long reads outstanding after the first chunk, so readiness requires progressive delivery.
        let source = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
            .appending(path: "Fixtures/chat-media/clip.mp4")
        let clip = try Data(contentsOf: source)
        let prefix = clip + Data([0, 160, 0, 0]) + Data("free".utf8)
        let total = clip.count + 10 * 1024 * 1024
        let bot = Bot(name: "Remote", backend: .herdr)
        let file = LinkedBotFile(serverID: "video-test", botID: bot.id,
                                 path: "/remote/\(bot.id.uuidString.lowercased())/R&D 1.mp4")
        let http = RangeMockURLProtocol.serve { request in
            guard let header = request.value(forHTTPHeaderField: "Range") else {
                return .init(status: 413, headers: [:], body: Data())
            }
            let bounds = header.dropFirst(6).split(separator: "-", omittingEmptySubsequences: false)
            guard bounds.count == 2, let start = Int(bounds[0]), start >= 0, start < total else {
                return .init(status: 416, headers: [:], body: Data())
            }
            let end = min(total - 1, Int(bounds[1]) ?? (total - 1))
            let length = end - start + 1
            var body = Data(count: min(length, 512 * 1024))
            if start < prefix.count {
                let count = min(body.count, prefix.count - start)
                body.replaceSubrange(0..<count, with: prefix[start..<(start + count)])
            }
            return .init(status: 206, headers: [
                "Content-Type": "video/mp4", "Content-Length": "\(length)", "ETag": "\"revision\"",
                "Content-Range": "bytes \(start)-\(end)/\(total)",
            ], body: body, finishes: body.count == length)
        }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: file.serverID, name: "Remote", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.herdrWorkspaceRoots[server.id] = "/remote"
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)
        let message = ChatMessage(role: .assistant, content: "Watch [result](R%26D%201.mp4).")
        bot.messages = [message]
        let selection = MessageSelection()
        selection.show(rows: [message], conversation: UUID(), body: store.transcriptBody) { store.copiedMessage($0, botName: bot.name) }
        let host = NSHostingView(rootView: ScrollView {
            MessageView(message: message, actionTarget: .bot(botID: bot.id))
                .selectableMessage(message.id, in: selection).messageSelectionContent(selection)
        }.environmentObject(store).defaultAppStorage(store.defaults))
        let window = NSWindow(contentRect: NSRect(x: -10000, y: -10000, width: 720, height: 480),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.orderFrontRegardless()
        defer {
            if let sheet = window.attachedSheet { window.endSheet(sheet) }
            window.contentView = nil
            window.close()
        }
        func find<T: NSView>(_ type: T.Type, in root: NSView?) -> T? {
            guard let root else { return nil }
            if let match = root as? T { return match }
            for child in root.subviews { if let match = find(type, in: child) { return match } }
            return nil
        }
        host.layoutSubtreeIfNeeded()
        selection.hoverTranscript(true)
        let view = try #require(find(TranscriptTextView.self, in: host))
        #expect(RangeMockURLProtocol.recorded(http.host).isEmpty)
        view.clicked(onLink: try #require(URL(string: "R%26D%201.mp4")), at: 0)
        func linkedPlayer() -> AVPlayer? {
            NSApp.windows.compactMap { find(AVPlayerView.self, in: $0.contentView)?.player }.first {
                ($0.currentItem?.asset as? AVURLAsset)?.url.host == "linked"
            }
        }
        do {
            try await waitUntil(timeout: .seconds(12)) {
                linkedPlayer()?.currentItem?.status == .readyToPlay
            }
        } catch {
            let ranges = RangeMockURLProtocol.recorded(http.host).map { $0.value(forHTTPHeaderField: "Range") ?? "full" }
            let status = linkedPlayer()?.currentItem?.status.rawValue ?? -1
            Issue.record("Playback failed, sheet=\(window.attachedSheet != nil) status=\(status) ranges=\(ranges)")
            return
        }
        let player = try #require(linkedPlayer())
        let asset = try #require(player.currentItem?.asset as? AVURLAsset)
        #expect(asset.url.scheme == HerdrVideoResourceLoader.scheme)
        #expect(!asset.url.absoluteString.contains("fixture") && !asset.url.absoluteString.contains("remote"))
        player.play()
        try await waitUntil(timeout: .seconds(10)) { player.currentTime().seconds > 0 }
        player.pause()
        let requests = RangeMockURLProtocol.recorded(http.host)
        #expect(requests.count > 1)
        #expect(requests.first?.value(forHTTPHeaderField: "Range") == "bytes=0-1")
        #expect(requests.allSatisfy {
            $0.url?.absoluteString == "http://\(http.host)\(file.route)&inline=1" &&
            $0.value(forHTTPHeaderField: "Range") != nil && $0.value(forHTTPHeaderField: "Authorization") == "Bearer fixture"
        })
    }

    @MainActor @Test func linkedVideoRequiresCredentialsBeforeAnyRequest() async throws {
        for name in ["clip.MP4", "clip.mov", "clip.m4v", "clip.webm", "clip.mkv", "clip.avi", "clip.ogv"] {
            #expect(LinkedVideo.supports(name))
        }
        for name in ["index.ts", "notes.md", "audio.m4a", "still.png", "clip.mp4.txt"] {
            #expect(!LinkedVideo.supports(name))
        }
        let http = RangeMockURLProtocol.serve { _ in .init(status: 401, headers: [:], body: Data()) }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "no-credentials", name: "Remote", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: nil)
        store.herdrClientSetup = { $0.session = http.session }
        let file = LinkedBotFile(serverID: server.id, botID: UUID(), path: "video.mp4")
        do {
            _ = try await store.linkedVideo(file)
            Issue.record("A missing credential must stop the probe")
        } catch {
            #expect(RangeMockURLProtocol.recorded(http.host).isEmpty)
        }
    }

    @Test func linkedMovieSeeksBeyondTransferLimitAndRejectsChangedOrUnauthorizedBytes() async throws {
        let total: Int64 = 10 * 1024 * 1024
        let http = RangeMockURLProtocol.serve { request in
            switch request.value(forHTTPHeaderField: "Range") {
            case "bytes=\(total - 4)-":
                return .init(status: 206, headers: ["Content-Range": "bytes \(total - 4)-\(total - 1)/\(total)",
                                                    "Content-Length": "4", "ETag": "v1"], body: Data("tail".utf8))
            case "bytes=0-1":
                return .init(status: 401, headers: [:], body: Data("denied".utf8))
            case "bytes=2-3":
                return .init(status: 206, headers: ["Content-Range": "bytes 2-3/\(total)", "ETag": "v2"], body: Data([2, 3]))
            case "bytes=4-5":
                return .init(status: 206, headers: ["Content-Range": "bytes 0-1/\(total)", "ETag": "v1"], body: Data([0, 1]))
            default:
                return .init(status: 200, headers: ["Content-Type": "video/mp4", "Content-Length": "\(total)"],
                             body: Data(count: 65536), finishes: false)
            }
        }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        let file = LinkedBotFile(serverID: http.host, botID: UUID(), path: "/remote/clip.mov")
        let loader = HerdrVideoResourceLoader(linked: .init(file: file, client: client, length: total, etag: "v1"))
        let data = AwaitableLog<Data>()
        try await loader.loadBytes(start: total - 4, end: nil, onInfo: { length, _ in
            #expect(length == total)
        }, onData: { data.append($0) })
        for start: Int64 in [0, 2, 4, 6] {
            await #expect(throws: HerdrClient.Failure.self) {
                try await loader.loadBytes(start: start, end: start + 1, onInfo: { _, _ in
                    Issue.record("Unexpected metadata")
                }, onData: { data.append($0) })
            }
        }
        #expect(data.all == [Data("tail".utf8)])
        #expect(RangeMockURLProtocol.recorded(http.host).count == 5)
    }

    @Test func openEndedVideoStreamsInOneRequestAndReplaysFromDisk() async throws {
        let payload = Data((0..<(HerdrVideoResourceLoader.chunkSize * 3)).map { UInt8($0 % 251) })
        let http = RangeMockURLProtocol.serve { _ in
            .init(status: 206, headers: [
                "Content-Type": "video/mp4", "Content-Length": "\(payload.count)",
                "Content-Range": "bytes 0-\(payload.count - 1)/\(payload.count)",
            ], body: payload)
        }
        let fixture = try videoLoaderFixture(host: http.host, session: http.session)
        defer { try? FileManager.default.removeItem(at: fixture.directory) }
        let received = AwaitableLog<Data>()
        let lengths = AwaitableLog<Int64>()
        try await fixture.loader.loadBytes(start: 0, end: nil,
                                          onInfo: { length, _ in lengths.append(length) },
                                          onData: { received.append($0) })
        #expect(lengths.all == [Int64(payload.count)])
        #expect(received.all.count > 1)
        #expect(received.all.allSatisfy { $0.count <= HerdrVideoResourceLoader.chunkSize })
        #expect(received.all.reduce(into: Data()) { $0.append($1) } == payload)
        let replay = AwaitableLog<Data>()
        try await fixture.loader.loadBytes(start: 2, end: 15, onInfo: { _, _ in }, onData: { replay.append($0) })
        #expect(replay.all == [payload.subdata(in: 2..<16)])
        #expect(RangeMockURLProtocol.recorded(http.host).map { $0.value(forHTTPHeaderField: "Range") } == ["bytes=0-"])
    }

    @Test func boundedPartialReadsPopulateTheDiskCacheOnlyAfterFullCoverage() async throws {
        let payload = Data((0..<100).map { UInt8($0) })
        let http = RangeMockURLProtocol.serve { request in
            let raw = request.value(forHTTPHeaderField: "Range") ?? ""
            let bounds = raw.dropFirst("bytes=".count).split(separator: "-").compactMap { Int($0) }
            guard bounds.count == 2, bounds[0] <= bounds[1], bounds[1] < payload.count else {
                return .init(status: 416, headers: [:], body: Data())
            }
            let start = bounds[0], end = bounds[1]
            return .init(status: 206, headers: [
                "Content-Type": "video/mp4", "Content-Range": "bytes \(start)-\(end)/\(payload.count)",
                "Content-Length": "\(end - start + 1)",
            ], body: payload.subdata(in: start..<(end + 1)))
        }
        let fixture = try videoLoaderFixture(host: http.host, session: http.session)
        defer { try? FileManager.default.removeItem(at: fixture.directory) }
        let tail = AwaitableLog<Data>()
        try await fixture.loader.loadBytes(start: 50, end: 99, onInfo: { _, _ in }, onData: { tail.append($0) })
        #expect(tail.all == [payload.subdata(in: 50..<100)])
        let partial = await fixture.cache.cachedFileURL(
            for: fixture.item, storeURL: fixture.storeURL, server: fixture.server, token: fixture.client.token
        )
        #expect(partial == nil)
        try await fixture.loader.loadBytes(start: 0, end: 49, onInfo: { _, _ in }, onData: { _ in })
        let cached = try #require(await fixture.cache.cachedFileURL(
            for: fixture.item, storeURL: fixture.storeURL, server: fixture.server, token: fixture.client.token
        ))
        #expect(try Data(contentsOf: cached) == payload)
        #expect(RangeMockURLProtocol.recorded(http.host).map { $0.value(forHTTPHeaderField: "Range") }
                == ["bytes=50-99", "bytes=0-49"])
    }

    @Test func boundedVideoSeekKeepsOffsetsWhenServerIgnoresRange() async throws {
        let payload = Data((0..<(HerdrVideoResourceLoader.chunkSize + 99)).map { UInt8($0 % 251) })
        let http = RangeMockURLProtocol.serve { _ in
            .init(status: 200, headers: ["Content-Type": "video/mp4", "Content-Length": "\(payload.count)"], body: payload)
        }
        let fixture = try videoLoaderFixture(host: http.host, session: http.session)
        defer { try? FileManager.default.removeItem(at: fixture.directory) }
        let received = AwaitableLog<Data>()
        let start = Int64(HerdrVideoResourceLoader.chunkSize / 4 - 15)
        let end = start + 40
        try await fixture.loader.loadBytes(start: start, end: end, onInfo: { _, _ in }, onData: { received.append($0) })
        #expect(received.all.reduce(into: Data()) { $0.append($1) } == payload.subdata(in: Int(start)..<Int(end + 1)))
        let replay = AwaitableLog<Data>()
        try await fixture.loader.loadBytes(start: 0, end: nil, onInfo: { _, _ in }, onData: { replay.append($0) })
        #expect(replay.all.reduce(into: Data()) { $0.append($1) } == payload)
        #expect(RangeMockURLProtocol.recorded(http.host).map { $0.value(forHTTPHeaderField: "Range") } == ["bytes=\(start)-\(end)"])
    }

    @Test func videoDeliversBeforeEOFAndCancellationStopsTheTransfer() async throws {
        let first = Data(repeating: 42, count: HerdrVideoResourceLoader.chunkSize)
        let total = first.count * 2
        let http = RangeMockURLProtocol.serve { _ in
            .init(status: 206, headers: [
                "Content-Type": "video/mp4", "Content-Length": "\(total)",
                "Content-Range": "bytes 0-\(total - 1)/\(total)",
            ], body: first, finishes: false)
        }
        let fixture = try videoLoaderFixture(host: http.host, session: http.session)
        defer { try? FileManager.default.removeItem(at: fixture.directory) }
        let received = AwaitableLog<Data>()
        let loader = fixture.loader
        let task = Task {
            try await loader.loadBytes(start: 0, end: nil, onInfo: { _, _ in }, onData: { received.append($0) })
        }
        defer { task.cancel() }
        try await received.wait { !$0.isEmpty }
        #expect(received.all[0] == first.prefix(HerdrVideoResourceLoader.chunkSize / 4))
        task.cancel()
        await #expect(throws: (any Error).self) { try await task.value }
        try await RangeMockURLProtocol.stops.wait { $0.contains(http.host) }
        #expect(RangeMockURLProtocol.recorded(http.host).count == 1)
        #expect(!FileManager.default.fileExists(atPath: fixture.directory.appending(path: "cache").path))
    }

    @Test func videoPosterCachesJPEGAndOptionalMetadataTogether() async throws {
        let jpeg = Data([0xff, 0xd8, 0xff, 0xd9])
        let http = RangeMockURLProtocol.serve { _ in
            .init(status: 200, headers: [
                "Content-Type": "image/jpeg", "X-Media-Duration-Ms": "1234", "X-Media-Width": "1920",
                "X-Media-Height": "0",
            ], body: jpeg)
        }
        let fixture = try videoLoaderFixture(host: http.host, session: http.session)
        defer { try? FileManager.default.removeItem(at: fixture.directory) }
        let first = try #require(try await fixture.cache.videoPoster(
            for: fixture.item, maxPixels: 420, storeURL: fixture.storeURL, server: fixture.server, client: fixture.client
        ))
        let reopened = PublishedMediaCache(directory: fixture.directory.appending(path: "cache"))
        let cached = try #require(try await reopened.videoPoster(
            for: fixture.item, maxPixels: 420, storeURL: fixture.storeURL, server: fixture.server, client: fixture.client
        ))
        #expect(cached.data == jpeg)
        #expect(cached.metadata == first.metadata)
        #expect(cached.metadata.durationMs == 1234)
        #expect(cached.metadata.width == 1920)
        #expect(cached.metadata.height == nil)
        let requests = RangeMockURLProtocol.recorded(http.host)
        #expect(requests.count == 1)
        #expect(requests.first?.url?.query == "thumb=1&max=420")

        let unavailable = RangeMockURLProtocol.serve { _ in .init(status: 404, headers: [:], body: Data()) }
        let client = HerdrClient(baseURL: URL(string: "http://\(unavailable.host)")!, token: "tok", session: unavailable.session)
        #expect(try await client.publishedVideoPoster(id: 1) == nil)
    }

    private func videoLoaderFixture(host: String, session: URLSession) throws -> (
        loader: HerdrVideoResourceLoader, directory: URL, storeURL: URL, server: HerdrServer,
        client: HerdrClient, item: HerdrPublishedResult, cache: PublishedMediaCache
    ) {
        let storeURL = temporaryStore()
        let directory = storeURL.deletingLastPathComponent()
        let server = HerdrServer(id: host, name: "Video", kind: .address, address: "http://\(host)")
        let client = HerdrClient(baseURL: URL(string: server.address)!, token: "tok", session: session)
        let item = try #require(HerdrPublishedResult(.init(id: 127, kind: "artifact", text: "", detail: "clip.mp4")))
        let cache = PublishedMediaCache(directory: directory.appending(path: "cache"))
        let loader = HerdrVideoResourceLoader(item: item, filename: item.title, storeURL: storeURL,
                                             server: server, client: client, cache: cache)
        return (loader, directory, storeURL, server, client, item, cache)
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

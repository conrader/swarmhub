import AVFoundation
import Foundation
import Testing
import WebKit
@testable import SwarmHub

/// Synthetic HTTP mock supporting custom status codes, headers, and byte-range streaming for file/media tests.
private final class MediaLinkMockURLProtocol: URLProtocol, @unchecked Sendable {
    struct Reply: Sendable {
        let status: Int
        let headers: [String: String]
        let body: Data
    }

    typealias Handler = @Sendable (URLRequest) -> Reply
    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: Handler] = [:]
    nonisolated(unsafe) private static var logs: [String: [URLRequest]] = [:]

    static func serve(_ handler: @escaping Handler) -> (host: String, api: WorkspaceAPI) {
        let host = "media-\(UUID().uuidString.lowercased()).test"
        lock.withLock {
            handlers[host] = handler
            logs[host] = []
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MediaLinkMockURLProtocol.self]
        var api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: "secret-token")
        api.session = URLSession(configuration: config)
        return (host, api)
    }

    static func recorded(_ host: String) -> [URLRequest] {
        lock.withLock { logs[host] ?? [] }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let host = request.url?.host ?? ""
        let handler = Self.lock.withLock { () -> Handler? in
            Self.logs[host, default: []].append(request)
            return Self.handlers[host]
        }
        let reply = handler?(request) ?? Reply(status: 500, headers: [:], body: Data())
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

    override func stopLoading() {}
}

@Suite struct WorkspaceFileLinksTests {
    private let botID = "264AA7D8-3C46-48C1-974A-D13023343A35"
    private let workspaceRoot = "/Users/example/swarmhub-agents"
    private let serverBase = URL(string: "https://workstation.tail1234.ts.net:8444")!

    @Test func classifiesImagesVideosHTMLTextAndDocuments() {
        for ext in ["png", "jpg", "jpeg", "gif", "webp", "heic", "bmp", "tiff"] {
            #expect(WorkspaceFileKind.classify(filename: "photo.\(ext)") == .image(isSVG: false), "ext: \(ext)")
            #expect(WorkspaceFileKind.classify(filename: "PHOTO.\(ext.uppercased())") == .image(isSVG: false))
        }
        #expect(WorkspaceFileKind.classify(filename: "diagram.svg") == .image(isSVG: true))

        for ext in ["mp4", "mov", "m4v"] {
            #expect(WorkspaceFileKind.classify(filename: "clip.\(ext)") == .video(nativelyPlayable: true), "ext: \(ext)")
            #expect(WorkspaceFileKind.supportsLinkedVideo("clip.\(ext)"))
        }
        for ext in ["webm", "mkv", "avi", "ogv"] {
            #expect(WorkspaceFileKind.classify(filename: "clip.\(ext)") == .video(nativelyPlayable: false), "ext: \(ext)")
            #expect(WorkspaceFileKind.supportsLinkedVideo("clip.\(ext)"))
        }
        // `.ts` is TypeScript source code, not a video container.
        #expect(WorkspaceFileKind.classify(filename: "index.ts") == .text)
        #expect(!WorkspaceFileKind.supportsLinkedVideo("index.ts"))

        for ext in ["html", "htm", "HTML"] {
            #expect(WorkspaceFileKind.classify(filename: "report.\(ext)") == .html)
        }
        for name in ["notes.md", "README.txt", "main.swift", "lib.rs", "data.json", "Makefile"] {
            #expect(WorkspaceFileKind.classify(filename: name) == .text, "name: \(name)")
        }
        for name in ["spec.pdf", "deck.pptx", "archive.zip"] {
            #expect(WorkspaceFileKind.classify(filename: name) == .document, "name: \(name)")
        }
    }

    @Test func resolvesFileURLsWorkspacePathsAPIRoutesAndExternalLinks() throws {
        // file:// absolute link -> linked bot file
        let fileURL = try #require(URL(string: "file:///Users/example/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/clip.mp4"))
        #expect(
            ChatLinkResolver.resolve(fileURL, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .openFile(
                    .linkedBotFile(
                        botID: botID,
                        path: "/Users/example/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/clip.mp4"
                    ),
                    kind: .video(nativelyPlayable: true)
                )
        )

        // Relative HTML link with workspaceRoot resolved immediately
        let relHTML = try #require(URL(string: "./reports/q4-dashboard.html#summary"))
        #expect(
            ChatLinkResolver.resolve(relHTML, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .openFile(
                    .linkedBotFile(
                        botID: botID,
                        path: "/Users/example/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/reports/q4-dashboard.html"
                    ),
                    kind: .html
                )
        )

        // Relative image link when workspaceRoot is not yet cached stays relative for live resolution
        let relImage = try #require(URL(string: "charts/revenue%202026.png"))
        #expect(
            ChatLinkResolver.resolve(relImage, botID: botID, workspaceRoot: nil, serverBaseURL: serverBase)
                == .openFile(
                    .linkedBotFile(botID: botID, path: "charts/revenue 2026.png"),
                    kind: .image(isSVG: false)
                )
        )

        // Bare absolute path to PDF
        let absPDF = try #require(URL(string: "/Users/example/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/brief.pdf"))
        #expect(
            ChatLinkResolver.resolve(absPDF, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .openFile(
                    .linkedBotFile(
                        botID: botID,
                        path: "/Users/example/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/brief.pdf"
                    ),
                    kind: .document
                )
        )

        // Same-origin /api/library/files/{id}/download
        let libraryURL = try #require(URL(string: "https://workstation.tail1234.ts.net:8444/api/library/files/42/download?name=demo.mp4"))
        #expect(
            ChatLinkResolver.resolve(libraryURL, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .openFile(.libraryFile(id: 42, filename: "demo.mp4"), kind: .video(nativelyPlayable: true))
        )

        // Root-relative /api/files/...
        let apiFilesURL = try #require(URL(string: "/api/files/render.svg"))
        #expect(
            ChatLinkResolver.resolve(apiFilesURL, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .openFile(.workspaceAPIFile(route: "/api/files/render.svg", filename: "render.svg"), kind: .image(isSVG: true))
        )

        // External https:// link opens externally via systemAction
        let external = try #require(URL(string: "https://example.com/docs/report.html"))
        #expect(
            ChatLinkResolver.resolve(external, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .external(external)
        )

        // Path traversal is refused
        let escape = try #require(URL(string: "../../etc/passwd"))
        if case .refused(let name, _) = ChatLinkResolver.resolve(escape, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase) {
            #expect(name == "passwd")
        } else {
            Issue.record("Expected escaping relative path to be refused")
        }

        // Pure in-page anchor is ignored
        let anchor = try #require(URL(string: "#section-2"))
        #expect(
            ChatLinkResolver.resolve(anchor, botID: botID, workspaceRoot: workspaceRoot, serverBaseURL: serverBase)
                == .ignored
        )
    }

    @Test func inlineMarkdownMakesImagesAndBareFileURLsTappableWithoutBreakingInlineCode() {
        let markdown = "See ![Chart](charts/sales.png), ![](empty.webp), bare file:///tmp/report.html, and `file:///tmp/in-code.html`."
        let rendered = TranscriptRenderCache.inlineMarkdown(markdown)
        let links = rendered.runs.compactMap(\.link)
        #expect(links.contains(URL(string: "charts/sales.png")!))
        #expect(links.contains(URL(string: "empty.webp")!))
        #expect(links.contains(URL(string: "file:///tmp/report.html")!))
        #expect(!links.contains(URL(string: "file:///tmp/in-code.html")!))
    }

    @Test func streamingVideoConstructsAuthenticatedByteRangesAndSeeksBeyondEightMegabytes() async throws {
        let total: Int64 = 12 * 1024 * 1024 // 12 MB (> 8 MB MAX_FILE limit)
        let mock = MediaLinkMockURLProtocol.serve { request in
            guard request.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token" else {
                return .init(status: 401, headers: [:], body: Data())
            }
            guard let range = request.value(forHTTPHeaderField: "Range") else {
                // HerdrWorkspace rejects non-ranged GET on linked videos > 8 MB with 413.
                return .init(
                    status: 413,
                    headers: ["Content-Type": "application/json"],
                    body: Data(#"{"error":"This file is larger than 8 MB"}"#.utf8)
                )
            }
            switch range {
            case "bytes=0-1":
                return .init(
                    status: 206,
                    headers: [
                        "Content-Type": "video/mp4",
                        "Content-Range": "bytes 0-1/\(total)",
                        "Content-Length": "2",
                        "Accept-Ranges": "bytes",
                        "ETag": "\"v1\"",
                    ],
                    body: Data([0x00, 0x00])
                )
            case "bytes=\(total - 4)-":
                return .init(
                    status: 206,
                    headers: [
                        "Content-Type": "video/mp4",
                        "Content-Range": "bytes \(total - 4)-\(total - 1)/\(total)",
                        "Content-Length": "4",
                        "ETag": "\"v1\"",
                    ],
                    body: Data("tail".utf8)
                )
            case "bytes=2-3":
                // ETag changed mid-stream -> must reject!
                return .init(
                    status: 206,
                    headers: [
                        "Content-Type": "video/mp4",
                        "Content-Range": "bytes 2-3/\(total)",
                        "Content-Length": "2",
                        "ETag": "\"v2\"",
                    ],
                    body: Data([2, 3])
                )
            case "bytes=4-5":
                // Server returned 200 OK instead of 206 on a mutable linked video -> must reject!
                return .init(
                    status: 200,
                    headers: ["Content-Type": "video/mp4", "Content-Length": "\(total)"],
                    body: Data([0, 1])
                )
            default:
                return .init(
                    status: 206,
                    headers: [
                        "Content-Type": "video/mp4",
                        "Content-Range": "bytes 0-1/\(total)",
                        "Content-Length": "2",
                        "ETag": "\"v1\"",
                    ],
                    body: Data([0, 1])
                )
            }
        }

        let target = WorkspaceFileTarget.linkedBotFile(
            botID: botID,
            path: "/Users/example/swarmhub-agents/\(botID.lowercased())/R&D clip.mp4"
        )
        let probed = try await mock.api.probeVideo(for: target)
        #expect(probed.length == total)
        #expect(probed.etag == "\"v1\"")
        #expect(probed.nativelyPlayable)

        let loader = WorkspaceVideoResourceLoader(video: probed, api: mock.api)
        let asset = loader.makeAsset()
        #expect(asset.url.scheme == WorkspaceVideoResourceLoader.scheme)
        #expect(asset.url.pathExtension == "mp4")
        #expect(!asset.url.absoluteString.contains("secret-token"))
        #expect(!asset.url.absoluteString.contains(mock.host))

        // Seek near end of 12 MB video without downloading the full file.
        var receivedLength: Int64?
        var receivedChunks: [Data] = []
        try await loader.loadBytes(
            start: total - 4,
            end: nil,
            onInfo: { length, _ in receivedLength = length },
            onData: { receivedChunks.append($0) }
        )
        #expect(receivedLength == total)
        #expect(receivedChunks == [Data("tail".utf8)])

        // Changed ETag (bytes=2-3), unexpected 200 (bytes=4-5), and mismatched Content-Range (bytes=6-7) all throw.
        for start: Int64 in [2, 4, 6] {
            await #expect(throws: WorkspaceAPI.Failure.self) {
                try await loader.loadBytes(
                    start: start,
                    end: start + 1,
                    onInfo: { _, _ in },
                    onData: { _ in }
                )
            }
        }

        let requests = MediaLinkMockURLProtocol.recorded(mock.host)
        #expect(requests.count == 5)
        #expect(requests[0].value(forHTTPHeaderField: "Range") == "bytes=0-1")
        #expect(requests[1].value(forHTTPHeaderField: "Range") == "bytes=\(total - 4)-")
        #expect(requests.allSatisfy {
            $0.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token"
                && $0.value(forHTTPHeaderField: "Accept-Encoding") == "identity"
                && $0.url?.query?.contains("inline=1") == true
                && $0.url?.query?.contains("R%26D%20clip.mp4") == true
        })
    }

    @Test func authenticatedHTMLDownloadDecodesOctetStreamPayloadAndPreservesFilename() async throws {
        let htmlBody = "<!doctype html><html><body><h1>Interactive Report</h1><script>window.ok=1;</script></body></html>"
        let mock = MediaLinkMockURLProtocol.serve { request in
            guard request.value(forHTTPHeaderField: "Authorization") == "Bearer secret-token" else {
                return .init(status: 401, headers: [:], body: Data())
            }
            return .init(
                status: 200,
                headers: [
                    "Content-Type": "application/octet-stream",
                    "Content-Disposition": "attachment; filename*=UTF-8''quarterly%20report.html",
                ],
                body: Data(htmlBody.utf8)
            )
        }

        let target = WorkspaceFileTarget.linkedBotFile(
            botID: botID,
            path: "/Users/example/swarmhub-agents/\(botID.lowercased())/quarterly report.html"
        )
        let downloaded = try await mock.api.fileData(for: target)
        #expect(downloaded.filename == "quarterly report.html")
        #expect(downloaded.contentType == "application/octet-stream")
        #expect(HTMLDocumentLoader.decodeHTML(from: downloaded.data) == htmlBody)
        #expect(HTMLDocumentLoader.needsViewportInjection(in: htmlBody))

        let withViewport = "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
        #expect(!HTMLDocumentLoader.needsViewportInjection(in: withViewport))

        // UTF-8 BOM & UTF-16 BOM decoding
        let bomUTF8 = Data([0xEF, 0xBB, 0xBF]) + Data("<p>BOM</p>".utf8)
        #expect(HTMLDocumentLoader.decodeHTML(from: bomUTF8) == "<p>BOM</p>")
        let utf16Data = "<p>UTF16</p>".data(using: .utf16)!
        #expect(HTMLDocumentLoader.decodeHTML(from: utf16Data) == "<p>UTF16</p>")
    }

    @Test func htmlNavigationPolicyAllowsSafeInlineLoadsAndBlocksUnsafeSchemes() throws {
        // Allowed inline / same-document loads
        for allowed in [
            "about:blank",
            "about:blank#chart-2",
            "about:srcdoc",
            "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=",
            "blob:null/12345",
        ] {
            let url = try #require(URL(string: allowed))
            #expect(
                HTMLPreviewNavigationPolicy.decide(url: url, navigationType: .other, isMainFrame: true) == .allow,
                "Expected allow for \(allowed)"
            )
        }

        // User-clicked https:// link opens externally when permitted, cancelled for SVG
        let extURL = try #require(URL(string: "https://example.com/details"))
        #expect(
            HTMLPreviewNavigationPolicy.decide(url: extURL, navigationType: .linkActivated, isMainFrame: true, allowsExternalLinks: true)
                == .openExternal(extURL)
        )
        #expect(
            HTMLPreviewNavigationPolicy.decide(url: extURL, navigationType: .linkActivated, isMainFrame: true, allowsExternalLinks: false)
                == .cancel
        )
        // Automatic redirects to external URLs are blocked
        #expect(
            HTMLPreviewNavigationPolicy.decide(url: extURL, navigationType: .other, isMainFrame: true, allowsExternalLinks: true)
                == .cancel
        )

        // Dangerous or unexpected schemes are always blocked
        for blocked in [
            "file:///etc/passwd",
            "swarmhub://pair?token=evil",
            "tel:+15551234567",
            "sms:+15551234567",
            "javascript:alert(1)",
            "itms-apps://itunes.apple.com/app/id123",
            "customscheme://open",
        ] {
            let url = try #require(URL(string: blocked))
            #expect(
                HTMLPreviewNavigationPolicy.decide(url: url, navigationType: .linkActivated, isMainFrame: true) == .cancel,
                "Expected cancel for \(blocked)"
            )
        }
        #expect(HTMLPreviewNavigationPolicy.decide(url: nil, navigationType: .other, isMainFrame: true) == .cancel)
    }

    @Test func chunkedVideoDownloadForShareStreamsWithoutFullMemoryBuffer() async throws {
        let payload = Data((0..<(300 * 1024)).map { UInt8($0 % 251) })
        let total = Int64(payload.count)
        let mock = MediaLinkMockURLProtocol.serve { request in
            guard let header = request.value(forHTTPHeaderField: "Range"),
                  header.hasPrefix("bytes=")
            else {
                return .init(status: 413, headers: [:], body: Data())
            }
            let bounds = header.dropFirst(6).split(separator: "-", omittingEmptySubsequences: false)
            let start = Int(bounds[0])!
            let end = min(payload.count - 1, Int(bounds[1]) ?? (payload.count - 1))
            let slice = payload[start...end]
            return .init(
                status: 206,
                headers: [
                    "Content-Type": "video/webm",
                    "Content-Range": "bytes \(start)-\(end)/\(total)",
                    "Content-Length": "\(slice.count)",
                    "ETag": "\"webm-v1\"",
                ],
                body: Data(slice)
            )
        }

        let target = WorkspaceFileTarget.linkedBotFile(
            botID: botID,
            path: "/Users/example/swarmhub-agents/\(botID.lowercased())/recording.webm"
        )
        let probed = try await mock.api.probeVideo(for: target)
        #expect(!probed.nativelyPlayable)
        #expect(probed.length == total)

        let tempFile = try await mock.api.downloadVideoToTemporaryFile(probed, chunkSize: 128 * 1024)
        let diskBytes = try Data(contentsOf: tempFile.url)
        #expect(diskBytes == payload)
        #expect(tempFile.url.lastPathComponent == "recording.webm")

        // Verify multiple chunked range requests were issued (1 probe + 3 chunks for 300 KB at 128 KB chunks).
        let recorded = MediaLinkMockURLProtocol.recorded(mock.host)
        #expect(recorded.count == 4)
        #expect(recorded[1].value(forHTTPHeaderField: "Range") == "bytes=0-131071")
        #expect(recorded[2].value(forHTTPHeaderField: "Range") == "bytes=131072-262143")
        #expect(recorded[3].value(forHTTPHeaderField: "Range") == "bytes=262144-307199")
    }

    @Test func downloadVideoThrowsOnEmpty206ChunkInsteadOfLooping() async {
        let mock = MediaLinkMockURLProtocol.serve { _ in
            // Valid Content-Range with omitted Content-Length (expectedContentLength == -1) and empty body.
            .init(
                status: 206,
                headers: [
                    "Content-Type": "video/mp4",
                    "Content-Range": "bytes 0-99/100",
                    "ETag": "\"v1\"",
                ],
                body: Data()
            )
        }

        let target = WorkspaceFileTarget.linkedBotFile(
            botID: botID,
            path: "/Users/example/swarmhub-agents/\(botID.lowercased())/empty-chunk.mp4"
        )
        let probed = ProbedWorkspaceVideo(
            target: target,
            filename: "empty-chunk.mp4",
            length: 100,
            etag: "\"v1\"",
            contentType: "video/mp4",
            nativelyPlayable: true
        )

        await #expect(throws: WorkspaceAPI.Failure.self) {
            _ = try await mock.api.downloadVideoToTemporaryFile(probed, chunkSize: 100)
        }
        #expect(MediaLinkMockURLProtocol.recorded(mock.host).count == 1)
    }

    @Test func downloadVideoThrowsOnTruncated200Response() async {
        let partialBody = Data(repeating: 0xAB, count: 40)
        let mock = MediaLinkMockURLProtocol.serve { _ in
            .init(
                status: 200,
                headers: [
                    "Content-Type": "video/mp4",
                ],
                body: partialBody
            )
        }

        let target = WorkspaceFileTarget.libraryFile(id: 99, filename: "truncated.mp4")
        let probed = ProbedWorkspaceVideo(
            target: target,
            filename: "truncated.mp4",
            length: 100,
            etag: nil,
            contentType: "video/mp4",
            nativelyPlayable: true
        )

        await #expect(throws: WorkspaceAPI.Failure.self) {
            _ = try await mock.api.downloadVideoToTemporaryFile(probed, chunkSize: 100)
        }
        #expect(MediaLinkMockURLProtocol.recorded(mock.host).count == 1)
    }
}

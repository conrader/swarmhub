import CoreGraphics
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers
@testable import SwarmHub

private func makeTestImageData(
    width: Int,
    height: Int,
    type: UTType,
    hasAlpha: Bool = false,
    orientation: Int? = nil
) throws -> Data {
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    let bitmapInfo: UInt32 = hasAlpha
        ? CGImageAlphaInfo.premultipliedLast.rawValue
        : CGImageAlphaInfo.noneSkipLast.rawValue
    guard let context = CGContext(
        data: nil,
        width: width,
        height: height,
        bitsPerComponent: 8,
        bytesPerRow: width * 4,
        space: colorSpace,
        bitmapInfo: bitmapInfo
    ) else {
        throw NSError(domain: "TestImage", code: 1)
    }
    context.setFillColor(red: 0.2, green: 0.6, blue: 0.9, alpha: hasAlpha ? 0.5 : 1.0)
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))
    // Draw a contrasting corner so dimensions/orientation are unambiguous.
    context.setFillColor(red: 0.95, green: 0.2, blue: 0.1, alpha: 1.0)
    context.fill(CGRect(x: 0, y: 0, width: max(1, width / 4), height: max(1, height / 4)))
    guard let cgImage = context.makeImage() else {
        throw NSError(domain: "TestImage", code: 2)
    }
    let output = NSMutableData()
    guard let dest = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil) else {
        throw NSError(domain: "TestImage", code: 3)
    }
    var props: [CFString: Any] = [:]
    if let orientation {
        props[kCGImagePropertyOrientation] = orientation
    }
    CGImageDestinationAddImage(dest, cgImage, props as CFDictionary)
    guard CGImageDestinationFinalize(dest) else {
        throw NSError(domain: "TestImage", code: 4)
    }
    return output as Data
}

private func pixelSize(of data: Data) -> (width: Int, height: Int, orientation: Int?)? {
    guard let source = CGImageSourceCreateWithData(data as CFData, nil),
          let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
          let width = props[kCGImagePropertyPixelWidth] as? Int,
          let height = props[kCGImagePropertyPixelHeight] as? Int else {
        return nil
    }
    return (width, height, props[kCGImagePropertyOrientation] as? Int)
}

@Suite struct PhotoAttachmentTests {
@Test func heicOpaqueTranscodesToJpegWithExifOrientationAndNormalizedName() throws {
    let heic = try makeTestImageData(width: 120, height: 60, type: .heic, hasAlpha: false, orientation: 6)
    let encoded = try ImageAttachmentEncoder.encode(heic, name: "IMG_0042.HEIC")
    #expect(encoded.mime == "image/jpeg")
    #expect(encoded.name == "IMG_0042.jpg")
    let size = try #require(pixelSize(of: encoded.data))
    // Orientation 6 rotates 90 degrees CW, turning 120x60 into 60x120.
    #expect(size.width == 60 && size.height == 120)
}

@Test func heifWithAlphaTranscodesToPngAndNormalizesExtension() throws {
    let heif = try makeTestImageData(width: 80, height: 80, type: .heic, hasAlpha: true)
    let encoded = try ImageAttachmentEncoder.encode(heif, name: "sticker.heif")
    #expect(encoded.mime == "image/png")
    #expect(encoded.name == "sticker.png")
    let size = try #require(pixelSize(of: encoded.data))
    #expect(size.width == 80 && size.height == 80)
}

@Test func oversizedImageResizesToMaxEdgeAndRespectsByteBudget() throws {
    let large = try makeTestImageData(width: 3200, height: 1600, type: .png, hasAlpha: false)
    let encoded = try ImageAttachmentEncoder.encode(large, name: "panorama.png", maxEdge: 2048, maxBytes: 500_000)
    #expect(encoded.mime == "image/jpeg")
    #expect(encoded.name == "panorama.jpg")
    #expect(encoded.data.count <= 500_000)
    let size = try #require(pixelSize(of: encoded.data))
    #expect(max(size.width, size.height) <= 2048)
}

@Test func taskAttachmentValidatesCountAndTotalBytes() throws {
    let small = TaskAttachment(name: "a.jpg", mime: "image/jpeg", data: Data(repeating: 1, count: 100))
    try TaskAttachment.validate([small, small, small, small])
    #expect(throws: ImageAttachmentError.tooMany(4)) {
        try TaskAttachment.validate([small, small, small, small, small])
    }
    let big = TaskAttachment(name: "big.jpg", mime: "image/jpeg", data: Data(repeating: 2, count: 4_500_000))
    #expect(throws: ImageAttachmentError.totalTooLarge) {
        try TaskAttachment.validate([big, big])
    }
}

@Test func launchBodySerializesWithAndWithoutTextWhenAttachmentsPresent() throws {
    let bot = Bot(id: "801d2dcf-307e-4371-9db6-799d5a39544e", name: "DMT", agentName: "dmt-801d2d",
                  main: false, template: "swarmhub-claude", model: "", instructions: "Be brief.")
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data("""
    {"core":"core1","agents":[],"templates":[{"name":"swarmhub-claude","model_agent":"Claude","models":[{"id":"opus"}]}]}
    """.utf8))
    let withText = try MobileStore.launchBody(for: bot, text: "Check this photo", workspace: workspace, profiles: [], hasAttachments: true)
    #expect((withText["task"] as? String)?.hasSuffix("My first message:\nCheck this photo") == true)
    #expect(withText["expected_core"] as? String == "core1")

    let photoOnly = try MobileStore.launchBody(for: bot, text: "   ", workspace: workspace, profiles: [], hasAttachments: true)
    #expect((photoOnly["task"] as? String)?.hasSuffix("My first message:\n\(TaskAttachment.emptyTextFallback)") == true)
}

@Test func multipartRequestMatchesHerdrWorkspaceSchema() throws {
    let api = WorkspaceAPI(base: URL(string: "https://example.ts.net")!, token: "tok")
    let file = TaskAttachment(name: "IMG_1.jpg", mime: "image/jpeg", data: Data([0xFF, 0xD8, 0xFF, 0xD9]))
    let msgJSON = try JSONSerialization.data(withJSONObject: ["text": "Look", "expected_core": "c1"])
    let req = api.multipartRequest("/api/agents/t1/1/messages/with-files", messageJSON: msgJSON, files: [file])
    let contentType = try #require(req.value(forHTTPHeaderField: "Content-Type"))
    #expect(contentType.hasPrefix("multipart/form-data; boundary="))
    let bodyString = String(decoding: try #require(req.httpBody), as: UTF8.self)
    #expect(bodyString.contains("Content-Disposition: form-data; name=\"message\""))
    #expect(bodyString.contains("Content-Disposition: form-data; name=\"file\"; filename=\"IMG_1.jpg\""))
    #expect(bodyString.contains("Content-Type: image/jpeg"))
}

@MainActor @Test func heldBurstAndOutboxPreserveAttachmentsAcrossCancelAndJournalRestore() throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    defer { try? FileManager.default.removeItem(at: dir) }
    let api = WorkspaceAPI(base: URL(string: "https://example.test")!, token: "tok")
    let store = MobileStore(api: api, journalDirectory: dir)
    let connection = store.connectionID
    let bot = Bot(id: "bot-1", name: "Alpha", agentName: "alpha", main: false, template: "codex", model: "", instructions: "")
    let photo = TaskAttachment(name: "snap.jpg", mime: "image/jpeg", data: Data([1, 2, 3, 4]))

    // 1. Held burst preserves attachments and cancel-to-draft restores them.
    store.burstQuiet = .seconds(60)
    store.setDraft("", attachments: [photo], for: bot, in: connection, immediately: false)
    store.submit("", attachments: [photo], to: bot, in: connection)
    #expect(store.heldBursts[bot.id]?.attachments == [photo])
    #expect(store.chats[bot.id]?.draftAttachments.isEmpty == true)

    let cancelled = try #require(store.cancelHeldBurstWithAttachments(for: bot.id))
    #expect(cancelled.attachments == [photo])

    // 2. Chat.canSend allows photo-only message and ChatJournal persists draftAttachments & outbox attachments.
    var chat = MobileStore.Chat()
    #expect(chat.canSend("", attachments: [photo]))
    chat.draftAttachments = [photo]
    chat.outbox.append(MobileStore.Chat.Outgoing(id: "local1", text: "", attachments: [photo], atMs: 100, draftRevision: 1))
    chat.rebuild()
    #expect(chat.lines.first?.attachments == [photo])

    let saved = ChatJournal.Saved(chat)
    let encoded = try JSONEncoder().encode(saved)
    let decoded = try JSONDecoder().decode(ChatJournal.Saved.self, from: encoded)
    let restored = decoded.restored(interrupted: true)
    #expect(restored.draftAttachments == [photo])
    #expect(restored.outbox.first?.attachments == [photo])
}

@Test func historyItemFilesDecodeIntoAttachmentNamesAndHideFallbackText() throws {
    let json = Data("""
    {
      "items": [
        {
          "id": 10,
          "kind": "task",
          "state": "sent",
          "text": "Read the attached files.",
          "at_ms": 1000,
          "files": [{"id": 1, "name": "IMG_001.jpg", "bytes": 1234}]
        },
        {
          "id": 11,
          "kind": "task",
          "state": "sent",
          "text": "Look at these two",
          "at_ms": 2000,
          "files": [
            {"id": 2, "name": "a.jpg", "bytes": 100},
            {"id": 3, "name": "b.png", "bytes": 200}
          ]
        },
        {
          "id": 12,
          "kind": "task",
          "state": "sent",
          "text": "Plain text without files",
          "at_ms": 3000
        }
      ],
      "before": null
    }
    """.utf8)
    let page = try WorkspaceAPI.decoder.decode(HistoryPage.self, from: json)
    let lines = Transcript.lines(from: page.items)
    #expect(lines.count == 3)
    #expect(lines[0].text == "")
    #expect(lines[0].attachmentNames == ["IMG_001.jpg"])
    #expect(lines[1].text == "Look at these two")
    #expect(lines[1].attachmentNames == ["a.jpg", "b.png"])
    #expect(lines[2].text == "Plain text without files")
    #expect(lines[2].attachmentNames.isEmpty)
}

@Test func transcriptPreservesTextWhenAttachedFilesSuffixIsNotValidJSON() throws {
    let raw = "Here are my notes\n\nAttached files (name and terminal path):\nnot valid json at all"
    let line = try #require(Transcript.task(raw, id: "h1", at: 100, state: "sent"))
    #expect(line.text == raw)
    #expect(line.attachmentNames.isEmpty)
}

private final class RejectAllRequestsProtocol: URLProtocol, @unchecked Sendable {
    nonisolated(unsafe) static var requestCount = 0
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        Self.requestCount += 1
        client?.urlProtocol(self, didFailWithError: URLError(.cannotConnectToHost))
    }
    override func stopLoading() {}
}

@MainActor @Test func oversizedAttachmentBatchFailsLocallyBeforeBeginPostWithoutUncertainDelivery() async throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    defer { try? FileManager.default.removeItem(at: dir) }
    RejectAllRequestsProtocol.requestCount = 0
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [RejectAllRequestsProtocol.self]
    var api = WorkspaceAPI(base: URL(string: "https://example.test")!, token: "tok")
    api.session = URLSession(configuration: config)
    let store = MobileStore(api: api, journalDirectory: dir)
    let bot = Bot(id: "bot-1", name: "Alpha", agentName: "alpha", main: false, template: "codex", model: "", instructions: "")

    let small = TaskAttachment(name: "p.jpg", mime: "image/jpeg", data: Data([1, 2, 3]))
    let tooManyWrite = try #require(store.submit("five photos", attachments: Array(repeating: small, count: 5), to: bot, in: store.connectionID))
    await tooManyWrite.value
    #expect(RejectAllRequestsProtocol.requestCount == 0)
    let firstDelivery = store.chats[bot.id]?.outbox.last?.delivery
    #expect(firstDelivery == .failed(ImageAttachmentError.tooMany(4).localizedDescription))

    let big = TaskAttachment(name: "big.jpg", mime: "image/jpeg", data: Data(repeating: 7, count: 4_500_000))
    let tooLargeWrite = try #require(store.submit("too big", attachments: [big, big], to: bot, in: store.connectionID))
    await tooLargeWrite.value
    #expect(RejectAllRequestsProtocol.requestCount == 0)
    let secondDelivery = store.chats[bot.id]?.outbox.last?.delivery
    #expect(secondDelivery == .failed(ImageAttachmentError.totalTooLarge.localizedDescription))
}
}

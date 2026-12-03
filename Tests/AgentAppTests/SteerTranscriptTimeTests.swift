import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// The bot is answering when the person sends an image and then a line of text into that answer. The reply's row,
/// still empty, moves below both (it continues after them), so it must also say the time it continued at: it showed
/// the time its turn started ("22:54" under messages from 23:0x), which read as a reply out of order.
@Test @MainActor func aReplyThatContinuesAfterFollowUpsShowsWhenItContinued() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    let start = Calendar.current.startOfDay(for: .now).addingTimeInterval(10 * 3600 + 54 * 60)
    store.now = { start }
    #expect(store.send(text: "Why does the list jump?"))
    try await backend.calls.wait { $0.contains("send:Why does the list jump?") }
    try await waitUntil { store.soleTurn?.steerAvailable == true }
    store.now = { start.addingTimeInterval(10 * 60) }
    let image = try #require(store.prepareAttachment(imageData: try pngBytes(), name: "Pasted image.png"))
    #expect(store.send(text: "", attachments: [image]))
    store.now = { start.addingTimeInterval(11 * 60) }
    #expect(store.send(text: "and moment later"))
    try await backend.calls.wait { $0.contains("steer:and moment later") }
    store.now = { start.addingTimeInterval(12 * 60) }
    await backend.emit(.token("It hides the helper list when a refresh fails."))
    try await waitUntil { bot.messages.last?.content.hasPrefix("It hides") == true }
    await backend.emit(.completed); await backend.end()
    try await waitUntil { store.isIdle(bot) }

    let reply = try #require(bot.messages.last)
    #expect(bot.messages.map(\.content) == ["Why does the list jump?", "", "and moment later", "It hides the helper list when a refresh fails."])
    #expect(bot.messages.map(\.transcriptDate) == bot.messages.map(\.transcriptDate).sorted(), "the transcript reads in time order")

    let size = NSSize(width: 640, height: 200)
    _ = NSApplication.shared
    let host = NSHostingView(rootView: MessageView(message: reply, author: bot).environmentObject(store).defaultAppStorage(store.defaults)
        .environment(\.colorScheme, .dark).frame(width: size.width, height: size.height))
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false; window.contentView = host
    host.frame = NSRect(origin: .zero, size: size)
    defer { window.contentView = nil; window.close() }
    let text = try await mountedText(host)
    let continued = start.addingTimeInterval(12 * 60).formatted(.dateTime.hour().minute())
    let started = start.formatted(.dateTime.hour().minute())
    #expect(text.contains(continued) && !text.contains(started), "Rendered: \(text)")
}

private func pngBytes() throws -> Data {
    let image = NSImage(size: CGSize(width: 40, height: 30), flipped: false) { rect in NSColor.orange.setFill(); rect.fill(); return true }
    let tiff = try #require(image.tiffRepresentation)
    return try #require(NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]))
}

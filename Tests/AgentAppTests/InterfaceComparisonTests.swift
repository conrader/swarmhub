import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// Opt-in screenshots from the same offline workspace across revisions.
@MainActor @Test func interfaceComparison() async throws {
    guard let folder = ProcessInfo.processInfo.environment["INTERFACE_SHOTS"] else { return }
    let directory = URL(fileURLWithPath: folder, isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.loadDemoData()
    let bot = try #require(store.bots.first)
    bot.messages = [
        .init(role: .user, content: "How did the checkout pilot go?"),
        .init(role: .assistant, content: "## Pilot results\n\nOf **240 orders**, 238 went through on the first attempt. Two timed out during address validation. Both succeeded on retry.\n\n- Median checkout took 42 seconds.\n- No orders were duplicated."),
        .init(role: .user, content: "Show me the retry policy and what we should track next."),
        .init(role: .assistant, content: "Retry only when the address service times out.\n\n```swift\nlet policy = RetryPolicy(attempts: 2, delay: .seconds(1))\n```\n\nTrack the timeout rate by region for another week before expanding the pilot.")
    ]
    store.selectedBot = bot
    for scheme in [ColorScheme.light, .dark] {
        for details in [true, false] {
            store.showInfo = details
            let data = try #require(await SnapshotRenderer.contentPNG(store: store, size: HeadlessSnapshot.size, scale: 1, scheme: scheme))
            try data.write(to: directory.appending(path: "\(scheme)-\(details ? "details" : "chat").png"))
        }
    }
}

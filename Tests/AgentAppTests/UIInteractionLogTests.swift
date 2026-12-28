import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// The opt-in, local interaction log (#todo-6680): off means nothing, on means metadata only.
/// The tests that switch a log on have no `await`, so nothing else on the main actor can write into it.
@Suite("UIInteractionLogTests") @MainActor
final class UIInteractionLogTests {
    /// Each test has its own, removed with the test.
    private let folder = FileManager.default.temporaryDirectory.appending(path: "ui-usage-\(UUID().uuidString)")
    deinit { try? FileManager.default.removeItem(at: folder) }

    private final class Clock { var date = Date(timeIntervalSince1970: 1_800_000_000) }

    private func makeLog(maxFileBytes: Int = UIInteractionLogWriter.defaultMaxFileBytes) -> (log: UIInteractionLog, url: URL, clock: Clock) {
        let url = folder.appending(path: "log/ui-usage.jsonl")
        let clock = Clock()
        return (UIInteractionLog(writer: UIInteractionLogWriter(fileURL: url, maxFileBytes: maxFileBytes), now: { clock.date }), url, clock)
    }

    private func enable(_ log: UIInteractionLog) {
        log.setEnabled(true)
        log.setActive(true) // The test host is not the front app, and time in the background does not count.
    }

    private func lines(_ url: URL) throws -> [[String: Any]] {
        try String(contentsOf: url, encoding: .utf8).split(separator: "\n").map {
            try #require(try JSONSerialization.jsonObject(with: Data($0.utf8)) as? [String: Any])
        }
    }

    private func click(identifier: String? = nil, probe: String? = nil, role: String? = "AXButton", interactive: Bool = true, text: Bool = false,
                       key: Bool = true, dragged: Bool = false, changed: Bool = false, at date: Date = Date()) -> UIClickDiagnostics.ClickOutcome {
        .init(date: date, topLeft: CGPoint(x: 990, y: 10), windowSize: CGSize(width: 1000, height: 600), pane: .details, identifier: identifier, probe: probe,
              role: role, isInteractive: interactive, isText: text, windowWasKey: key, dragged: dragged, swallowed: false, changedSomething: changed)
    }

    private func useEverything(_ log: UIInteractionLog, _ clock: Clock) {
        log.show(.chat, chatID: UUID())
        log.showDetails(tab: .init(AgentInfoTab.overview), visible: true)
        clock.date += 4
        log.show(.todos)
        log.showDetails(tab: .init(AgentInfoTab.model), visible: true)
        log.noteClick(click(identifier: "chat.bot.edit", at: clock.date))
        for _ in 0..<40 { log.noteScroll(x: 0, y: -30, at: .zero, in: nil, height: 600) { .todos } }
        log.noteTyping(.search)
        clock.date += 1
        log.noteTyping(.search)
        log.noteTyping(.composer)
        clock.date += 3
        log.noteTyping(.composer)
        log.noteComposerSent()
        log.noteShortcut(key: "k", modifiers: .command)
    }

    // MARK: Off

    @Test func offByDefaultWritesNothing() throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let store = AppStore(demoMode: false, storeURL: folder.appending(path: "store.json"), autoStart: false, backendFactory: { _ in MockBackend() },
                             keyStore: MemoryKeyStore(), defaults: isolatedDefaults())
        #expect(store.defaults.object(forKey: UIInteractionLog.enabledKey) == nil)
        let (log, url, clock) = makeLog()
        log.start(store: store)
        #expect(!log.isEnabled)
        useEverything(log, clock)
        log.writer?.flush()
        #expect(!FileManager.default.fileExists(atPath: url.path))
        #expect(!FileManager.default.fileExists(atPath: url.deletingLastPathComponent().path), "not even the folder")
        #expect(UIInteractionLog.shared.writer == nil, "a test run never writes the real log")
    }

    @Test func switchingOffStopsWriting() throws {
        let (log, url, clock) = makeLog()
        enable(log)
        useEverything(log, clock)
        log.setEnabled(false)
        let size = try Data(contentsOf: url).count
        #expect(size > 0)
        useEverything(log, clock)
        log.writer?.flush()
        #expect(try Data(contentsOf: url).count == size)
    }

    // MARK: On

    @Test func eventsAreMetadataOnly() throws {
        let (log, url, clock) = makeLog()
        enable(log)
        useEverything(log, clock)
        log.setEnabled(false)
        let events = try lines(url)
        #expect(Set(events.compactMap { $0["event"] as? String }) == ["view_switch", "click", "scroll", "typing_session", "shortcut"])
        let allowed: Set<String> = ["ts", "event", "to", "from", "tab", "from_tab", "duration_ms", "returned", "control", "pane", "region", "dead_click", "reason",
                                    "direction", "events_count", "pages", "reversals", "field", "sent", "end", "keys", "command"]
        for event in events { #expect(Set(event.keys).isSubset(of: allowed), "\(event)") }

        let toTodos = try #require(events.first { $0["to"] as? String == "todos" })
        #expect(toTodos["from"] as? String == "chat" && toTodos["duration_ms"] as? Int == 4000)
        let tab = try #require(events.first { $0["to"] as? String == "details_tab" })
        #expect(tab["tab"] as? String == "model" && tab["from_tab"] as? String == "overview")
        let scrolls = events.filter { $0["event"] as? String == "scroll" }
        #expect(scrolls.count == 1, "40 wheel events are one line")
        #expect(scrolls.first?["events_count"] as? Int == 40 && scrolls.first?["direction"] as? String == "down" && scrolls.first?["pages"] as? Double == 2)
        let typing = events.filter { $0["event"] as? String == "typing_session" }
        #expect(typing.map { $0["field"] as? String } == ["search", "composer"])
        #expect(typing.map { $0["sent"] as? Bool } == [false, true] && typing.last?["duration_ms"] as? Int == 3000)
        #expect(events.contains { $0["keys"] as? String == "cmd_k" && $0["command"] as? String == "quickSwitcher" })
        #expect(events.last?["to"] as? String == "closed", "the last view gets its time")
        let mode = try FileManager.default.attributesOfItem(atPath: url.path)[.posixPermissions] as? Int
        #expect(mode == 0o600)
    }

    @Test func privateWordsNeverReachTheFile() throws {
        let (log, url, _) = makeLog()
        enable(log)
        let secrets = ["GitHub-admin", "konrad@example.com", "Jarvis", "sk-abcdefghijklmnopqrstuvwxyz", "budget 2027.xlsx"]
        for secret in secrets {
            for identifier in ["vault.secret.reveal.\(secret)", "integrations.connect.gmail.\(secret)", "inspector.todos.group.\(secret).disclosure", secret, "inspector.tab.\(secret)"] {
                log.noteClick(click(identifier: identifier, probe: secret, role: secret))
                log.noteClick(click(identifier: identifier))
            }
            log.noteShortcut(key: secret, modifiers: .command)
        }
        // Typing, copying and unknown shortcuts have no word in the log.
        for key in "hunter2".map(String.init) { log.noteShortcut(key: key, modifiers: []); log.noteShortcut(key: key, modifiers: .shift) }
        for key in ["c", "v", "x", "z"] { log.noteShortcut(key: key, modifiers: .command) }
        log.setEnabled(false)
        let text = try String(contentsOf: url, encoding: .utf8)
        for secret in secrets { #expect(!text.contains(secret), "\(secret)") }
        #expect(!text.contains("\"shortcut\""))
        let controls = Set(try lines(url).compactMap { $0["control"] as? String })
        #expect(controls == ["vault.secret.reveal.*", "integrations.connect.*", "inspector.todos.group.*.disclosure", "button", "content"])
    }

    @Test func aDeadClickIsOneThatHitNothingOrDidNothing() throws {
        let (log, url, _) = makeLog()
        enable(log)
        log.noteClick(click(role: nil, interactive: false))
        log.noteClick(click(identifier: "chat.bot.edit"))
        let alive = [click(changed: true), click(role: nil, interactive: false, changed: true), click(role: "AXTextArea", interactive: false, text: true),
                     click(role: nil, interactive: false, key: false), click(role: nil, interactive: false, dragged: true)]
        alive.forEach(log.noteClick)
        log.setEnabled(false)
        let clicks = try lines(url).filter { $0["event"] as? String == "click" }
        #expect(clicks.count == 7)
        #expect(clicks.map { $0["reason"] as? String } == ["no_target", "no_effect", nil, nil, nil, nil, nil])
        #expect(clicks.prefix(2).allSatisfy { $0["dead_click"] as? Bool == true && $0["region"] as? String == "top_right" })
    }

    /// The window-wide audit hands on what it found, and its own log still never gets a click that hit nothing.
    @Test func theClickAuditReportsClicksThatHitNothing() async throws {
        _ = NSApplication.shared
        let diagnostics = UIClickDiagnostics(fileURL: nil, deadClickDelayMs: 40)
        diagnostics.ignorePressedMouseButtonsForTesting = true
        diagnostics.ignoreGlobalAppWindowsForTesting = true
        var outcomes: [UIClickDiagnostics.ClickOutcome] = []
        diagnostics.interactionHooks = .init(pane: { _, _, _ in .chat }, finished: { outcomes.append($0) })
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 600, height: 500), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSView(frame: NSRect(x: 0, y: 0, width: 600, height: 500))
        defer { window.close() }
        let event = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: NSPoint(x: 300, y: 200), modifierFlags: [], timestamp: 0,
                                                    windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        diagnostics.auditMouseEvent(event, in: window)
        for _ in 0..<100 where outcomes.isEmpty { try await Task.sleep(for: .milliseconds(20)) }
        let outcome = try #require(outcomes.first)
        #expect(!outcome.isInteractive && outcome.pane == .chat)
        #expect(!diagnostics.recent.contains { $0.kind == "dead_click" || $0.kind == "click" })
    }

    @Test func aChatSwitchSaysOnlyWhetherItWentBack() throws {
        let (log, url, clock) = makeLog()
        enable(log)
        let first = UUID(), second = UUID()
        for chat in [first, second, first] { log.show(.chat, chatID: chat); clock.date += 2 }
        log.show(.chat, chatID: first)
        // In the background no time passes.
        log.setActive(false); clock.date += 3600; log.setActive(true)
        log.setEnabled(false)
        let views = try lines(url).filter { $0["to"] as? String == "chat" || $0["to"] as? String == "closed" }
        #expect(views.map { $0["returned"] as? Bool } == [nil, nil, true, nil])
        #expect(views.map { $0["duration_ms"] as? Int } == [0, 2000, 2000, 2000])
        let text = try String(contentsOf: url, encoding: .utf8)
        #expect(!text.contains(first.uuidString) && !text.contains(second.uuidString))
    }

    // MARK: The file

    @Test func theFileStaysUnderItsSizeAndKeepsTheNewest() throws {
        let url = folder.appending(path: "log/ui-usage.jsonl")
        let writer = UIInteractionLogWriter(fileURL: url, maxFileBytes: 8 * 1024), start = Date(timeIntervalSince1970: 1_800_000_000)
        for index in 0..<400 {
            let date = start.addingTimeInterval(Double(index))
            writer.append(.typingSession(field: .search, durationMs: index, sent: false, end: .idle), at: date)
            if index % 20 == 19 { writer.flush(now: date) }
        }
        #expect(try Data(contentsOf: url).count <= 8 * 1024)
        let kept = try lines(url).compactMap { $0["duration_ms"] as? Int }
        #expect(kept.last == 399 && kept == Array(kept[0]...399), "whole lines, oldest dropped first")
        #expect(try FileManager.default.contentsOfDirectory(atPath: url.deletingLastPathComponent().path) == ["ui-usage.jsonl"])
    }

    @Test func linesOlderThanThirtyDaysGo() throws {
        let url = folder.appending(path: "log/ui-usage.jsonl")
        let writer = UIInteractionLogWriter(fileURL: url), now = Date(timeIntervalSince1970: 1_800_000_000)
        for days in [40, 31, 29, 0] {
            writer.append(.typingSession(field: .composer, durationMs: days, sent: true, end: .sent), at: now.addingTimeInterval(Double(-days) * 86_400))
        }
        writer.flush(now: now)
        writer.prune(now: now)
        writer.flush(now: now)
        #expect(try lines(url).compactMap { $0["duration_ms"] as? Int } == [29, 0])
    }

    // MARK: Names shared with the source and the script

    private var root: URL { URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent() }

    @Test func everyNamedControlIsAConstantOfTheSource() throws {
        let folder = root.appending(path: "Sources/AgentApp")
        let files = try #require(FileManager.default.enumerator(at: folder, includingPropertiesForKeys: nil)).compactMap { $0 as? URL }
        // One pass over the source; searching all of it for each name takes many seconds.
        var constants: Set<String> = []
        for file in files where file.pathExtension == "swift" {
            for rest in try String(contentsOf: file, encoding: .utf8).components(separatedBy: "accessibilityIdentifier(\"").dropFirst() {
                constants.insert(String(rest.prefix { $0 != "\"" }))
            }
        }
        #expect(UIInteractionControls.identifiers.subtracting(constants).isEmpty)
        #expect(UIInteractionControls.identifiers.allSatisfy { !$0.contains("\\(") })
    }

    /// The script says what is never used, so it must know all there is.
    @Test func theScriptKnowsEveryViewTabAndCommand() throws {
        let script = try String(contentsOf: root.appending(path: "scripts/ui-usage-summary.py"), encoding: .utf8)
        func words(_ name: String) throws -> Set<String> {
            let start = try #require(script.range(of: "\n\(name) = (")), end = try #require(script.range(of: ")", range: start.upperBound..<script.endIndex))
            return Set(script[start.upperBound..<end.lowerBound].split(separator: "\"").map(String.init).filter { $0.first?.isLetter == true })
        }
        #expect(try words("PLACES") == Set(UIInteraction.Place.allCases.map(\.rawValue)).subtracting(["details_tab", "closed"]))
        #expect(try words("DETAILS_TABS") == Set(AgentInfoTab.allCases.map(\.stableKey)))
        #expect(try words("SETTINGS_PANES") == Set(SettingsLayout.Pane.allCases.map { UIInteraction.Tab($0).name }))
        #expect(try words("COMMANDS") == Set(AppCommand.allCases.map(\.rawValue)))
        #expect(try words("ALWAYS_VISIBLE").isSubset(of: UIInteractionControls.probes))
    }
}

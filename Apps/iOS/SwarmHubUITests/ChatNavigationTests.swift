import Network
import XCTest

/// A loopback-only read fixture. The app uses its normal directory, navigation and polling code.
private final class ChatServer: @unchecked Sendable {
    private let queue = DispatchQueue(label: "chat.ui.fixture")
    private let listener: NWListener
    private let exchangeFixture: Bool
    private let takesMessages: Bool
    private var revision = 0
    private var failedPageReads = 0
    private var pageAvailable: Bool
    private var sentTexts: [String] = []
    private var holdsHistory = false
    private var heldAnswers: [() -> Void] = []
    let firstPageFailure = XCTestExpectation(description: "Automatic backfill requested the earlier page")

    init(exchangeFixture: Bool = false, simulatePagingOutage: Bool = false, takesMessages: Bool = false) throws {
        self.takesMessages = takesMessages
        pageAvailable = !simulatePagingOutage
        self.exchangeFixture = exchangeFixture
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        listener = try NWListener(using: parameters)
    }

    func start() throws -> UInt16 {
        let ready = XCTestExpectation(description: "Loopback fixture listening")
        listener.stateUpdateHandler = { state in
            if case .ready = state { ready.fulfill() }
        }
        listener.newConnectionHandler = { [weak self] connection in
            guard let self else { connection.cancel(); return }
            connection.start(queue: queue)
            respond(to: connection)
        }
        listener.start(queue: queue)
        XCTAssertEqual(XCTWaiter.wait(for: [ready], timeout: 5), .completed)
        return try XCTUnwrap(listener.port?.rawValue)
    }

    func update(to value: Int) { queue.sync { revision = value } }
    func stop() { listener.cancel() }
    /// Keeps every answer about a chat's messages back until `releaseHistory`.
    func holdHistory() { queue.sync { holdsHistory = true } }
    func releaseHistory() {
        queue.sync {
            holdsHistory = false
            heldAnswers.forEach { $0() }
            heldAnswers = []
        }
    }
    var heldReads: Int { queue.sync { heldAnswers.count } }
    /// The text of every message the app has posted to a bot.
    var messages: [String] { queue.sync { sentTexts } }

    // Initial backfill and scrolling near the top both request the older page automatically.
    // Simulate an outage until the reader can retry from the visible paging button.
    func restorePaging() { queue.sync { pageAvailable = true } }

    private func respond(to connection: NWConnection, prefix: Data = Data()) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 16384) { data, _, complete, error in
            guard let data, error == nil else { connection.cancel(); return }
            let request = prefix + data
            guard let end = request.range(of: Data("\r\n\r\n".utf8)) else {
                if complete || request.count > 16384 { connection.cancel() }
                else { self.respond(to: connection, prefix: request) }
                return
            }
            let head = String(decoding: request[..<end.lowerBound], as: UTF8.self)
            let body = request[end.upperBound...]
            let length = head.split(separator: "\r\n").first { $0.lowercased().hasPrefix("content-length:") }
                .flatMap { Int($0.drop { $0 != ":" }.dropFirst().trimmingCharacters(in: .whitespaces)) } ?? 0
            if body.count < length {
                if complete || request.count > 65536 { connection.cancel() }
                else { self.respond(to: connection, prefix: request) }
                return
            }
            let parts = head.split(separator: " ")
            let isGet = parts.first == "GET"
            let unavailable = isGet && !self.pageAvailable && parts[1].hasPrefix("/api/history/") &&
                parts[1].contains("before=")
            if unavailable {
                self.failedPageReads += 1
                if self.failedPageReads == 1 { self.firstPageFailure.fulfill() }
            }
            var response = isGet && !unavailable ? self.answer(String(parts[1])) : [:]
            if parts.first == "POST", parts[1].hasSuffix("/messages"),
               let message = (try? JSONSerialization.jsonObject(with: Data(body))) as? [String: Any] {
                self.sentTexts.append(message["text"] as? String ?? "")
                response = ["task_id": self.sentTexts.count]
            }
            let noVoice = parts.first == "POST" && parts[1] == "/api/voice/transcribe"
            if noVoice { response = ["code": "voice_not_configured", "error": "Voice transcription is not set up."] }
            let status = unavailable || noVoice ? "503 Service Unavailable" : "200 OK"
            let answer = (try? JSONSerialization.data(withJSONObject: response)) ?? Data()
            let headers = "HTTP/1.1 \(status)\r\nContent-Type: application/json\r\nContent-Length: \(answer.count)\r\nConnection: close\r\n\r\n"
            let send = { connection.send(content: Data(headers.utf8) + answer, completion: .contentProcessed { _ in connection.cancel() }) }
            if self.holdsHistory, isGet, parts[1].hasPrefix("/api/history/") { self.heldAnswers.append(send) } else { send() }
        }
    }

    private func answer(_ path: String) -> [String: Any] {
        let names = exchangeFixture ? ["Admin", "Jarvis", "RunStage", "Operator"] : ["Alpha", "Beta"]
        if path == "/api/bots" {
            return ["bots": names.map { ["id": $0, "name": $0, "agent_name": $0, "main": false, "template": "", "model": "", "instructions": "", "projects": [], "unread": 0, "read_through": 0] as [String: Any] }]
        }
        if path.hasPrefix("/api/workspace") {
            return ["core": "fixture", "bot_message_queue": takesMessages, "agents": names.map { ["address": $0, "name": $0, "state": "live", "created_ms": 1] as [String: Any] }, "templates": []]
        }
        if path.hasPrefix("/api/history/") {
            if exchangeFixture { return ["items": [], "before": NSNull()] }
            let beta = path.contains("/Beta/")
            let older = path.contains("before=")
            let ids = older ? 1...20 : (beta ? 1...51 : 21...(revision >= 1 ? 51 : 50))
            return ["items": ids.map { id in
                var text = "\(beta ? "Beta" : "Alpha") row \(id)"
                if !beta, revision >= 1, (21...50).contains(id) { text += "!" }
                if !beta, revision >= 2, id == 51 {
                    text = String(repeating: "Growing reply\n", count: 120) + "\n# Stream end"
                }
                return ["id": id, "kind": "reply", "text": text, "at_ms": id, "state": "sent"] as [String: Any]
            }, "before": older || beta ? NSNull() as Any : 21]
        }
        if path.hasPrefix("/api/bots/history") {
            if exchangeFixture {
                let exchanges = [
                    ("Admin", "Jarvis", "ask", true, "Review the staging account.\nAsk details on a second line."),
                    ("Jarvis", "RunStage", "ask", true, "Verify the existing staging account before the next release."),
                    ("Jarvis", "Operator", "tell", false, "I sent a request to verify the staging account."),
                    ("Jarvis", "Admin", "reply", true, "The review is complete.")
                ]
                let items = exchanges.enumerated().map { index, exchange -> [String: Any] in
                    let (from, to, kind, wakes, body) = exchange
                    return [
                        "id": index + 1, "kind": "message", "text": body, "at_ms": 1000 + index,
                        "unread": false, "notify": false, "direction": from == "Jarvis" ? "out" : "in",
                        "message": [
                            "id": index + 1, "from": ["id": from, "name": from], "to": ["id": to, "name": to],
                            "kind": kind, "text": body, "wakes": wakes
                        ] as [String: Any]
                    ]
                }
                return ["items": items, "more": false]
            }
            return ["items": [], "more": false]
        }
        if path.hasPrefix("/api/approvals") { return ["pending": []] }
        return [:]
    }
}

final class ChatNavigationTests: XCTestCase {
    @MainActor func testBotExchangeCardsOpenIndividually() throws {
        continueAfterFailure = false
        let server = try ChatServer(exchangeFixture: true)
        defer { server.stop() }
        let port = try server.start()
        let app = XCUIApplication()
        app.launchArguments = ["-ServerAddress", "http://127.0.0.1:\(port)", "-ServerToken", "fixture", "-OpenBot", "Jarvis"]
        app.launch()
        defer { app.terminate() }

        let cards = app.buttons.matching(identifier: "chat.bot_exchange")
        let labels = [
            "Admin to Jarvis. Ask. Wakes bot",
            "Jarvis to RunStage. Ask. Wakes bot",
            "Jarvis to Operator. Tell. For bot info",
            "Jarvis to Admin. Reply. Wakes bot"
        ]
        let expected = labels.map { cards.matching(NSPredicate(format: "label BEGINSWITH %@", $0)).firstMatch }
        for card in expected {
            XCTAssertTrue(card.wait(for: \.isHittable, toEqual: true, timeout: 12))
            XCTAssertEqual(card.value as? String, "Folded")
        }
        XCTAssertEqual(cards.count, 4)
        let screenshot = XCTAttachment(screenshot: app.screenshot())
        screenshot.name = "Inter-bot cards on iPhone"
        screenshot.lifetime = .keepAlways
        add(screenshot)

        for (index, card) in expected.enumerated() {
            card.coordinate(withNormalizedOffset: .zero).withOffset(CGVector(dx: 6, dy: card.frame.height / 2)).tap()
            XCTAssertEqual(card.value as? String, "Unfolded", "Card \(index) should unfold on left-edge tap")
            for (otherIndex, other) in expected.enumerated() where otherIndex != index {
                XCTAssertEqual(other.value as? String, "Folded", "Card \(otherIndex) should stay folded when card \(index) opens")
            }
            card.tap()
            XCTAssertEqual(card.value as? String, "Folded", "Card \(index) should fold again on tap")
        }
    }

    @MainActor func testReadingPagingJumpAndSwitchingBots() throws {
        continueAfterFailure = false
        let server = try ChatServer(simulatePagingOutage: true)
        defer { server.stop() }
        let port = try server.start()
        let app = XCUIApplication()
        app.launchArguments = ["-ServerAddress", "http://127.0.0.1:\(port)", "-ServerToken", "fixture"]
        app.launch()
        defer { app.terminate() }
        func visible(_ element: XCUIElement) {
            XCTAssertTrue(element.wait(for: \.isHittable, toEqual: true, timeout: 12), "\(element) should be visible")
        }
        func open(_ name: String) {
            let row = app.buttons.matching(NSPredicate(format: "label CONTAINS %@", name)).firstMatch
            visible(row)
            row.tap()
        }

        open("Alpha")
        visible(app.staticTexts["Alpha row 50"])
        let scroll = app.scrollViews.firstMatch
        scroll.swipeDown(velocity: .slow)
        let jump = app.buttons["chat.jumpToNewest"]
        visible(jump)
        let bounds = scroll.frame
        func rows(in node: XCUIElementSnapshot) -> [XCUIElementSnapshot] {
            if node.elementType == .staticText, node.label.hasPrefix("Alpha row"),
               bounds.contains(CGPoint(x: node.frame.midX, y: node.frame.midY)) { return [node] }
            return node.children.flatMap { rows(in: $0) }
        }
        let anchor = try XCTUnwrap(try rows(in: scroll.snapshot()).min {
            abs($0.frame.midY - bounds.midY) < abs($1.frame.midY - bounds.midY)
        })
        let initialY = anchor.frame.minY
        let updated = app.staticTexts[anchor.label + "!"]
        server.update(to: 1)
        visible(updated)
        let arrivalDelta = updated.frame.minY - initialY
        print("Reading row displacement after arrival: \(arrivalDelta) pt")
        XCTAssertLessThan(abs(arrivalDelta), 8, "An arrival moved the row being read")

        jump.tap()
        visible(app.staticTexts["Alpha row 51"])
        server.update(to: 2)
        visible(app.staticTexts["Stream end"])
        let earlier = app.buttons["Earlier messages"]
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.15, dy: 0.032)).tap()
        if !earlier.wait(for: \.isHittable, toEqual: true, timeout: 3) {
            for _ in 0..<20 where !earlier.isHittable { scroll.swipeDown(velocity: .fast) }
        }
        visible(earlier)
        let first = app.staticTexts["Alpha row 21!"]
        visible(first)
        wait(for: [server.firstPageFailure], timeout: 8)
        let firstY = first.frame.minY
        server.restorePaging()
        earlier.tap()
        XCTAssertTrue(earlier.waitForNonExistence(timeout: 8))
        visible(first)
        let pageDelta = first.frame.minY - firstY
        print("Reading row displacement after paging: \(pageDelta) pt")
        XCTAssertLessThan(abs(pageDelta), 8, "Paging moved the first previously visible row")

        app.navigationBars.buttons.element(boundBy: 0).tap()
        open("Beta")
        visible(app.staticTexts["Beta row 51"])
        XCTAssertFalse(jump.isHittable)
    }

    /// After a restart the phone has an old copy of the chat, and the server takes its time to send the current messages.
    @MainActor func testASlowServerNeverMakesSavedMessagesLookCurrent() throws {
        continueAfterFailure = false
        let server = try ChatServer()
        defer { server.stop() }
        let port = try server.start()
        let app = XCUIApplication()
        func launch(patience: Int) {
            app.launchArguments = ["-ServerAddress", "http://127.0.0.1:\(port)", "-ServerToken", "fixture", "-OpenBot", "Alpha",
                                   "-ChatPatience", "\(patience)"]
            app.launch()
        }
        defer { app.terminate() }
        let old = app.staticTexts["Alpha row 50"]
        let current = app.staticTexts["Alpha row 51"]
        let loading = app.descendants(matching: .any).matching(identifier: "chat.loading").firstMatch
        let notice = app.descendants(matching: .any).matching(identifier: "chat.savedNotice").firstMatch

        // The list of bots shows a bot's last message under its name, and it is still on screen while the chat slides in.
        // One snapshot, so that nothing moves between two looks.
        func chatShowsOld() throws -> Bool {
            func shows(_ node: XCUIElementSnapshot) -> Bool {
                if node.elementType == .button, node.label.hasPrefix("Alpha, ") { return false }
                if node.elementType == .staticText, node.label == "Alpha row 50" { return true }
                return node.children.contains(where: shows)
            }
            return shows(try app.snapshot())
        }

        launch(patience: 60)
        XCTAssertTrue(old.wait(for: \.isHittable, toEqual: true, timeout: 12))
        XCUIDevice.shared.press(.home)
        Thread.sleep(forTimeInterval: 1)
        app.terminate()

        // The server now has row 51 and other words in every older row. It holds them back.
        server.update(to: 1)
        server.holdHistory()
        launch(patience: 1)
        XCTAssertTrue(notice.waitForExistence(timeout: 12), "Past the wait, the saved messages show with their mark")
        XCTAssertTrue(try chatShowsOld(), "The phone does have the old copy")
        let saved = XCTAttachment(screenshot: app.screenshot())
        saved.name = "Saved messages, marked"
        saved.lifetime = .keepAlways
        add(saved)
        app.terminate()

        launch(patience: 60)
        XCTAssertTrue(loading.waitForExistence(timeout: 12))
        let end = Date().addingTimeInterval(4)
        while Date() < end {
            XCTAssertFalse(try chatShowsOld(), "An old message shows while the current ones load")
        }
        XCTAssertTrue(loading.exists)
        XCTAssertGreaterThan(server.heldReads, 0, "The app is waiting for the server")
        let waiting = XCTAttachment(screenshot: app.screenshot())
        waiting.name = "Current messages loading"
        waiting.lifetime = .keepAlways
        add(waiting)

        server.releaseHistory()
        XCTAssertTrue(current.wait(for: \.isHittable, toEqual: true, timeout: 12), "The chat opens at its newest message")
        XCTAssertFalse(try chatShowsOld())
        XCTAssertFalse(loading.exists)
        XCTAssertFalse(notice.exists)
        XCTAssertFalse(app.buttons["chat.jumpToNewest"].exists)
    }

    /// Dictation and input methods leave marked text in the box. `-ComposerMarkedText` opens some when the box gets the
    /// keyboard, because a simulator cannot dictate.
    @MainActor func testSendingWhileACompositionIsOpenEmptiesTheBox() throws {
        continueAfterFailure = false
        let server = try ChatServer(takesMessages: true)
        defer { server.stop() }
        let port = try server.start()
        let dictated = "Please check the staging server before the next release and tell me what you found there"
        let app = XCUIApplication()
        app.launchArguments = ["-ServerAddress", "http://127.0.0.1:\(port)", "-ServerToken", "fixture", "-OpenBot", "Alpha",
                               "-ComposerMarkedText", dictated]
        app.launch()
        defer { app.terminate() }

        let input = app.textViews["chat.input"]
        XCTAssertTrue(input.wait(for: \.isHittable, toEqual: true, timeout: 12))
        let microphone = app.buttons["chat.voiceRecord"]
        XCTAssertTrue(microphone.isHittable, "The microphone stands beside the empty box")
        input.tap()
        let composed = expectation(for: NSPredicate(format: "value == %@", dictated), evaluatedWith: input)
        wait(for: [composed], timeout: 5)
        let height = input.frame.height

        app.buttons["chat.send"].doubleTap()
        XCTAssertTrue(app.staticTexts[dictated].waitForExistence(timeout: 5), "The message shows as a bubble")
        XCTAssertEqual(input.value as? String, "", "The box is empty when the bubble shows")
        XCTAssertLessThan(input.frame.height, height, "The empty box is one line again")
        XCTAssertTrue(microphone.isHittable)
        XCTAssertFalse(app.buttons["chat.voiceCancel"].exists, "The second tap does not start a recording")

        // The box still has the keyboard: typing needs no tap.
        input.typeText("Next")
        XCTAssertEqual(input.value as? String, "Next")
        Thread.sleep(forTimeInterval: 2)
        XCTAssertEqual(server.messages, [dictated], "A quick double tap sends once")
        XCTAssertEqual(input.value as? String, "Next", "Nothing puts the sent words back")

        let screenshot = XCTAttachment(screenshot: app.screenshot())
        screenshot.name = "Message box after sending"
        screenshot.lifetime = .keepAlways
        add(screenshot)
    }

    @MainActor func testARecordingWaitsWhenTheServerCannotTranscribe() throws {
        continueAfterFailure = false
        let server = try ChatServer(takesMessages: true)
        defer { server.stop() }
        let port = try server.start()
        let app = XCUIApplication()
        app.launchArguments = ["-ServerAddress", "http://127.0.0.1:\(port)", "-ServerToken", "fixture", "-OpenBot", "Alpha"]
        app.launch()
        defer { app.terminate() }
        let microphone = app.buttons["chat.voiceRecord"]
        let cancel = app.buttons["chat.voiceCancel"]
        XCTAssertTrue(microphone.wait(for: \.isHittable, toEqual: true, timeout: 12))

        microphone.tap()
        let allow = XCUIApplication(bundleIdentifier: "com.apple.springboard").alerts.buttons.element(boundBy: 1)
        if allow.waitForExistence(timeout: 2) { allow.tap() }
        guard cancel.waitForExistence(timeout: 5) else { throw XCTSkip("This machine has no microphone to record from") }
        cancel.tap()
        XCTAssertTrue(microphone.waitForExistence(timeout: 3))
        XCTAssertTrue(app.textViews["chat.input"].isHittable)

        // Held for two seconds: letting go sends. The server has no transcription, so the recording waits.
        microphone.press(forDuration: 2)
        let retry = app.buttons["chat.voiceRetry"]
        XCTAssertTrue(retry.waitForExistence(timeout: 8))
        XCTAssertTrue(app.staticTexts["Voice transcription is not set up on this server."].exists)
        XCTAssertTrue(app.textViews["chat.input"].isHittable, "Writing stays possible")
        let screenshot = XCTAttachment(screenshot: app.screenshot())
        screenshot.name = "Voice message without transcription"
        screenshot.lifetime = .keepAlways
        add(screenshot)

        app.terminate()
        app.launch()
        XCTAssertTrue(app.buttons["chat.voiceSendPending"].waitForExistence(timeout: 12), "The recording is kept")
        app.buttons["chat.voiceDiscardPending"].tap()
        XCTAssertTrue(microphone.wait(for: \.isEnabled, toEqual: true, timeout: 3))
    }
}

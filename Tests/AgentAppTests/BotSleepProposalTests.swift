import AppKit
import SwiftUI
import Testing
@testable import AgentApp

private func fence(_ fields: String) -> String {
    "```swarmhub\n{\"op\":\"set_sleep\"," + fields + "}\n```"
}

@Test func sleepBlocksParseAndFold() throws {
    let offer = fence(#""sleeping":true,"bots":[" Research ","research","Writer"],"reason":"Idle""#)
    let request = try #require(HerdrSleepRequest.requests(in: offer).first)
    #expect(request.bots == ["Research", "Writer"] && request.sleeping && request.reason == "Idle")
    #expect(SwarmhubSummary.lines(in: offer).map(\.summary) == ["Offered to put Research, Writer to sleep"])
    #expect(SwarmhubBlock.visibleText(offer).isEmpty)
    for (field, sleeping) in [(#""sleeping":false"#, false), (#""action":"sleep""#, true), (#""action":"wake""#, false)] {
        let reply = fence(field + #","bot":"Writer""#)
        #expect(HerdrSleepRequest.requests(in: reply).first?.sleeping == sleeping)
        #expect(SwarmhubSummary.lines(in: reply).first?.symbol == (sleeping ? "moon.zzz" : "sun.max"))
    }
    for fields in [#""bot":"Writer""#, #""bot":"Writer","sleeping":1"#, #""sleeping":true"#,
                   #""bot":"Writer","sleeping":"false""#, #""bots":[],"sleeping":true"#,
                   #""action":"awake","bot":"Writer""#, #""action":"wake","sleeping":true,"bot":"Writer""#] {
        #expect(HerdrSleepRequest.requests(in: fence(fields)).isEmpty)
        #expect(SwarmhubSummary.lines(in: fence(fields)).isEmpty)
    }
    #expect(HerdrSleepRequest.requests(in: String(offer.dropLast(3))).isEmpty)
    #expect(HerdrSleepRequest.requests(in: Array(repeating: offer, count: 6).joined(separator: "\n")).count == HerdrSleepRequest.perReply)
    #expect(HerdrSleepRequest(["op": "set_sleep", "bot": "X", "sleeping": true, "reason": String(repeating: "a", count: 300)])?.reason?.count == HerdrSleepRequest.reasonLimit)
    #expect(HerdrSleepRequest(["op": "set_sleep", "bots": Array(repeating: "X", count: HerdrSleepRequest.botLimit + 1), "sleeping": true]) == nil)
}

@Test @MainActor func sleepBriefFitsOnlyTheCapableMainBot() throws {
    let (store, server, main) = sleepFixture { _ in (404, [:]) }
    let peer = Bot(name: "Research", backend: .herdr)
    store.bots.append(peer)
    store.setCanManageBots(main, true)
    #expect(try store.herdrBackend(for: main).sleepBrief == nil)
    store.applySleepingBots([], on: server)
    let backend = try store.herdrBackend(for: main)
    let notes = (backend.notes.map(\.note) + backend.rosters.map(\.note)).joined(separator: "\n\n")
    #expect(notes.utf8.count <= HerdrClient.notesBytes, "\(notes.utf8.count) bytes")
    #expect(backend.launchInstructions?.contains(HerdrSleepRequest.brief) == true)
    #expect(try store.herdrBackend(for: peer).launchInstructions?.contains(HerdrSleepRequest.marker) == false)
}

@Test @MainActor func sleepOffersRequireApprovalAndRespectScope() async throws {
    let calls = AwaitableLog<String>()
    let (store, server, main) = sleepFixture { request in
        guard let data = request.bodyData, let body = try? JSONDecoder().decode([String: Bool].self, from: data),
              let state = body["sleeping"], let url = request.url, request.httpMethod == "POST" else { return (400, [:]) }
        calls.append(url.path + "=\(state)")
        return (200, ["bot": sleepMember(url.lastPathComponent, sleeping: state)])
    }
    let peer = Bot(name: "Writer", backend: .herdr), asleep = Bot(name: "Research", backend: .herdr)
    let demo = Bot(name: "Demo", backend: .herdr, isDemo: true), foreign = Bot(name: "Remote", backend: .herdr)
    let archive = Bot(name: "Archive", backend: .herdr)
    archive.archivedMembers = []
    let other = HerdrServer(id: "other", name: "Other", kind: .address, address: server.address)
    // A list an older build left with two servers (one server keeps no second one through `saveHerdrServer`).
    store.saveHerdrServers(store.herdrServers + [other]); store.setHerdrToken(UUID().uuidString, for: other)
    store.defaults.set(other.id, forKey: HerdrServer.botKey(foreign.id))
    store.bots += [peer, asleep, demo, foreign, archive]
    let reply = ChatMessage(role: .assistant, content: fence(#""bots":["Owner","Writer","Research","Missing","Demo","Remote","Archive"],"sleeping":true,"decision":"decided""#))
    main.messages = [reply]
    store.setCanManageBots(main, true)
    #expect(store.pendingHerdrSleepRequests(for: main).isEmpty)
    store.applySleepingBots([asleep.id.uuidString.lowercased()], on: server)
    store.applySleepingBots([], on: other)
    peer.messages = [reply]
    #expect(store.pendingHerdrSleepRequests(for: peer).isEmpty)
    for state in [TurnState.incomplete, .stopped, .notSent] {
        reply.turnState = state
        #expect(store.pendingHerdrSleepRequests(for: main).isEmpty)
    }
    reply.turnState = .finished
    reply.isStreaming = true
    #expect(store.pendingHerdrSleepRequests(for: main).isEmpty)
    reply.isStreaming = false
    let pending = try #require(store.pendingHerdrSleepRequests(for: main).first)
    #expect(pending.targets == [peer] && calls.all.isEmpty)
    #expect(store.needsAttention(main))
    #expect(store.workspaceActivity(attentionOnly: true).map(\.detail) == ["Review a sleep suggestion"])
    #expect(await store.acceptHerdrSleep(pending, manager: main, inInbox: true) == nil)
    let path = "/api/bots/" + peer.id.uuidString.lowercased()
    #expect(calls.all == [path + "=true"])
    #expect(store.isSleeping(peer) && store.pendingHerdrSleepRequests(for: main).isEmpty)
    let record = try #require(store.herdrSleepRecords(for: main).first)
    #expect(record.changes.map(\.wasSleeping) == [false] && store.recentInboxDecisions.first?.outcome == "Put to sleep")
    await store.undoHerdrSleep(record, inInbox: true)
    #expect(calls.all == [path + "=true", path + "=false"] && !store.isSleeping(peer))
    #expect(store.herdrSleepRecords(for: main).isEmpty && !store.needsAttention(main))
    #expect(store.recentInboxDecisions.first?.outcome == "Sleep change undone")
    main.messages.append(ChatMessage(role: .assistant, content: fence(#""bot":"Research","action":"wake""#)))
    #expect(store.workspaceActivity(attentionOnly: true).map(\.detail) == ["Review a wake suggestion"])
    let wake = try #require(store.pendingHerdrSleepRequests(for: main).first)
    store.dismissHerdrSleep(wake, inInbox: true)
    #expect(await store.acceptHerdrSleep(wake, manager: main) == nil)
    #expect(store.workspaceActivity(attentionOnly: true).isEmpty && calls.all.count == 2 && store.isSleeping(asleep))
    #expect(store.recentInboxDecisions.first?.outcome == "Wake suggestion dismissed")
    main.messages.append(ChatMessage(role: .assistant, content: fence(#""bot":"Research","sleeping":true"#)))
    #expect(store.pendingHerdrSleepRequests(for: main).isEmpty)
}

@Test @MainActor func partialSleepFailureKeepsUndoForConfirmedBots() async throws {
    let peer = Bot(name: "Writer", backend: .herdr), rejected = Bot(name: "Research", backend: .herdr)
    let id = peer.id.uuidString.lowercased()
    let (store, server, main) = sleepFixture { request in
        guard request.url?.lastPathComponent == id, let data = request.bodyData,
              let value = try? JSONDecoder().decode([String: Bool].self, from: data)["sleeping"] else {
            return (503, ["error": "Unavailable"])
        }
        return (200, ["bot": sleepMember(id, sleeping: value)])
    }
    store.bots += [peer, rejected]
    store.applySleepingBots([], on: server)
    store.setCanManageBots(main, true)
    main.messages = [ChatMessage(role: .assistant, content: fence(#""bots":["Writer","Research"],"sleeping":true"#))]
    let pending = try #require(store.pendingHerdrSleepRequests(for: main).first)
    _ = await store.acceptHerdrSleep(pending, manager: main)
    let record = try #require(store.herdrSleepRecords(for: main).first)
    #expect(record.names == peer.name && record.error?.contains(rejected.name) == true)
    #expect(!store.isSleeping(rejected) && store.pendingHerdrSleepRequests(for: main).isEmpty)
    await store.undoHerdrSleep(record)
    #expect(!store.isSleeping(peer) && store.herdrSleepRecords(for: main).isEmpty)
}

@Test @MainActor func mountedSleepCardAppliesBothDirections() async throws {
    let calls = AwaitableLog<Bool>()
    let peer = Bot(name: "Research", backend: .herdr)
    let path = "/api/bots/" + peer.id.uuidString.lowercased()
    let (store, server, main) = sleepFixture { request in
        guard request.httpMethod == "POST", request.url?.path == path, let data = request.bodyData,
              let state = try? JSONDecoder().decode([String: Bool].self, from: data)["sleeping"] else { return (400, [:]) }
        calls.append(state)
        return (200, ["bot": sleepMember(request.url!.lastPathComponent, sleeping: state)])
    }
    store.bots.append(peer)
    store.applySleepingBots([], on: server)
    store.setCanManageBots(main, true)
    let app = NSApplication.shared
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let previous = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(previous ?? false, forAttribute: enhanced) }
    let size = CGSize(width: 720, height: 150)
    let host = NSHostingView(rootView: HerdrSleepRequestCard(manager: main).environmentObject(store)
        .environment(\.colorScheme, .light)
        .frame(width: size.width, height: size.height).background(Color.white))
    let window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }

    for sleeping in [true, false] {
        main.messages.append(ChatMessage(role: .assistant, content: fence("\"bot\":\"Research\",\"sleeping\":\(sleeping)")))
        let before = try await mountedText(host)
        #expect(before.contains("Research") && before.contains("Dismiss"))
        #expect(calls.all == (sleeping ? [] : [true]))
        try await press(sleeping ? "Put to sleep" : "Wake up", in: host)
        try await waitUntil { !store.herdrSleepRecords(for: main).isEmpty }
        let after = try await mountedText(host)
        #expect(after.contains("Undo") && after.contains("Done") && !after.contains("Dismiss"))
        #expect(store.isSleeping(peer) == sleeping)
        try await press("Done", in: host)
        try await waitUntil { store.herdrSleepRecords(for: main).isEmpty }
    }
    #expect(calls.all == [true, false])
}

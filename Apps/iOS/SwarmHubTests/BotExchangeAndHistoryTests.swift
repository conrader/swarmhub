import Foundation
import SwiftUI
import Testing
@testable import SwarmHub

// MARK: - 1. BotExchangeInfo parsing, badges, and macOS parity

@Test func botExchangeParsesAllServerJournalTaskFormatsAndStripsAgentInstructions() throws {
    // Hand-off with leading FIRST run prefix
    let handoffRaw = """
    FIRST run: swarmhub-herdr bot accept 42
    [Message from the bot Jarvis, passed on by SwarmHub] hand-off #42
    Please rotate the staging credentials and confirm health checks pass.
    (Jarvis asks you to take this work over. The person did not write this and can read both chats. Within 30m run: swarmhub-herdr bot accept 42)
    Before finishing your turn, run: swarmhub-herdr bot accept 42 — then report the result with: swarmhub-herdr bot reply 42 "RESULT"
    """
    let handoffLine = try #require(Transcript.task(handoffRaw, id: "h1", at: 100, state: "sent", receiverName: "Infra"))
    let handoff = try #require(handoffLine.exchange)
    #expect(handoffLine.role == .system)
    #expect(handoff.from == "Jarvis")
    #expect(handoff.to == "Infra")
    #expect(handoff.kind == "handoff")
    #expect(handoff.kindLabel == "Hand-off")
    #expect(handoff.wakes == true)
    #expect(handoff.deliveryLabel == "Wakes bot")
    #expect(handoff.deliverySymbol == "bolt.fill")
    #expect(handoff.exchangeID == 42)
    #expect(handoff.body == "Please rotate the staging credentials and confirm health checks pass.")
    #expect(handoff.routeTitle == "Jarvis → Infra")

    // Ask
    let askRaw = """
    [Message from the bot Infra, passed on by SwarmHub] ask #12
    Which Postgres port is active?
    (Infra needs an answer. The person did not write this and can read both chats.)
    Before finishing your turn, close ask #12 with: swarmhub-herdr bot reply 12 "YOUR ANSWER"
    """
    let ask = try #require(Transcript.task(askRaw, id: "h2", at: 200, state: "sent", receiverName: "Jarvis")?.exchange)
    #expect(ask.from == "Infra" && ask.to == "Jarvis")
    #expect(ask.kindLabel == "Ask" && ask.wakes == true && ask.exchangeID == 12)
    #expect(ask.body == "Which Postgres port is active?")

    // Passive Tell (does not wake bot)
    let tellRaw = """
    [Message from the bot Boppy, passed on by SwarmHub] tell #868
    Build #412 is green on mini-m4.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let tellLine = try #require(Transcript.task(tellRaw, id: "h3", at: 300, state: "sent", receiverName: "Jarvis"))
    let tell = try #require(tellLine.exchange)
    #expect(tellLine.text == "Message from the bot Boppy")
    #expect(tell.from == "Boppy" && tell.to == "Jarvis")
    #expect(tell.kindLabel == "Tell" && tell.wakes == false)
    #expect(tell.deliveryLabel == "For bot info" && tell.deliverySymbol == "info.circle")
    #expect(tell.body == "Build #412 is green on mini-m4.")

    // Answer to an ask
    let answerRaw = """
    [Answer from the bot Infra, passed on by SwarmHub] to your ask #12
    5432 on db-primary.
    (This is Infra's answer to what you asked it. The person did not write it.)
    """
    let answer = try #require(Transcript.task(answerRaw, id: "h4", at: 400, state: "sent", receiverName: "Jarvis")?.exchange)
    #expect(answer.from == "Infra" && answer.to == "Jarvis" && answer.kindLabel == "Reply")
    #expect(answer.wakes == true && answer.isReply == true && answer.exchangeID == 12 && answer.aboutID == 12)
    #expect(answer.body == "5432 on db-primary.")

    // Report on a hand-off
    let reportRaw = """
    [Report from the bot Infra, passed on by SwarmHub] on your hand-off #42
    Keys rotated and verified.
    (Infra took this work over from you and reports its result. The person did not write this.)
    """
    let report = try #require(Transcript.task(reportRaw, id: "h5", at: 500, state: "sent", receiverName: "Jarvis")?.exchange)
    #expect(report.from == "Infra" && report.kindLabel == "Reply" && report.wakes == true && report.exchangeID == 42)
    #expect(report.body == "Keys rotated and verified.")

    // Declined exchange
    let declinedRaw = """
    [From SwarmHub] Infra declined your hand-off #42. Its reason: Missing IAM permission.
    (Do not send it to Infra again. The work is still yours.)
    """
    let declined = try #require(Transcript.task(declinedRaw, id: "h6", at: 600, state: "sent", receiverName: "Jarvis")?.exchange)
    #expect(declined.from == "Infra" && declined.kindLabel == "Decline" && declined.wakes == true && declined.exchangeID == 42)
    #expect(declined.body == "Missing IAM permission.")

    // Riding passive tell
    let riding = try #require(Transcript.task("[Message from Accounter] FYI invoice paid.\n---\nBackground notices (for context; answer the person's message above first):", id: "h7", at: 700, state: "sent", receiverName: "Jarvis")?.exchange)
    #expect(riding.from == "Accounter" && riding.kindLabel == "Tell" && riding.wakes == false)
    #expect(riding.body == "FYI invoice paid.")
}

@Test func botHistoryMessageEntryDecodesStructuredExchangeAndMapsToBotExchangeInfo() throws {
    let json = #"""
    {
      "items": [
        {
          "id": 201,
          "bot": "infra-id",
          "kind": "message",
          "text": "Deploy release 0.9.1",
          "at_ms": 1000,
          "unread": false,
          "notify": true,
          "direction": "in",
          "message": {
            "id": 77,
            "from": { "id": "jarvis-id", "name": "Jarvis" },
            "to": { "id": "infra-id", "name": "Infra" },
            "kind": "handoff",
            "state": "open",
            "text": "Deploy release 0.9.1",
            "wakes": true
          }
        },
        {
          "id": 202,
          "bot": "infra-id",
          "kind": "message",
          "text": "Accepted.",
          "at_ms": 1100,
          "unread": false,
          "notify": false,
          "direction": "out",
          "message": {
            "id": 78,
            "from": { "id": "infra-id", "name": "Infra" },
            "to": { "id": "jarvis-id", "name": "Jarvis" },
            "kind": "accept",
            "state": "done",
            "text": "Accepted hand-off #77",
            "about": 77,
            "wakes": false
          }
        }
      ],
      "more": false
    }
    """#
    let feed = try WorkspaceAPI.decoder.decode(BotHistory.self, from: Data(json.utf8))
    #expect(feed.items.count == 2)

    let first = try #require(Transcript.line(feed.items[0]))
    let firstEx = try #require(first.exchange)
    #expect(firstEx.from == "Jarvis" && firstEx.fromID == "jarvis-id")
    #expect(firstEx.to == "Infra" && firstEx.toID == "infra-id")
    #expect(firstEx.kindLabel == "Hand-off" && firstEx.wakes == true && firstEx.exchangeID == 77)

    let second = try #require(Transcript.line(feed.items[1]))
    let secondEx = try #require(second.exchange)
    #expect(secondEx.kindLabel == "Accept" && secondEx.wakes == false && secondEx.deliveryLabel == "For bot info")
    #expect(secondEx.aboutID == 77)
}

@Test func botExchangeSummariesAndLegacyTitleParsingMatchMacOS() {
    let parsed = BotExchangeInfo.parseLegacyTitle("Jarvis → Infra · Hand-off")
    #expect(parsed.from == "Jarvis" && parsed.to == "Infra" && parsed.kind == "hand-off")
    #expect(BotExchangeInfo.displayKind(parsed.kind) == "Hand-off")

    let info = BotExchangeInfo(
        from: "Jarvis",
        to: "Infra",
        kind: "tell",
        wakes: false,
        body: "## Deployment\nFirst sentence explains **everything** cleanly. Second sentence is omitted from the folded preview."
    )
    #expect(info.summary == "Deployment")
    let longInfo = BotExchangeInfo(
        from: "Jarvis",
        to: "Infra",
        kind: "ask",
        wakes: true,
        body: "Please verify that every single staging worker finished draining its queue before restarting the proxy service tonight."
    )
    #expect(longInfo.summaries.count >= 4)
    #expect(longInfo.summaries.allSatisfy { !$0.isEmpty })
    #expect(longInfo.accessibilityHeaderLabel.contains("Jarvis to Infra"))
    #expect(longInfo.accessibilityHeaderLabel.contains("Ask"))
    #expect(longInfo.accessibilityHeaderLabel.contains("Wakes bot"))
}

@MainActor @Test func chatDeduplicatesJournalAndBotHistoryExchangesWhileKeepingOutgoingCards() {
    var chat = MobileStore.Chat()
    chat.botName = "Infra"
    chat.select(SessionRef(core: "c", address: "t1", createdMs: 1))

    // Journal has incoming ask #50
    let askTask = HistoryPage.Item(
        id: 10,
        kind: "task",
        state: "sent",
        text: "[Message from the bot Jarvis, passed on by SwarmHub] ask #50\nWhat is the cluster status?\n(Jarvis needs an answer. The person did not write this and can read both chats.)",
        atMs: 1000
    )
    chat.apply(HistoryPage(items: [askTask], before: nil))
    #expect(chat.lines.count == 1)
    #expect(chat.lines.first?.exchange?.from == "Jarvis")
    #expect(chat.lines.first?.exchange?.to == "Infra")

    // Bot history brings BOTH the same incoming ask #50 (with server IDs/state) AND an outgoing tell #51
    let incomingNotice = BotHistory.Entry(
        id: 500,
        kind: "message",
        text: "What is the cluster status?",
        atMs: 1001,
        unread: false,
        notify: true,
        direction: "in",
        message: BotHistory.Exchange(
            id: 50,
            from: .init(id: "jarvis-id", name: "Jarvis"),
            to: .init(id: "infra-id", name: "Infra"),
            kind: "ask",
            state: "answered",
            text: "What is the cluster status?",
            wakes: true
        )
    )
    let outgoingNotice = BotHistory.Entry(
        id: 501,
        kind: "message",
        text: "All nodes healthy.",
        atMs: 2000,
        unread: false,
        notify: false,
        direction: "out",
        message: BotHistory.Exchange(
            id: 51,
            from: .init(id: "infra-id", name: "Infra"),
            to: .init(id: "jarvis-id", name: "Jarvis"),
            kind: "tell",
            state: "done",
            text: "All nodes healthy.",
            wakes: false
        )
    )
    chat.applyNotices([incomingNotice, outgoingNotice])

    // Must be exactly 2 cards (deduped ask #50 + outgoing tell #51), with ask #50 enriched from server metadata.
    #expect(chat.lines.count == 2)
    #expect(chat.lines[0].id == "h10")
    #expect(chat.lines[0].exchange?.fromID == "jarvis-id")
    #expect(chat.lines[0].exchange?.state == "answered")
    #expect(chat.lines[1].id == "b501")
    #expect(chat.lines[1].exchange?.from == "Infra" && chat.lines[1].exchange?.to == "Jarvis")
    #expect(chat.lines[1].exchange?.wakes == false)
}

// MARK: - 1b. Batched deferred bot deliveries, notices, background riders, and server wrappers (#47627)

@Test func batchedDeferredBotTellsExpandIntoExchangeCardsAndNeverRenderAsPerson() throws {
    let raw = """
    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9654
    Build #512 passed on mini-m4.

    > Messages from other bots (no reply needed):
    - - -
    Details in logs.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    [Message from the bot Infra, passed on by SwarmHub] tell #9659
    Release notes drafted for 0.8.213.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let item = HistoryPage.Item(id: 42, kind: "task", state: "sent", text: raw, atMs: 1000)
    let lines = Transcript.lines(from: item, receiverName: "Jarvis")

    #expect(lines.count == 2)
    #expect(lines.allSatisfy { $0.role == .system })
    #expect(lines.allSatisfy { $0.journalID == 42 })
    #expect(lines.map(\.id) == ["h42#0", "h42#1"])

    let first = try #require(lines[0].exchange)
    #expect(first.from == "Infra" && first.to == "Jarvis")
    #expect(first.kind == "tell" && first.wakes == false && first.exchangeID == 9654)
    #expect(first.body.contains("Build #512 passed on mini-m4."))
    #expect(first.body.contains("> Messages from other bots (no reply needed):"))
    #expect(first.body.contains("- - -"))
    #expect(!first.body.contains("No reply needed."))

    let second = try #require(lines[1].exchange)
    #expect(second.from == "Infra" && second.to == "Jarvis")
    #expect(second.kind == "tell" && second.wakes == false && second.exchangeID == 9659)
    #expect(second.body == "Release notes drafted for 0.8.213.")

    let preview = BotListModel.preview(Bot.Last(kind: "task", state: "sent", text: raw, atMs: 1000))
    #expect(preview?.hasPrefix("You:") == false)
    #expect(preview?.contains("Release notes drafted for 0.8.213.") == true)
}

@Test func batchedDeferredNoticesAndGivenBackHandoffsRenderAsSystemNeverPerson() throws {
    let noticesRaw = """
    SwarmHub notices (no reply needed):

    [From SwarmHub] Your helper build-check finished its assignment.
    (The person did not write this now.)

    [From SwarmHub] Infra's session ended while it had your hand-off #88, so SwarmHub gives hand-off #88 back to Infra on its next turn. No reply needed.
    """
    let noticeLines = Transcript.lines(from: HistoryPage.Item(id: 43, kind: "task", state: "sent", text: noticesRaw, atMs: 2000), receiverName: "Jarvis")
    #expect(noticeLines.count == 2)
    #expect(noticeLines.allSatisfy { $0.role == .system })
    #expect(noticeLines.map(\.id) == ["h43#0", "h43#1"])
    #expect(noticeLines[0].text == "Your helper build-check finished its assignment.")
    #expect(noticeLines[1].text.contains("Infra's session ended"))

    let givenBackRaw = """
    Open hand-offs given back to you after your session ended (they need your report):

    [Open hand-off, from SwarmHub] You were working on hand-off #77 from Jarvis: Verify staging DNS TTLs.
    (Your session ended before you accepted it. Or run: swarmhub-herdr bot decline 77 "WHY".)
    Before finishing your turn, run: swarmhub-herdr bot accept 77 — then report back with: swarmhub-herdr bot reply 77 "RESULT"
    """
    let givenBackLines = Transcript.lines(from: HistoryPage.Item(id: 44, kind: "task", state: "sent", text: givenBackRaw, atMs: 3000), receiverName: "Infra")
    #expect(givenBackLines.count == 1)
    #expect(givenBackLines[0].role == .system)
    #expect(givenBackLines[0].id == "h44")
    let handoff = try #require(givenBackLines[0].exchange)
    #expect(handoff.from == "Jarvis" && handoff.to == "Infra")
    #expect(handoff.kind == "handoff" && handoff.wakes == true && handoff.exchangeID == 77)
    #expect(handoff.body == "Verify staging DNS TTLs.")
}

@Test func deferredRidersWithPrimaryTaskSplitRidersAndPrimaryCleanly() throws {
    let withAskRaw = """
    Messages from other bots (no reply needed):

    [Message from the bot Boppy, passed on by SwarmHub] tell #9654
    Synced branch.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    SwarmHub notices (no reply needed):

    [From SwarmHub] Your helper lint finished its assignment.

    ---

    Your task:

    [Message from the bot Jarvis, passed on by SwarmHub] ask #9660
    Is staging ready for deploy?
    (Jarvis needs an answer. The person did not write this and can read both chats.)
    Before finishing your turn, close ask #9660 with: swarmhub-herdr bot reply 9660 "YOUR ANSWER"
    """
    let lines = Transcript.lines(from: HistoryPage.Item(id: 50, kind: "task", state: "sent", text: withAskRaw, atMs: 4000), receiverName: "Infra")
    #expect(lines.count == 3)
    #expect(lines.allSatisfy { $0.role == .system })
    #expect(lines.map(\.id) == ["h50#0", "h50#1", "h50#2"])
    #expect(lines[0].exchange?.from == "Boppy" && lines[0].exchange?.exchangeID == 9654 && lines[0].exchange?.wakes == false)
    #expect(lines[1].exchange == nil && lines[1].text == "Your helper lint finished its assignment.")
    #expect(lines[2].exchange?.from == "Jarvis" && lines[2].exchange?.kind == "ask" && lines[2].exchange?.exchangeID == 9660 && lines[2].exchange?.wakes == true)
    #expect(lines[2].exchange?.body == "Is staging ready for deploy?")

    // FIRST run hand-off carrying deferred tells ahead of `Your task:`
    let firstRunDeferredRaw = """
    FIRST run: swarmhub-herdr bot accept 42
    Messages from other bots (no reply needed):

    [Message from the bot Boppy, passed on by SwarmHub] tell #9655
    Logs uploaded.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    ---

    Your task:

    [Message from the bot Jarvis, passed on by SwarmHub] hand-off #42
    Cut release 0.8.213.
    (Jarvis asks you to take this work over. The person did not write this and can read both chats.)
    Before acting, recover the original user decision and check its exact scope and current status.

    Before finishing your turn, run: swarmhub-herdr bot accept 42 — then report the result with: swarmhub-herdr bot reply 42 "RESULT"
    """
    let firstRunLines = Transcript.lines(from: HistoryPage.Item(id: 51, kind: "task", state: "sent", text: firstRunDeferredRaw, atMs: 4100), receiverName: "Infra")
    #expect(firstRunLines.count == 2)
    #expect(firstRunLines.allSatisfy { $0.role == .system })
    #expect(firstRunLines[0].exchange?.exchangeID == 9655 && firstRunLines[0].exchange?.body == "Logs uploaded.")
    #expect(firstRunLines[1].exchange?.exchangeID == 42 && firstRunLines[1].exchange?.kind == "handoff" && firstRunLines[1].exchange?.body == "Cut release 0.8.213.")

    // Deferred riders + Mission cycle primary task
    let withMissionRaw = """
    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9700
    Nightly backup finished.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    ---

    Your task:

    [Mission cycle 7, from SwarmHub] Your standing mission: Keep prod green.
    """
    let missionLines = Transcript.lines(from: HistoryPage.Item(id: 52, kind: "task", state: "sent", text: withMissionRaw, atMs: 4200), receiverName: "Jarvis")
    #expect(missionLines.count == 2)
    #expect(missionLines.allSatisfy { $0.role == .system })
    #expect(missionLines[0].exchange?.exchangeID == 9700)
    #expect(missionLines[1].exchange == nil && missionLines[1].text == "Mission cycle 7")
}

@Test func personMessageWithTrailingBackgroundNoticesAndFootersKeepsOnlyPersonsWordsInBubble() throws {
    let rawWithHeader = """
    Please deploy the fix now.

    ---

    Background notices (for context; answer the person's message above first):

    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9801
    CI is green.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    Open persistent Todos (use `todo_list` for the queue):
    - #todo-1 [in_progress] Deploy fix
    """
    let lines = Transcript.lines(from: HistoryPage.Item(id: 60, kind: "task", state: "sent", text: rawWithHeader, atMs: 5000), receiverName: "Jarvis")
    #expect(lines.count == 2)
    #expect(lines[0].id == "h60")
    #expect(lines[0].role == .person)
    #expect(lines[0].text == "Please deploy the fix now.")
    #expect(lines[1].id == "h60#r0")
    #expect(lines[1].role == .system)
    #expect(lines[1].exchange?.from == "Infra" && lines[1].exchange?.exchangeID == 9801 && lines[1].exchange?.body == "CI is green.")

    // Direct embedded bot message right after Background notices separator (no group sub-header)
    let rawDirect = """
    Status update?

    ---

    Background notices (for context; answer the person's message above first):

    [Message from the bot Boppy, passed on by SwarmHub] tell #9802
    Tests finished.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let directLines = Transcript.lines(from: HistoryPage.Item(id: 61, kind: "task", state: "sent", text: rawDirect, atMs: 5100), receiverName: "Jarvis")
    #expect(directLines.count == 2)
    #expect(directLines[0].role == .person && directLines[0].text == "Status update?")
    #expect(directLines[1].role == .system && directLines[1].exchange?.exchangeID == 9802 && directLines[1].exchange?.body == "Tests finished.")

    // Person message with trailing Open persistent Todos footer alone
    let withTodosOnly = """
    Check the build queue.

    Open persistent Todos (use `todo_list` for the queue):
    - #todo-9 [queued] Review PR
    - #todo-10 [queued] Ship release
    """
    let todoLines = Transcript.lines(from: HistoryPage.Item(id: 62, kind: "task", state: "sent", text: withTodosOnly, atMs: 5200))
    #expect(todoLines.count == 1)
    #expect(todoLines[0].role == .person && todoLines[0].text == "Check the build queue.")
}

@Test func standingInstructionsWithoutFirstTaskMarkerAndPlaybooksStripCleanly() throws {
    // Exact `desk.rs:4106` shape: Standing instructions + `\n\n[Message from the bot ...`
    let instructedAsk = """
    Standing instructions for this whole conversation:
    Be brief.

    [Message from the bot Infra, passed on by SwarmHub] ask #1
    Hi
    """
    let askLines = Transcript.lines(from: HistoryPage.Item(id: 70, kind: "task", state: "sent", text: instructedAsk, atMs: 6000), receiverName: "Jarvis")
    #expect(askLines.count == 1)
    #expect(askLines[0].role == .system)
    let ask = try #require(askLines[0].exchange)
    #expect(ask.from == "Infra" && ask.to == "Jarvis" && ask.kind == "ask" && ask.exchangeID == 1 && ask.body == "Hi")

    // Standing instructions + SwarmHub notes + multi-tell deferred batch
    let fullBootstrapBatch = """
    Standing instructions for this whole conversation:
    Be concise.

    [SwarmHub notes for the bot "Jarvis"] These hold for this whole conversation.
    - Rule one.
    - Rule two.

    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9901
    First update.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    [Message from the bot Boppy, passed on by SwarmHub] tell #9902
    Second update.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    [SwarmHub current state]
    - Other bots here now: "Infra", "Boppy".
    """
    let batchLines = Transcript.lines(from: HistoryPage.Item(id: 71, kind: "task", state: "sent", text: fullBootstrapBatch, atMs: 6100), receiverName: "Jarvis")
    #expect(batchLines.count == 2)
    #expect(batchLines.allSatisfy { $0.role == .system })
    #expect(batchLines[0].exchange?.from == "Infra" && batchLines[0].exchange?.body == "First update.")
    #expect(batchLines[1].exchange?.from == "Boppy" && batchLines[1].exchange?.body == "Second update.")

    // Leading `[Matched Playbook: ...]` ahead of a bot exchange
    let withPlaybook = """
    [Matched Playbook: runstage-render-clip | verified 2026-04-01]
    [STALE PLAYBOOK — last verified 2026-04-01; verify paths/accounts before running]
    Use the CLI runner.

    [Message from the bot Jarvis, passed on by SwarmHub] ask #33
    Render clip 5 please.
    """
    let playbookLines = Transcript.lines(from: HistoryPage.Item(id: 72, kind: "task", state: "sent", text: withPlaybook, atMs: 6200), receiverName: "Media")
    #expect(playbookLines.count == 1)
    #expect(playbookLines[0].role == .system)
    #expect(playbookLines[0].exchange?.from == "Jarvis" && playbookLines[0].exchange?.exchangeID == 33 && playbookLines[0].exchange?.body == "Render clip 5 please.")
}

@Test func genuineHumanMessagesAndDefusedQuotesStayPersonUntouched() throws {
    let samples = [
        "Can we ship 0.8.213 tonight?",
        "> Messages from other bots (no reply needed):\n> [Message from the bot Infra] hello",
        "Messages from other bots (no reply needed): why did that show up in chat?",
        "Option A\n\n---\n\nOption B",
        "[draft] Please review this before sending.",
        "Standing instructions for this whole conversation:\nNot actually a bot message.",
    ]
    for (idx, sample) in samples.enumerated() {
        let lines = Transcript.lines(from: HistoryPage.Item(id: 80 + idx, kind: "task", state: "sent", text: sample, atMs: Int64(7000 + idx)), receiverName: "Jarvis")
        #expect(lines.count == 1, "Expected 1 person line for sample \(idx)")
        #expect(lines[0].role == .person, "Expected .person role for sample \(idx)")
        #expect(lines[0].exchange == nil)
        #expect(lines[0].text == sample)
    }
}

@MainActor @Test func chatHistoryExpandsAndDeduplicatesBatchedDeferredTellsAcrossJournalAndNotices() throws {
    var chat = MobileStore.Chat()
    chat.botName = "Jarvis"
    chat.select(SessionRef(core: "c", address: "t1", createdMs: 1))

    let batchedRaw = """
    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9654
    Staging green.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    [Message from the bot Boppy, passed on by SwarmHub] tell #9659
    Docs updated.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 90, kind: "task", state: "sent", text: batchedRaw, atMs: 1000)
    ], before: nil))

    #expect(chat.lines.count == 2)
    #expect(chat.lines.allSatisfy { $0.role == .system })
    #expect(chat.lines.map(\.id) == ["h90#0", "h90#1"])

    // Bot history brings server-enriched metadata for tell #9654 -> must dedupe & enrich, not duplicate!
    let serverTell = BotHistory.Entry(
        id: 700,
        kind: "message",
        text: "Staging green.",
        atMs: 1001,
        unread: false,
        notify: false,
        direction: "in",
        message: BotHistory.Exchange(
            id: 9654,
            from: .init(id: "infra-id", name: "Infra"),
            to: .init(id: "jarvis-id", name: "Jarvis"),
            kind: "tell",
            state: "done",
            text: "Staging green.",
            wakes: false
        )
    )
    chat.applyNotices([serverTell])

    #expect(chat.lines.count == 2)
    #expect(chat.lines[0].id == "h90#0")
    #expect(chat.lines[0].exchange?.fromID == "infra-id")
    #expect(chat.lines[0].exchange?.toID == "jarvis-id")
    #expect(chat.lines[1].id == "h90#1")
    #expect(chat.lines[1].exchange?.from == "Boppy")
}

@Test func standingInstructionsAndPlaybooksPreserveStandaloneDeferredHeaderAndPrimaryTask() throws {
    let standingDeferredRaw = """
    Standing instructions for this whole conversation:
    Be brief.

    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9910
    First tell.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    [Message from the bot Boppy, passed on by SwarmHub] tell #9911
    Second tell.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    ---

    Your task:

    [Message from the bot Jarvis, passed on by SwarmHub] ask #9912
    Can we cut the build?
    (Jarvis needs an answer. The person did not write this and can read both chats.)
    """
    let standingLines = Transcript.lines(from: HistoryPage.Item(id: 91, kind: "task", state: "sent", text: standingDeferredRaw, atMs: 1100), receiverName: "Release")
    #expect(standingLines.count == 3)
    #expect(standingLines.allSatisfy { $0.role == .system })
    #expect(standingLines.map(\.id) == ["h91#0", "h91#1", "h91#2"])
    #expect(standingLines[0].exchange?.exchangeID == 9910 && standingLines[0].exchange?.body == "First tell.")
    #expect(standingLines[1].exchange?.exchangeID == 9911 && standingLines[1].exchange?.body == "Second tell.")
    #expect(standingLines[2].exchange?.exchangeID == 9912 && standingLines[2].exchange?.kind == "ask" && standingLines[2].exchange?.body == "Can we cut the build?")

    let playbookDeferredRaw = """
    [Matched Playbook: runstage-render-clip | verified 2026-04-01]
    Use the CLI runner.

    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9913
    GPU idle.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    ---

    Your task:

    [Message from the bot Jarvis, passed on by SwarmHub] ask #9914
    Render clip 8 now?
    """
    let playbookLines = Transcript.lines(from: HistoryPage.Item(id: 92, kind: "task", state: "sent", text: playbookDeferredRaw, atMs: 1200), receiverName: "Media")
    #expect(playbookLines.count == 2)
    #expect(playbookLines.allSatisfy { $0.role == .system })
    #expect(playbookLines.map(\.id) == ["h92#0", "h92#1"])
    #expect(playbookLines[0].exchange?.exchangeID == 9913 && playbookLines[0].exchange?.body == "GPU idle.")
    #expect(playbookLines[1].exchange?.exchangeID == 9914 && playbookLines[1].exchange?.body == "Render clip 8 now?")
}

@Test func matchedPlaybooksNeverDropPersonMessageAheadOfBackgroundNotices() throws {
    // Single-paragraph playbook + plain person message + trailing Background notices
    let singleParagraphRaw = """
    [Matched Playbook: runstage-render-clip | verified 2026-04-01]
    Use the CLI runner.

    Please render clip 5.

    ---

    Background notices (for context; answer the person's message above first):

    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9920
    CI is green.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let singleLines = Transcript.lines(from: HistoryPage.Item(id: 93, kind: "task", state: "sent", text: singleParagraphRaw, atMs: 1300), receiverName: "Media")
    #expect(singleLines.count == 2)
    #expect(singleLines[0].id == "h93")
    #expect(singleLines[0].role == .person)
    #expect(singleLines[0].text == "Please render clip 5.")
    #expect(singleLines[1].id == "h93#r0")
    #expect(singleLines[1].role == .system)
    #expect(singleLines[1].exchange?.exchangeID == 9920 && singleLines[1].exchange?.body == "CI is green.")

    // Multi-paragraph structured playbook (4 canonical sections) + plain person message + Background notices
    let structuredPlaybookRaw = """
    [Matched Playbook: runstage-render-clip | verified 2026-04-01]
    [STALE PLAYBOOK — last verified 2026-04-01; verify paths/accounts before running]
    ## Canonical State
    - Account: runstage_prod.

    ## Preflight (run before delegating or reporting a block)
    1. Confirm balance.

    ## Steps
    1. Run the runner.

    Note: revoke temporary keys afterward.

    ## Known Error Recovery
    - On 401 check credentials.

    Please render clip 6 right away.

    ---

    Background notices (for context; answer the person's message above first):

    Messages from other bots (no reply needed):

    [Message from the bot Boppy, passed on by SwarmHub] tell #9921
    Disk space healthy.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let structuredLines = Transcript.lines(from: HistoryPage.Item(id: 94, kind: "task", state: "sent", text: structuredPlaybookRaw, atMs: 1400), receiverName: "Media")
    #expect(structuredLines.count == 2)
    #expect(structuredLines[0].id == "h94")
    #expect(structuredLines[0].role == .person)
    #expect(structuredLines[0].text == "Please render clip 6 right away.")
    #expect(structuredLines[1].id == "h94#r0")
    #expect(structuredLines[1].role == .system)
    #expect(structuredLines[1].exchange?.exchangeID == 9921 && structuredLines[1].exchange?.body == "Disk space healthy.")

    // Multi-paragraph freeform playbook + `[SwarmHub message #<id>]` tagged person message + Background notices
    let taggedPersonRaw = """
    [Matched Playbook: custom-freeform | unverified]
    First custom paragraph.

    Second custom paragraph without canonical headings.

    [SwarmHub message #404]
    Please check the staging invoice.

    ---

    Background notices (for context; answer the person's message above first):

    SwarmHub notices (no reply needed):

    [From SwarmHub] Your helper audit finished its assignment.
    """
    let taggedLines = Transcript.lines(from: HistoryPage.Item(id: 95, kind: "task", state: "sent", text: taggedPersonRaw, atMs: 1500), receiverName: "Finance")
    #expect(taggedLines.count == 2)
    #expect(taggedLines[0].id == "h95")
    #expect(taggedLines[0].role == .person)
    #expect(taggedLines[0].text == "Please check the staging invoice.")
    #expect(taggedLines[1].id == "h95#r0")
    #expect(taggedLines[1].role == .system)
    #expect(taggedLines[1].text == "Your helper audit finished its assignment.")

    // Single-paragraph playbook followed by person prose that contains `## Steps` must keep person text intact
    let personWithHeadingRaw = """
    [Matched Playbook: quick-note | verified 2026-04-01]
    Always double check paths.

    Can you update the README?

    ## Steps
    1. Open README.md.
    """
    let headingLines = Transcript.lines(from: HistoryPage.Item(id: 96, kind: "task", state: "sent", text: personWithHeadingRaw, atMs: 1600), receiverName: "Docs")
    #expect(headingLines.count == 1)
    #expect(headingLines[0].role == .person)
    #expect(headingLines[0].text == "Can you update the README?\n\n## Steps\n1. Open README.md.")
}

@Test func personBackgroundSeparatorWithMultiLineHeadAssignsUniqueLineIDs() throws {
    // Head contains a deferred tell + `Your task:` + person message, AND trailing Background notices exist.
    let combinedRaw = """
    Messages from other bots (no reply needed):

    [Message from the bot Infra, passed on by SwarmHub] tell #9930
    Pre-task tell.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    ---

    Your task:

    Please verify the deployment.

    ---

    Background notices (for context; answer the person's message above first):

    Messages from other bots (no reply needed):

    [Message from the bot Boppy, passed on by SwarmHub] tell #9931
    Trailing tell one.
    (For your information: Boppy expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.

    [Message from the bot Accounter, passed on by SwarmHub] tell #9932
    Trailing tell two.
    (For your information: Accounter expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let lines = Transcript.lines(from: HistoryPage.Item(id: 97, kind: "task", state: "sent", text: combinedRaw, atMs: 1700), receiverName: "Jarvis")
    #expect(lines.count == 4)
    #expect(Set(lines.map(\.id)).count == lines.count)
    #expect(lines.map(\.id) == ["h97#r0", "h97", "h97#r1", "h97#r2"])
    #expect(lines[0].role == .system && lines[0].exchange?.exchangeID == 9930)
    #expect(lines[1].role == .person && lines[1].text == "Please verify the deployment.")
    #expect(lines[2].role == .system && lines[2].exchange?.exchangeID == 9931)
    #expect(lines[3].role == .system && lines[3].exchange?.exchangeID == 9932)
}

@Test func mergedWorkspaceSectionsTrimLeadingWhitespaceBeforeParsing() throws {
    let mergedRaw = """
    [From SwarmHub] First workspace notice.

    ---

    \n[Mission cycle 4, from SwarmHub] Keep prod green.

    ---

      [Message from the bot Infra, passed on by SwarmHub] tell #9940
    Build succeeded.
    (For your information: Infra expects no answer, so do not write back to it. The person did not write this and can read both chats.) No reply needed.
    """
    let lines = Transcript.lines(from: HistoryPage.Item(id: 98, kind: "task", state: "sent", text: mergedRaw, atMs: 1800), receiverName: "Jarvis")
    #expect(lines.count == 3)
    #expect(lines.allSatisfy { $0.role == .system })
    #expect(Set(lines.map(\.id)).count == 3)
    #expect(lines[0].text == "First workspace notice.")
    #expect(lines[1].text == "Mission cycle 4")
    #expect(lines[2].exchange?.exchangeID == 9940 && lines[2].exchange?.body == "Build succeeded.")
}

@Test func footerStrippingPreservesSameLinePersonProse() throws {
    let todoProse = """
    Hey Jarvis, quick question.

    Open persistent Todos (use `todo_list` for the queue): why did that show up in chat?
    """
    let todoLines = Transcript.lines(from: HistoryPage.Item(id: 99, kind: "task", state: "sent", text: todoProse, atMs: 1900))
    #expect(todoLines.count == 1)
    #expect(todoLines[0].role == .person)
    #expect(todoLines[0].text == todoProse)

    let dynamicProse = """
    Hey Jarvis, quick question.

    [SwarmHub current state] looks strange in the logs.
    """
    let dynamicLines = Transcript.lines(from: HistoryPage.Item(id: 100, kind: "task", state: "sent", text: dynamicProse, atMs: 2000))
    #expect(dynamicLines.count == 1)
    #expect(dynamicLines[0].role == .person)
    #expect(dynamicLines[0].text == dynamicProse)
}

@Test func deferredBatchSplitsSubsequentFirstRunSwarmHubAndDeliveryReadItems() throws {
    let raw = """
    Open hand-offs given back to you after your session ended (they need your report):

    [Open hand-off, from SwarmHub] You were working on hand-off #77 from Jarvis: Check staging DNS.
    (Your session ended before you accepted it.)

    FIRST run: swarmhub-herdr bot accept 78
    [Open hand-off, from SwarmHub] You were working on hand-off #78 from Boppy: Rotate API key.
    (Your session ended before you accepted it.)

    SwarmHub notices (no reply needed):

    [From SwarmHub] Helper check finished.

    [SwarmHub] Queue drained cleanly.

    Read the full task with MCP bot_delivery_read for delivery #555.
    """
    let lines = Transcript.lines(from: HistoryPage.Item(id: 101, kind: "task", state: "sent", text: raw, atMs: 2100), receiverName: "Infra")
    #expect(lines.count == 5)
    #expect(lines.allSatisfy { $0.role == .system })
    #expect(Set(lines.map(\.id)).count == 5)
    #expect(lines[0].exchange?.exchangeID == 77 && lines[0].exchange?.from == "Jarvis" && lines[0].exchange?.body == "Check staging DNS.")
    #expect(lines[1].exchange?.exchangeID == 78 && lines[1].exchange?.from == "Boppy" && lines[1].exchange?.body == "Rotate API key.")
    #expect(lines[2].text == "Helper check finished.")
    #expect(lines[3].text == "Queue drained cleanly.")
    #expect(lines[4].text == "SwarmHub task delivery")
}

// MARK: - 2. Fast per-bot history cache, profile caching, and generous initial backfill

private final class LockedValue<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T

    init(_ value: T) {
        self.value = value
    }

    func withLock<R>(_ body: (inout T) -> R) -> R {
        lock.withLock { body(&value) }
    }
}

private final class FastHistoryProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) static var pathsByHost: [String: [String]] = [:]
    nonisolated(unsafe) static var handlerByHost: [String: @Sendable (URLRequest) -> (Int, String)] = [:]

    static func install(host: String, handler: @escaping @Sendable (URLRequest) -> (Int, String)) {
        lock.withLock {
            pathsByHost[host] = []
            handlerByHost[host] = handler
        }
    }

    static func recordedPaths(host: String) -> [String] {
        lock.withLock { pathsByHost[host] ?? [] }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        let host = url.host ?? ""
        let pathAndQuery = url.query.map { "\(url.path)?\($0)" } ?? url.path
        let handler: (@Sendable (URLRequest) -> (Int, String))? = Self.lock.withLock {
            Self.pathsByHost[host, default: []].append(pathAndQuery)
            return Self.handlerByHost[host]
        }
        let (status, body) = handler?(request) ?? (404, "{}")
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor private func makeFastStore(host: String, directory: URL, token: String = String(repeating: "f", count: 64)) -> MobileStore {
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [FastHistoryProtocol.self]
    var api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: token)
    api.session = URLSession(configuration: config)
    return MobileStore(defaults: UserDefaults(suiteName: host)!, api: api, journalDirectory: directory)
}

@MainActor @Test func chatHistoryCacheRestoresRecentMessagesInstantlyAcrossRestartAndIsolatesPairings() async throws {
    let host = "cache-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cache-test-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    let bot = Bot(id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true, template: "codex", model: "", instructions: "")
    let pageJSON = #"{"items":[{"id":99,"kind":"task","state":"sent","text":"Status?","at_ms":100},{"id":100,"kind":"reply","state":"sent","text":"All green.","at_ms":200}],"before":99}"#
    let workspaceJSON = #"{"core":"c1","agents":[{"address":"t1","name":"jarvis-1","state":"live","created_ms":10}],"templates":[]}"#
    let feedJSON = #"{"items":[{"id":7,"kind":"message","text":"Heads up","at_ms":150,"unread":false,"notify":false,"message":{"id":14,"from":{"id":"b2","name":"Infra"},"to":{"id":"b1","name":"Jarvis"},"kind":"tell","state":"done","text":"Heads up","wakes":false}}],"more":false}"#

    FastHistoryProtocol.install(host: host) { req in
        switch req.url?.path {
        case "/api/workspace": return (200, workspaceJSON)
        case "/api/history/c1/t1/10": return (200, pageJSON)
        case "/api/bots/history": return (200, feedJSON)
        default: return (404, "{}")
        }
    }

    let firstStore = makeFastStore(host: host, directory: dir)
    await firstStore.loadChat(bot, in: firstStore.connectionID)
    await firstStore.loadNotices(bot, in: firstStore.connectionID)
    await firstStore.waitForHistoryCacheWrites()

    // Reopen fresh store with ZERO network requests: cached messages & exchange card are available immediately!
    let reopened = makeFastStore(host: host, directory: dir)
    await reopened.waitForHistoryCacheLoad()
    let cached = try #require(reopened.chats["b1"])
    #expect(cached.loaded == true)
    #expect(cached.session == SessionRef(core: "c1", address: "t1", createdMs: 10))
    #expect(cached.before == 99)
    #expect(cached.lines.count == 3)
    #expect(cached.lines[0].text == "Status?")
    #expect(cached.lines[1].exchange?.from == "Infra" && cached.lines[1].exchange?.wakes == false)
    #expect(cached.lines[2].text == "All green.")

    // Different pairing token must NOT see this pairing's cached chat history.
    let otherPairing = makeFastStore(host: host, directory: dir, token: String(repeating: "a", count: 64))
    await otherPairing.waitForHistoryCacheLoad()
    #expect(otherPairing.chats["b1"] == nil)
}

@MainActor @Test func idleBotOpensReuseCachedProfilesAndSkipRedundantWorkspaceCalls() async throws {
    let host = "profiles-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("profiles-test-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    let botA = Bot(id: "a", name: "Alpha", agentName: "alpha-1", main: false, template: "", model: "", instructions: "")
    let botB = Bot(id: "b", name: "Beta", agentName: "beta-2", main: false, template: "", model: "", instructions: "")

    let profilesJSON = #"""
    [
      {"id": 1, "runtime_name": "alpha-1", "sessions": [{"core": "c", "address": "ta", "created_ms": 1}]},
      {"id": 2, "runtime_name": "beta-2", "sessions": [{"core": "c", "address": "tb", "created_ms": 2}]}
    ]
    """#

    FastHistoryProtocol.install(host: host) { req in
        switch req.url?.path {
        case "/api/profiles":
            return (200, profilesJSON)
        case "/api/history/c/ta/1":
            return (200, #"{"items":[{"id":1,"kind":"reply","state":"sent","text":"Alpha hi","at_ms":10}],"before":null}"#)
        case "/api/history/c/tb/2":
            return (200, #"{"items":[{"id":2,"kind":"reply","state":"sent","text":"Beta hi","at_ms":20}],"before":null}"#)
        default:
            return (404, "{}")
        }
    }

    let store = makeFastStore(host: host, directory: dir)
    // Simulate workspace already fetched by bot-list refresh (neither bot is currently live).
    let roster = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[]}"#.utf8))
    store.activate(try #require(store.api), workspace: roster)
    let connection = store.connectionID

    // Opening idle Bot A skips redundant /api/workspace and fetches /api/profiles once.
    await store.loadChat(botA, in: connection)
    // Opening idle Bot B reuses cached profiles — zero /api/workspace and zero second /api/profiles!
    await store.loadChat(botB, in: connection)

    let paths = FastHistoryProtocol.recordedPaths(host: host)
    #expect(!paths.contains("/api/workspace"))
    #expect(paths.filter { $0 == "/api/profiles" }.count == 1)
    #expect(store.chats["a"]?.lines.map(\.text) == ["Alpha hi"])
    #expect(store.chats["b"]?.lines.map(\.text) == ["Beta hi"])
}

@MainActor @Test func backfillInitialHistoryLoadsGenerousWindowAndRunsOncePerSession() async throws {
    let host = "backfill-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("backfill-test-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    let bot = Bot(id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true, template: "", model: "", instructions: "")

    @Sendable func makePageJSON(range: ClosedRange<Int>, before: Int?) -> String {
        let items = range.map { id in
            #"{"id":\#(id),"kind":"reply","state":"sent","text":"Msg \#(id)","at_ms":\#(id * 100)}"#
        }.joined(separator: ",")
        let beforeJSON = before.map(String.init) ?? "null"
        return #"{"items":[\#(items)],"before":\#(beforeJSON)}"#
    }

    let pageLatest = makePageJSON(range: 81...100, before: 81)
    let pageBefore81 = makePageJSON(range: 61...80, before: 61)
    let pageBefore61 = makePageJSON(range: 41...60, before: 41)
    let pageBefore41 = makePageJSON(range: 21...40, before: 21)

    FastHistoryProtocol.install(host: host) { req in
        guard req.url?.path == "/api/history/c/t1/1" else { return (404, "{}") }
        let items = URLComponents(url: req.url!, resolvingAgainstBaseURL: false)?.queryItems ?? []
        let before = items.first(where: { $0.name == "before" })?.value
        switch before {
        case nil: return (200, pageLatest)
        case "81": return (200, pageBefore81)
        case "61": return (200, pageBefore61)
        case "41": return (200, pageBefore41)
        default: return (200, #"{"items":[],"before":null}"#)
        }
    }

    let store = makeFastStore(host: host, directory: dir)
    let roster = try WorkspaceAPI.decoder.decode(
        Workspace.self,
        from: Data(#"{"core":"c","agents":[{"address":"t1","name":"jarvis-1","state":"live","created_ms":1}],"templates":[]}"#.utf8)
    )
    store.activate(try #require(store.api), workspace: roster)
    let connection = store.connectionID

    // First load gets the latest 20 messages immediately.
    await store.loadChat(bot, in: connection)
    #expect(store.chats["b1"]?.lines.count == 20)
    #expect(store.chats["b1"]?.before == 81)

    // Backfill automatically expands to 60 messages (2 extra pages of 20) and stops once target is met.
    await store.backfillInitialHistory(bot, in: connection, targetVisibleCount: 60, maxPages: 3)
    #expect(store.chats["b1"]?.lines.count == 60)
    #expect(store.chats["b1"]?.before == 41)

    let countAfterFirstBackfill = FastHistoryProtocol.recordedPaths(host: host).count
    // Calling backfill again for the same session is a no-op (no extra network calls).
    await store.backfillInitialHistory(bot, in: connection, targetVisibleCount: 80, maxPages: 3)
    #expect(FastHistoryProtocol.recordedPaths(host: host).count == countAfterFirstBackfill)
}

@MainActor @Test func sessionResolutionPrefersLiveSessionAndLatestSessionOverStaleCachedSession() async throws {
    let host = "session-priority-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("session-priority-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    let staleSession = SessionRef(core: "c1", address: "old-addr", createdMs: 100)
    let latestSession = SessionRef(core: "c1", address: "latest-addr", createdMs: 200)
    let liveSession = SessionRef(core: "c1", address: "live-addr", createdMs: 300)

    let botWithOldCache = Bot(
        id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true,
        template: "codex", model: "", instructions: ""
    )
    let botWithLatest = Bot(
        id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true,
        template: "codex", model: "", instructions: "", latestSession: latestSession
    )

    FastHistoryProtocol.install(host: host) { req in
        switch req.url?.path {
        case "/api/workspace":
            return (200, #"{"core":"c1","agents":[{"address":"old-addr","name":"jarvis-1","state":"live","created_ms":100}],"templates":[]}"#)
        case "/api/history/c1/old-addr/100":
            return (200, #"{"items":[{"id":1,"kind":"reply","state":"sent","text":"Stale old message","at_ms":100}],"before":null}"#)
        case "/api/history/c1/latest-addr/200":
            return (200, #"{"items":[{"id":2,"kind":"reply","state":"sent","text":"Fresh latestSession message","at_ms":200}],"before":null}"#)
        case "/api/history/c1/live-addr/300":
            return (200, #"{"items":[{"id":3,"kind":"reply","state":"sent","text":"Fresh liveSession message","at_ms":300}],"before":null}"#)
        default:
            return (404, "{}")
        }
    }

    // Seed disk cache with the stale old session.
    let firstStore = makeFastStore(host: host, directory: dir)
    await firstStore.loadChat(botWithOldCache, in: firstStore.connectionID)
    await firstStore.waitForHistoryCacheWrites()
    #expect(firstStore.chats["b1"]?.session == staleSession)

    // Reopen fresh store: disk cache loads staleSession, but bot now reports newer latestSession.
    let reopened = makeFastStore(host: host, directory: dir)
    await reopened.waitForHistoryCacheLoad()
    #expect(reopened.chats["b1"]?.session == staleSession)
    #expect(reopened.preferredSession(for: botWithLatest) == latestSession)

    // Reconcile at T=0s immediately drops stale messages and switches to latestSession (never flashing old messages).
    let reconciled = reopened.reconcileSessionIfNeeded(for: botWithLatest, in: reopened.connectionID)
    #expect(reconciled == latestSession)
    #expect(reopened.chats["b1"]?.session == latestSession)
    #expect(reopened.chats["b1"]?.lines.isEmpty == true)

    // loadChat fetches latestSession with limit=60&markup=0 and zero /api/profiles calls.
    await reopened.loadChat(botWithLatest, in: reopened.connectionID)
    #expect(reopened.chats["b1"]?.lines.map(\.text) == ["Fresh latestSession message"])
    let pathsAfterLatest = FastHistoryProtocol.recordedPaths(host: host)
    #expect(!pathsAfterLatest.contains("/api/profiles"))
    #expect(pathsAfterLatest.contains(where: { $0.hasPrefix("/api/history/c1/latest-addr/200?") && $0.contains("limit=60") && $0.contains("markup=0") }))

    // When a live agent exists in workspace, liveSession takes priority over both bot.latestSession and cached chat.session.
    let liveRoster = try WorkspaceAPI.decoder.decode(
        Workspace.self,
        from: Data(#"{"core":"c1","agents":[{"address":"live-addr","name":"jarvis-1","state":"live","created_ms":300}],"templates":[]}"#.utf8)
    )
    reopened.activate(try #require(reopened.api), workspace: liveRoster)
    #expect(reopened.preferredSession(for: botWithLatest) == liveSession)
    await reopened.loadChat(botWithLatest, in: reopened.connectionID)
    #expect(reopened.chats["b1"]?.session == liveSession)
    #expect(reopened.chats["b1"]?.lines.map(\.text) == ["Fresh liveSession message"])
}

@MainActor @Test func deltaAfterMergeAppendsNewItemsAndHandlesOlderServerDuplicatesIdempotently() async throws {
    var chat = MobileStore.Chat()
    chat.botName = "Jarvis"
    let session = SessionRef(core: "c1", address: "t1", createdMs: 1)
    chat.select(session)

    let item1 = HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Hello", atMs: 100)
    let item2 = HistoryPage.Item(id: 11, kind: "reply", state: "sent", text: "Hi there", atMs: 200)
    chat.apply(HistoryPage(items: [item1, item2], before: 10))
    chat.loaded = true
    #expect(chat.newestHistoryID == 11)
    #expect(chat.before == 10)
    #expect(chat.lines.map(\.text) == ["Hello", "Hi there"])

    // Empty delta leaves lines/before untouched.
    chat.applyDelta(HistoryPage(items: [], before: nil), after: 11)
    #expect(chat.lines.map(\.text) == ["Hello", "Hi there"])
    #expect(chat.before == 10)

    // Older server ignoring `after=11` returns duplicates (10, 11) + one new item (12):
    // merge is idempotent, appends only item 12, and preserves `before`.
    let item3 = HistoryPage.Item(id: 12, kind: "reply", state: "sent", text: "Follow-up", atMs: 300)
    chat.applyDelta(HistoryPage(items: [item1, item2, item3], before: 10), after: 11)
    #expect(chat.lines.map(\.id) == ["h10", "h11", "h12"])
    #expect(chat.lines.map(\.text) == ["Hello", "Hi there", "Follow-up"])
    #expect(chat.newestHistoryID == 12)
    #expect(chat.before == 10)

    // Re-applying the exact same duplicate payload is a clean no-op.
    let linesBefore = chat.lines
    chat.applyDelta(HistoryPage(items: [item1, item2, item3], before: 10), after: 12)
    #expect(chat.lines == linesBefore)
}

@MainActor @Test func deltaCursorIgnoresTerminalStatesCapsPendingLagAndHandlesLargeOfflineGap() async throws {
    var chat = MobileStore.Chat()
    chat.botName = "Jarvis"
    let session = SessionRef(core: "c1", address: "t1", createdMs: 1)
    chat.select(session)

    // Terminal task states must never pin `oldestPendingTaskID` or freeze `deltaCursor()`.
    chat.apply(HistoryPage(items: [
        HistoryPage.Item(id: 10, kind: "task", state: "failed", text: "Failed task", atMs: 100),
        HistoryPage.Item(id: 11, kind: "task", state: "cancelled", text: "Cancelled task", atMs: 110),
        HistoryPage.Item(id: 12, kind: "task", state: "error", text: "Errored task", atMs: 120),
        HistoryPage.Item(id: 13, kind: "task", state: "not_sent", text: "Not sent task", atMs: 130),
        HistoryPage.Item(id: 14, kind: "task", state: "sent", text: "Sent task", atMs: 140),
        HistoryPage.Item(id: 15, kind: "reply", state: "sent", text: "Reply", atMs: 150),
    ], before: 10))
    #expect(chat.oldestPendingTaskID == nil)
    #expect(chat.deltaCursor() == 15)

    // Genuinely in-flight pending task within maxDeltaPendingLag rewinds cursor to `pendingID - 1`.
    chat.applyDelta(HistoryPage(items: [
        HistoryPage.Item(id: 16, kind: "task", state: "pending", text: "In-flight", atMs: 160),
        HistoryPage.Item(id: 20, kind: "reply", state: "sent", text: "Later reply", atMs: 200),
    ], before: nil, more: false), after: 15)
    #expect(chat.oldestPendingTaskID == 16)
    #expect(chat.deltaCursor() == 15)

    // Once newest ID moves > maxDeltaPendingLag (25) ahead of the pending task, cursor must NOT freeze.
    chat.applyDelta(HistoryPage(items: [
        HistoryPage.Item(id: 60, kind: "reply", state: "sent", text: "Much newer", atMs: 600),
    ], before: nil, more: false), after: 20)
    #expect(chat.oldestPendingTaskID == 16)
    #expect(chat.deltaCursor() == 60)

    // End-to-end offline gap handling in `MobileStore.loadChat`:
    let host = "offline-gap-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("offline-gap-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    @Sendable func makePageJSON(range: ClosedRange<Int>, before: Int?, more: Bool? = nil) -> String {
        let items = range.map { id in
            #"{"id":\#(id),"kind":"reply","state":"sent","text":"Msg \#(id)","at_ms":\#(id * 100)}"#
        }.joined(separator: ",")
        let beforeJSON = before.map(String.init) ?? "null"
        if let more {
            return #"{"items":[\#(items)],"before":\#(beforeJSON),"more":\#(more ? "true" : "false")}"#
        }
        return #"{"items":[\#(items)],"before":\#(beforeJSON)}"#
    }

    let bot = Bot(
        id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true,
        template: "codex", model: "", instructions: "",
        latestSession: session
    )
    let fallbackTail = makePageJSON(range: 251...310, before: 251)
    let gapTail = makePageJSON(range: 141...200, before: 141, more: true)
    let initialTail = makePageJSON(range: 1...10, before: nil)

    FastHistoryProtocol.install(host: host) { req in
        guard req.url?.path == "/api/history/c1/t1/1" else { return (404, "{}") }
        let items = URLComponents(url: req.url!, resolvingAgainstBaseURL: false)?.queryItems ?? []
        let after = items.first(where: { $0.name == "after" })?.value
        switch after {
        case nil:
            let count = FastHistoryProtocol.recordedPaths(host: host).count
            return (200, count <= 1 ? initialTail : fallbackTail)
        case "10":
            // Server detects >60 newer rows and returns newest 60 tail with `more: true` & `before: 141`.
            return (200, gapTail)
        case "200":
            // Server signals `more: true` without a newest-tail `before` window -> client falls back to full tail.
            return (200, #"{"items":[{"id":201,"kind":"reply","state":"sent","text":"Msg 201","at_ms":20100}],"before":null,"more":true}"#)
        default:
            return (200, #"{"items":[],"before":null,"more":false}"#)
        }
    }

    let store = makeFastStore(host: host, directory: dir)
    let connection = store.connectionID
    await store.loadChat(bot, in: connection)
    #expect(store.chats["b1"]?.newestHistoryID == 10)

    // 1st delta hits >60 gap: server returns newest tail directly in 1 request, jumping straight to 200 with before=141.
    let beforeGapCount = FastHistoryProtocol.recordedPaths(host: host).count
    await store.loadChat(bot, in: connection)
    #expect(FastHistoryProtocol.recordedPaths(host: host).count == beforeGapCount + 1)
    #expect(store.chats["b1"]?.newestHistoryID == 200)
    #expect(store.chats["b1"]?.before == 141)
    #expect(store.chats["b1"]?.lines.last?.text == "Msg 200")

    // 2nd delta receives `more: true, before: null`: client immediately re-fetches newest tail (no `after`) and jumps to 310.
    await store.loadChat(bot, in: connection)
    #expect(store.chats["b1"]?.newestHistoryID == 310)
    #expect(store.chats["b1"]?.before == 251)
    #expect(store.chats["b1"]?.lines.last?.text == "Msg 310")
}

@MainActor @Test func applyDeltaExclusiveCursorNeverSkipsRowBeforeLowerBound() throws {
    var chat = MobileStore.Chat()
    chat.botName = "Jarvis"
    chat.select(SessionRef(core: "c1", address: "t1", createdMs: 1))

    // Seed ranges = [10...20] with row 10 pending so deltaAfter = 9 (strictly exclusive `id > 9`).
    var initial: [HistoryPage.Item] = [
        HistoryPage.Item(id: 10, kind: "task", state: "pending", text: "Task 10", atMs: 1000)
    ]
    for id in 11...20 {
        initial.append(HistoryPage.Item(id: id, kind: "reply", state: "sent", text: "Msg \(id)", atMs: Int64(id * 100)))
    }
    chat.apply(HistoryPage(items: initial, before: 10))
    #expect(chat.before == 10)
    #expect(chat.deltaCursor() == 9)

    // Empty delta must not shift `before` downward.
    chat.applyDelta(HistoryPage(items: [], before: nil, more: false), after: 9)
    #expect(chat.before == 10)

    // Non-empty delta with exclusive `after: 9` must cover `10...21` (NEVER `9...21`), preserving `before == 10`.
    let settled10 = HistoryPage.Item(id: 10, kind: "task", state: "sent", text: "Task 10", atMs: 1000)
    let new21 = HistoryPage.Item(id: 21, kind: "reply", state: "sent", text: "Msg 21", atMs: 2100)
    chat.applyDelta(HistoryPage(items: [settled10, new21], before: nil, more: false), after: 9)
    #expect(chat.before == 10)
    #expect(chat.newestHistoryID == 21)

    // Paging older with `before: 10` must still admit row 9 (not treat row 9 as already covered).
    let row9 = HistoryPage.Item(id: 9, kind: "reply", state: "sent", text: "Msg 9", atMs: 900)
    chat.apply(HistoryPage(items: [row9], before: nil), before: 10)
    #expect(chat.lines.contains(where: { $0.id == "h9" && $0.text == "Msg 9" }))
}

private func awaitSemaphore(_ semaphore: DispatchSemaphore, timeoutSeconds: TimeInterval = 5) async -> Bool {
    await withCheckedContinuation { continuation in
        DispatchQueue.global().async {
            continuation.resume(returning: semaphore.wait(timeout: .now() + timeoutSeconds) == .success)
        }
    }
}

@MainActor @Test func sessionSwitchResetsLoadedInvalidatesInFlightLoadChatAndRefetchesActiveChat() async throws {
    let host = "session-race-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("session-race-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    let s1 = SessionRef(core: "c1", address: "s1", createdMs: 100)
    let s2 = SessionRef(core: "c1", address: "s2", createdMs: 200)
    let s3 = SessionRef(core: "c1", address: "s3", createdMs: 300)

    let botS1 = Bot(id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true, template: "codex", model: "", instructions: "", latestSession: s1)
    let botS2 = Bot(id: "b1", name: "Jarvis", agentName: "jarvis-1", main: true, template: "codex", model: "", instructions: "", latestSession: s2)

    let enteredS1 = DispatchSemaphore(value: 0)
    let releaseS1 = DispatchSemaphore(value: 0)
    let shouldHoldS1 = LockedValue(false)

    FastHistoryProtocol.install(host: host) { req in
        switch req.url?.path {
        case "/api/history/c1/s1/100":
            let hold = shouldHoldS1.withLock { $0 }
            if hold {
                enteredS1.signal()
                _ = releaseS1.wait(timeout: .now() + 5)
            }
            return (200, #"{"items":[{"id":1,"kind":"reply","state":"sent","text":"Session 1 msg","at_ms":100}],"before":null}"#)
        case "/api/history/c1/s2/200":
            return (200, #"{"items":[{"id":2,"kind":"reply","state":"sent","text":"Session 2 msg","at_ms":200}],"before":null}"#)
        case "/api/history/c1/s3/300":
            return (200, #"{"items":[{"id":3,"kind":"reply","state":"sent","text":"Session 3 msg","at_ms":300}],"before":null}"#)
        case "/api/bots":
            return (200, #"{"bots":[{"id":"b1","name":"Jarvis","agent_name":"jarvis-1","main":true,"template":"codex","model":"","instructions":"","projects":[],"unread":0,"read_through":0,"latest_session":{"core":"c1","address":"s3","created_ms":300}}],"main":"b1"}"#)
        case "/api/workspace":
            return (200, #"{"core":"c1","agents":[],"templates":[]}"#)
        default:
            return (404, "{}")
        }
    }

    let store = makeFastStore(host: host, directory: dir)
    let connection = store.connectionID
    await store.loadChat(botS1, in: connection)
    #expect(store.chats["b1"]?.session == s1)
    #expect(store.chats["b1"]?.loaded == true)

    // Hold a second `loadChat` for s1 in flight, then switch the session to s2 mid-flight.
    shouldHoldS1.withLock { $0 = true }
    let inFlightS1 = Task { await store.loadChat(botS1, in: connection) }
    let entered = await awaitSemaphore(enteredS1)
    #expect(entered == true)

    store.reconcileSessionIfNeeded(for: botS2, in: connection)
    #expect(store.chats["b1"]?.session == s2)
    #expect(store.chats["b1"]?.loaded == false)
    #expect(store.chats["b1"]?.lines.isEmpty == true)

    // Allow the stale s1 response to finish: it MUST NOT overwrite s2 or mark s2 loaded.
    releaseS1.signal()
    await inFlightS1.value
    #expect(store.chats["b1"]?.session == s2)
    #expect(store.chats["b1"]?.loaded == false)
    #expect(store.chats["b1"]?.lines.isEmpty == true)

    // Load s2 cleanly, mark chat active, then run a lightweight refresh that reports s3:
    // `invalidateStaleCachedSessions` must switch to s3 and immediately fetch s3 for the open chat.
    await store.loadChat(botS2, in: connection)
    #expect(store.chats["b1"]?.lines.map(\.text) == ["Session 2 msg"])

    store.chatDidAppear("b1")
    defer { store.chatDidDisappear("b1") }
    await store.refresh(in: connection, lightweight: true)

    for _ in 0..<50 {
        if store.chats["b1"]?.session == s3 && store.chats["b1"]?.loaded == true { break }
        try? await Task.sleep(for: .milliseconds(20))
    }
    #expect(store.chats["b1"]?.session == s3)
    #expect(store.chats["b1"]?.loaded == true)
    #expect(store.chats["b1"]?.lines.map(\.text) == ["Session 3 msg"])
}

@MainActor @Test func chatHistoryCacheFiltersLocallyDeletedBotsAndMigratesLegacySafely() async throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cache-race-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)

    let session = SessionRef(core: "c1", address: "t1", createdMs: 1)
    let saved1 = ChatHistoryCache.SavedBot(
        session: session,
        botName: "Bot1",
        items: [HistoryPage.Item(id: 1, kind: "reply", state: "sent", text: "One", atMs: 100)],
        before: nil,
        notices: [],
        readTarget: nil
    )
    let saved2 = ChatHistoryCache.SavedBot(
        session: session,
        botName: "Bot2",
        items: [HistoryPage.Item(id: 2, kind: "reply", state: "sent", text: "Two", atMs: 200)],
        before: nil,
        notices: [],
        readTarget: nil
    )

    let legacyFile = dir.appendingPathComponent("pairing.history.json")
    let writer = ChatHistoryCacheWriter()
    let seedCache = ChatHistoryCache(file: legacyFile, writer: writer)
    seedCache.save(saved1, for: "b1")
    seedCache.save(saved2, for: "b2")
    await seedCache.waitForPendingWrites()

    // Part A: Deleting `b1` via `save(nil, for: "b1")` while `loadAsync` is in flight must never resurrect `b1`
    // in either `entries` or `onLoaded`, and `waitForLoad()` must resolve only after `entries` is populated.
    let freshCache = ChatHistoryCache(file: legacyFile, writer: writer)
    var firstCallbackKeys: Set<String> = []
    var secondCallbackKeys: Set<String> = []
    freshCache.loadAsync { loaded in
        firstCallbackKeys = Set(loaded.keys)
    }
    freshCache.loadAsync { loaded in
        secondCallbackKeys = Set(loaded.keys)
    }
    freshCache.save(nil, for: "b1")
    await freshCache.waitForLoad()

    #expect(freshCache.entries["b1"] == nil)
    #expect(freshCache.entries["b2"] == saved2)
    #expect(firstCallbackKeys == ["b2"])
    #expect(secondCallbackKeys == ["b2"])

    // Part B: Legacy file whose entries already exist in the per-bot directory is still cleaned up.
    let legacyData = try JSONEncoder().encode(["b2": saved2])
    try legacyData.write(to: legacyFile)
    #expect(FileManager.default.fileExists(atPath: legacyFile.path))
    let cleanupCache = ChatHistoryCache(file: legacyFile, writer: writer)
    cleanupCache.load()
    #expect(cleanupCache.entries["b2"] == saved2)
    #expect(!FileManager.default.fileExists(atPath: legacyFile.path))

    // Part C: When per-bot directory writes fail, the legacy file MUST be preserved so data is never lost.
    let blockedLegacy = dir.appendingPathComponent("blocked.history.json")
    let blockedDirPath = ChatHistoryCache.botDirectory(for: blockedLegacy)
    try Data("blocker".utf8).write(to: blockedDirPath)
    try JSONEncoder().encode(["b1": saved1]).write(to: blockedLegacy)
    let failedMigrateCache = ChatHistoryCache(file: blockedLegacy, writer: writer)
    failedMigrateCache.load()
    #expect(failedMigrateCache.entries["b1"] == saved1)
    #expect(FileManager.default.fileExists(atPath: blockedLegacy.path))
}

@MainActor @Test func fullRefreshDoesNotCoalesceOntoInFlightLightweightRefresh() async throws {
    let host = "refresh-coalesce-\(UUID().uuidString.lowercased()).test"
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("refresh-coalesce-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: dir) }

    let enteredFirstBots = DispatchSemaphore(value: 0)
    let releaseFirstBots = DispatchSemaphore(value: 0)
    let botsCalls = LockedValue(0)

    FastHistoryProtocol.install(host: host) { req in
        switch req.url?.path {
        case "/api/bots":
            let callIndex = botsCalls.withLock { count in
                count += 1
                return count
            }
            if callIndex == 1 {
                enteredFirstBots.signal()
                _ = releaseFirstBots.wait(timeout: .now() + 5)
            }
            return (200, #"{"bots":[],"main":null}"#)
        case "/api/workspace":
            return (200, #"{"core":"c1","agents":[],"templates":[]}"#)
        case "/api/approvals":
            return (200, #"{"pending":[]}"#)
        case "/api/bots/history":
            return (200, #"{"items":[],"more":false}"#)
        case "/api/app/layout":
            return (404, "{}")
        case "/api/browser-box/bot":
            return (200, #"{"bot":null}"#)
        case "/api/fleet/todos":
            return (200, #"{"bots":[]}"#)
        default:
            return (404, "{}")
        }
    }

    let store = makeFastStore(host: host, directory: dir)
    let connection = store.connectionID

    let lightTask = Task { await store.refresh(in: connection, lightweight: true) }
    let entered = await awaitSemaphore(enteredFirstBots)
    #expect(entered == true)

    // Full refresh called while lightweight refresh is in flight MUST NOT coalesce and skip full endpoints.
    let fullTask = Task { await store.refresh(in: connection, lightweight: false) }
    try? await Task.sleep(for: .milliseconds(30))
    releaseFirstBots.signal()

    await lightTask.value
    await fullTask.value

    let paths = FastHistoryProtocol.recordedPaths(host: host)
    #expect(paths.filter { $0 == "/api/bots" }.count == 2)
    #expect(paths.contains(where: { $0.hasPrefix("/api/approvals") }))
    #expect(paths.contains(where: { $0.hasPrefix("/api/bots/history") }))
    #expect(paths.contains("/api/app/layout"))
    #expect(paths.contains("/api/fleet/todos"))
}

@Test func standingRulesBlockStripsCleanlyFromPersonTurnsAndExchanges() throws {
    let rawPerson = """
    [Standing Rules — follow on every turn]
    ### 2FA Routing (two-factor)
    Always check Vault before asking Konrad.

    Second paragraph of rule.
    [/Standing Rules]

    [Matched Playbook: runstage-render-clip | verified 2026-04-01]
    ## Canonical State
    RunStage renders clips.

    Please check today's invoice queue.
    """
    let personLines = Transcript.lines(
        from: HistoryPage.Item(id: 201, kind: "task", state: "sent", text: rawPerson, atMs: 2000),
        receiverName: "Operator"
    )
    #expect(personLines.count == 1)
    #expect(personLines[0].role == .person)
    #expect(personLines[0].text == "Please check today's invoice queue.")

    let rawExchange = """
    FIRST run: swarmhub-herdr bot accept 77
    [Standing Rules — follow on every turn]
    ### Login Rule (login-rule)
    Use Chrome Work profile.
    [/Standing Rules]

    [Message from the bot Jarvis, passed on by SwarmHub] handoff #77
    Please inspect the billing page.
    """
    let exchangeLines = Transcript.lines(
        from: HistoryPage.Item(id: 202, kind: "task", state: "sent", text: rawExchange, atMs: 2100),
        receiverName: "Operator"
    )
    #expect(exchangeLines.count == 1)
    #expect(exchangeLines[0].exchange?.from == "Jarvis")
    #expect(exchangeLines[0].exchange?.body == "Please inspect the billing page.")

    // Multi-paragraph freeform [Matched Playbook: ... [/Matched Playbook] + [Standing Rules] ahead of plain person text
    let closedMultiParagraphRaw = """
    [Standing Rules — follow on every turn]
    ### 2FA Routing (two-factor)
    Always check Vault first.
    [/Standing Rules]

    [Matched Playbook: custom-freeform | verified 2026-04-01]
    First custom paragraph.

    Second custom paragraph without headings.
    [/Matched Playbook]

    Please file the Q2 VAT return.
    """
    let closedLines = Transcript.lines(
        from: HistoryPage.Item(id: 203, kind: "task", state: "sent", text: closedMultiParagraphRaw, atMs: 2200),
        receiverName: "Operator"
    )
    #expect(closedLines.count == 1)
    #expect(closedLines[0].role == .person)
    #expect(closedLines[0].text == "Please file the Q2 VAT return.")

    // Standalone closed [Matched Playbook] becomes a compact system line rather than a person bubble
    let standaloneClosedPlaybook = """
    [Matched Playbook: solo | verified 2026-04-01]
    Paragraph 1.

    Paragraph 2.
    [/Matched Playbook]
    """
    let standalonePlaybookLines = Transcript.lines(
        from: HistoryPage.Item(id: 204, kind: "task", state: "sent", text: standaloneClosedPlaybook, atMs: 2300),
        receiverName: "Operator"
    )
    #expect(standalonePlaybookLines.count == 1)
    #expect(standalonePlaybookLines[0].role == .system)
    #expect(standalonePlaybookLines[0].text == "Matched playbook")

    // Unclosed multi-paragraph [Standing Rules] must never leak trailing rule paragraphs as a person bubble
    let unclosedStandingRules = """
    [Standing Rules — follow on every turn]
    ### Rule One (r1)
    Never leak rule one.

    ### Rule Two (r2)
    Never leak rule two.
    """
    let unclosedLines = Transcript.lines(
        from: HistoryPage.Item(id: 205, kind: "task", state: "sent", text: unclosedStandingRules, atMs: 2400),
        receiverName: "Operator"
    )
    #expect(unclosedLines.count == 1)
    #expect(unclosedLines[0].role == .system)
    #expect(unclosedLines[0].text == "Standing rules")
}

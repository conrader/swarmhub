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

// MARK: - 2. Fast per-bot history cache, profile caching, and generous initial backfill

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
        switch req.url?.query {
        case nil: return (200, pageLatest)
        case "before=81": return (200, pageBefore81)
        case "before=61": return (200, pageBefore61)
        case "before=41": return (200, pageBefore41)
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

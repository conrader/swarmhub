import AppKit
import CryptoKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor struct DraftReviewCardTests {
    @Test func pageDraftRequiresACompleteNamedDocument() {
        let body = #"{"title":"Release notes","markdown":"- One\n- Two"}"#
        let source = "```page-draft\n" + body + "\n```"
        #expect(ChatCardParser.parse(source) == [.pageDraft(.init(title: "Release notes", markdown: "- One\n- Two"))])
        #expect(ChatCardParser.parse(source, interpretCards: false) == [.code(language: "page-draft", body: body)])
        #expect(ChatCardParser.parse("```page-draft\n" + body) == [.code(language: "page-draft", body: body)])
        for invalid in ["{}", #"{"title":" ","markdown":"A"}"#, #"{"title":"Title","markdown":" "}"#] {
            #expect(ChatCardParser.parse("```page-draft\n" + invalid + "\n```") == [.code(language: "page-draft", body: invalid)])
        }
        let projected = TranscriptText(reply: source, segments: nil).string
        #expect(projected.contains("Release notes") && projected.contains("One") && projected.contains("Two"))
    }

    @Test(arguments: [PageDraft.Decision.approve, .shorten])
    func pageReviewDeliversTheSelectedWholeRevisionOnlyOnce(decision: PageDraft.Decision) async throws {
        let writer = Bot(name: "Patch"), peer = Bot(name: "Scout")
        let backend = GroupBackend(name: writer.name), otherBackend = GroupBackend(name: peer.name)
        let id = writer.id
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { $0.id == id ? backend : otherBackend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let draft = PageDraft(title: "v3", markdown: String(repeating: "Review this wording. ", count: 100) + "β")
        let json = try JSONEncoder().encode(draft)
        let card = ChatMessage(role: .assistant, content: "```page-draft\n" + String(decoding: json, as: UTF8.self) + "\n```", authorID: writer.id)
        let group = GroupChat(name: "Release", memberIDs: [writer.id, peer.id], messages: [card])
        store.bots = [writer, peer]; store.groups = [group]
        let target = ConversationActionTarget.group(groupID: group.id, botID: writer.id)
        func review(_ draft: PageDraft, in target: ConversationActionTarget) -> Bool {
            store.performCardAction(target: target, sourceID: card.id, index: 0, expected: .pageDraft(draft), pageDecision: decision)
        }
        #expect(!review(draft, in: .group(groupID: group.id, botID: peer.id)))
        #expect(!review(.init(title: draft.title, markdown: "Different version"), in: target))
        card.isStreaming = true
        #expect(!review(draft, in: target))
        card.isStreaming = false
        #expect(review(draft, in: target))
        try await waitUntil(timeout: .seconds(5)) { !store.anyTurnRunning }
        #expect(!review(draft, in: target))
        let reply = try #require(group.messages.first { $0.role == .user })
        #expect(reply.replyToID == card.id && reply.content == decision.reply)
        let quote = try #require(reply.metadata[ChoiceReply.quoteKey])
        #expect(try JSONDecoder().decode(PageDraft.self, from: Data(quote.utf8)) == draft)
        #expect(reply.displayedChoiceQuote == draft.quotedText)
        #expect(SidebarFragment.preview(card) == draft.quotedText)
        #expect(reply.modelText.contains(quote))
        #expect(backend.sent.all.count == 1 && otherBackend.sent.all.isEmpty)
        #expect(backend.sent.all.first?.text.hasSuffix(reply.modelText) == true)
        #expect(card.metadata["pageReview.0"] == decision.rawValue)
    }

    @Test func recognizesDraftEmailAndMessageFences() {
        #expect(ChatCardParser.parse("```draft\nChannel: Slack\nto: #launch\n\nFirst line\n\nSubject: Part of the body\n\n```") == [
            .draft(.init(to: "#launch", body: "First line\n\nSubject: Part of the body\n", channel: "Slack")),
        ])
        #expect(ChatCardParser.parse("```email\nTo: maya@example.com\nSubject: Launch update\n\nHi Maya!\n```") == [
            .draft(.init(to: "maya@example.com", subject: "Launch update", body: "Hi Maya!", channel: "Email")),
        ])
        #expect(ChatCardParser.parse("```message\nVia: WhatsApp\nto: Maya\n\nReady?\n```") == [
            .draft(.init(to: "Maya", body: "Ready?", channel: "WhatsApp")),
        ])
        #expect(ChatCardParser.parse("```EMAIL\nvia: Work email\n\nHi!\n```") == [
            .draft(.init(body: "Hi!", channel: "Work email", emailFence: true)),
        ])
    }

    @Test func legacyEmailClickAndQueuedApprovalHaveNoSendAuthority() throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let source = ChatMessage(role: .assistant, content: "```email\nFrom: alias@example.test\nTo: to@example.test\nSubject: Review\n\nOriginal\n```")
        let bot = Bot(name: "Comms", messages: [source])
        store.bots = [bot]
        let target = ConversationActionTarget.bot(botID: bot.id)
        let expected = try #require(ChatCardParser.parse(source.content).first)
        guard case .draft(let draft) = expected else { Issue.record("Expected an email draft"); return }
        #expect(draft.from == "alias@example.test" && draft.body == "Original")
        let edited = DraftCard(to: "new@example.test", subject: "New", body: "Edited", channel: "Email",
                               from: "other@example.test")
        #expect(!store.performCardAction(target: target, sourceID: source.id, index: 0,
                                         expected: expected, editedDraft: edited))
        let queued = ChatMessage(role: .user, content: "Send it",
                                 metadata: [ChoiceReply.cardKey: "draftSent.0"], replyToID: source.id)
        #expect(!DraftCard.permitsLegacyDelivery(queued, in: bot))
        #expect(source.metadata["draftSent.0"] == nil && bot.messages.count == 1)
    }

    @Test func uneditedSendKeepsTheOriginalReplyAndMarker() async throws {
        let backend = GroupBackend(name: "Writer")
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let card = ChatMessage(role: .assistant, content: "```draft\nTo: Maya\n\nHello!\n```")
        let bot = Bot(name: "Writer", messages: [card])
        store.bots = [bot]
        let expected = try #require(ChatCardParser.parse(card.content).first)

        #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: card.id, index: 0, expected: expected))
        try await waitUntil(timeout: .seconds(5)) { !store.anyTurnRunning }
        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: card.id, index: 0, expected: expected))
        #expect(backend.sent.all.map(\.text) == ["Send it"])
        #expect(bot.messages.first { $0.role == .user }?.replyToID == card.id)
        #expect(card.metadata["draftSent.0"] == "1")
    }

    @Test(arguments: [false, true])
    func editedSendPreservesTheExactFieldsAndCanOnlySendOnce(withWaitingGoal: Bool) async throws {
        let backend = GroupBackend(name: "Writer")
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let card = ChatMessage(role: .assistant, content: "```message\nChannel: Slack\nTo: Maya\n\nHello!\n```")
        let bot = Bot(name: "Writer", messages: [card])
        store.bots = [bot]
        var goal = ChatGoal(objective: "Work on the outline", destination: store.goalDestination(for: bot))
        goal.wait("Review the draft")
        if withWaitingGoal { bot.goal = goal }
        let previousGoal = bot.goal
        let target = ConversationActionTarget.bot(botID: bot.id)
        let expected = try #require(ChatCardParser.parse(card.content).first)
        let edited = DraftCard(to: "Ari",
                               body: "\n  Hi Ari,\n\n```\nSubject: still the body\n```\n\nThanks!  \n", channel: "Slack")

        #expect(store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected, editedDraft: edited))
        try await waitUntil(timeout: .seconds(5)) { !store.anyTurnRunning }
        let sent = try #require(backend.sent.all.first?.text)
        let prefix = "Send this edited draft:\n"
        #expect(sent.hasPrefix(prefix))
        let fields = try JSONDecoder().decode([String: String].self, from: Data(sent.dropFirst(prefix.count).utf8))
        #expect(fields == ["to": "Ari", "body": edited.body, "channel": "Slack"])
        #expect(bot.messages.first { $0.role == .user }?.content == sent)
        #expect(bot.messages.first { $0.role == .user }?.replyToID == card.id)
        #expect(card.metadata["draftSent.0"] == "edited")
        #expect(!store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected, editedDraft: edited))
        #expect(backend.sent.all.count == 1)
        #expect(bot.goal == previousGoal)
    }

    @Test func remountedDraftCopiesApprovedFieldsAfterReload() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let backend = GroupBackend(name: "Writer")
        let url = temporaryStore()
        let store = AppStore(storeURL: url, autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let source = ChatMessage(role: .assistant, content: "```email\nTo: Team\nSubject: Old\n\nOriginal text\n```")
        let bot = Bot(name: "Writer", messages: [source])
        store.bots = [bot]
        let approved = DraftCard(to: "Editors", subject: "Revised", body: "Approved text", channel: "Work email")
        let target = ConversationActionTarget.bot(botID: bot.id)
        let fields = try #require(approved.approvedFields)
        source.metadata["draftSent.0"] = "edited"
        source.metadata["draftFields.0"] = fields
        bot.messages.append(ChatMessage(role: .user, content: DraftCard.editedPrefix + fields,
                                        metadata: [ChoiceReply.cardKey: "draftSent.0"], replyToID: source.id))
        store.save()
        let restored = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let chat = try #require(restored.bots.first { $0.id == bot.id })
        let card = try #require(chat.messages.first)
        for legacy in [false, true] {
            if legacy { card.metadata["draftFields.0"] = nil }
            guard case .draft(let original) = try #require(ChatCardParser.parse(card.content).first) else {
                Issue.record("Expected an email card")
                return
            }
            var copied: NSPasteboardItem?
            let view = DraftCardView(message: card, target: target, index: 0, draft: original, shownContent: card.content)
                .environment(\.writeChatClipboard, { copied = $0; return true })
            try await withMountedBlock(view.environmentObject(restored),
                                       fixture: fixture) { host in
                let visible = try await mountedText(host)
                #expect(visible.contains("Sent edited draft") && visible.contains("Approved text") && visible.contains("Editors"))
                try clickMountedButton("Copy", in: host)
                try await waitUntil { copied?.string(forType: .string) == approved.copyText }
            }
        }
    }

    @Test(arguments: [true, false])
    func groupApprovalNamesOnlyTheSelectedDraftAndAuthor(sameMessage: Bool) async throws {
        let writer = Bot(name: "Writer"), other = Bot(name: "Reviewer")
        let backend = GroupBackend(name: writer.name), otherBackend = GroupBackend(name: other.name)
        let writerID = writer.id
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { $0.id == writerID ? backend : otherBackend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let first = "```message\nChannel: Slack\nTo: Maya\n\nAsk @Reviewer.\n```"
        let second = "```message\nTo: Ari\n\nDifferent draft\n```"
        let card = ChatMessage(role: .assistant, content: sameMessage ? first + "\n\n" + second : first, authorID: writer.id)
        let messages = sameMessage ? [card] : [card, ChatMessage(role: .assistant, content: second, authorID: writer.id)]
        let group = GroupChat(name: "Team", memberIDs: [writer.id, other.id], messages: messages)
        store.bots = [writer, other]
        store.groups = [group]
        let target = ConversationActionTarget.group(groupID: group.id, botID: writer.id)
        let expected = try #require(ChatCardParser.parse(card.content).first)
        #expect(store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected))
        try await waitUntil(timeout: .seconds(5)) { !store.anyTurnRunning }
        #expect(!store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected))
        let row = try #require(group.messages.first { $0.role == .user })
        #expect(row.replyToID == card.id && row.content == "Send it")
        let quote = try #require(row.metadata[ChoiceReply.quoteKey])
        let fields = try JSONDecoder().decode([String: String].self, from: Data(quote.utf8))
        #expect(fields == ["channel": "Slack", "to": "Maya", "body": "Ask @Reviewer."])
        #expect(backend.sent.all.count == 1 && otherBackend.sent.all.isEmpty)
        #expect(backend.sent.all.first?.text.hasSuffix("In reply to “\(quote)”\nSend it") == true)
    }

    @Test func editedSendRejectsStreamingStaleAndOtherMembersDrafts() throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let author = Bot(name: "Writer"), other = Bot(name: "Other")
        store.bots = [author, other]
        let card = ChatMessage(role: .assistant, content: "```message\nHi!\n```", isStreaming: true, authorID: author.id)
        let group = GroupChat(name: "Team", memberIDs: [author.id, other.id], messages: [card])
        store.groups = [group]
        let target = ConversationActionTarget.group(groupID: group.id, botID: author.id)
        let expected = try #require(ChatCardParser.parse(card.content).first)
        let edited = DraftCard(body: "Revised")

        #expect(!store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected, editedDraft: edited))
        card.isStreaming = false
        card.turnState = .incomplete
        #expect(!store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected, editedDraft: edited))
        card.turnState = .finished
        #expect(!store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected,
                                        editedDraft: edited, shownContent: card.content + "old context"))
        #expect(!store.performCardAction(target: .group(groupID: group.id, botID: other.id),
                                         sourceID: card.id, index: 0, expected: expected, editedDraft: edited))
        card.content = "```message\nChanged since review\n```"
        #expect(!store.performCardAction(target: target, sourceID: card.id, index: 0, expected: expected, editedDraft: edited))
        #expect(store.errorMessage?.contains("card changed") == true)
        #expect(group.messages.count == 1 && card.metadata["draftSent.0"] == nil)
    }

    @Test func botInstructionsTeachNewAndRunningAgentsTheDraftCard() throws {
        let client = HerdrClient(baseURL: try #require(URL(string: HerdrBackend.defaultURL)), token: "test")
        let backend = HerdrBackend(client: client, botName: "Writer", botID: UUID(), template: nil)
        let entry = try #require(backend.notes.first { $0.marker == HerdrBackend.draftMarker })
        #expect(backend.launchInstructions?.contains(entry.note) == true)
        #expect(entry.note.contains("swarmhub-herdr propose-email") && entry.note.contains("do not authorize email"))
        #expect(entry.note.contains("`gmail_draft`") && entry.note.contains("Save as draft in Gmail or Send"))
        #expect(entry.note.contains("send_only") && entry.note.contains("read_send") && entry.note.contains("gmail_send"))
        #expect(entry.note.contains("draft_only") && entry.note.contains("read_draft"))
        #expect(entry.note.contains("bot card withdraw ID WHY") && entry.note.contains("bot card list"))
        let fence = try #require(entry.note.range(of: "```draft"))
        let parsed = ChatCardParser.parse(String(entry.note[fence.lowerBound...]))
        #expect(parsed == [
            .draft(.init(to: "#launch", body: "Hi team, we're ready to launch.", channel: "Slack")),
        ])
        if case .draft(let example)? = parsed.first {
            #expect(!example.isEmail)
        }
        #expect(HerdrClient.notes(reminder: nil, once: backend.notes, tasks: [HerdrBackend.choiceNote]) == [entry.note])
        #expect(HerdrClient.notes(reminder: nil, once: backend.notes, tasks: [HerdrBackend.choiceNote, entry.note]).isEmpty)
    }

    @Test func draftSendControlDeactivatesAndDimsAfterSending() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let card = ChatMessage(role: .assistant, content: "```draft\nHello\n```")
        let bot = Bot(name: "Writer", messages: [card])
        store.bots = [bot]
        let target = ConversationActionTarget.bot(botID: bot.id)
        func control(_ destination: ConversationActionTarget?, index: Int = 0) -> DraftCardSendControl {
            .resolve(store: store, message: card, target: destination, index: index)
        }
        let ready = DraftCardSendControl(canEdit: true, canSend: true, buttonTitle: "Send", status: nil)
        let disabled = DraftCardSendControl(canEdit: false, canSend: false, buttonTitle: "Send", status: nil)
        #expect(control(target) == ready)
        let turn = store.beginTurn(in: bot, bot: bot, assistant: nil)
        #expect(store.isStreaming(in: bot))
        #expect(control(target) == ready)
        store.endTurn(turn.token)
        #expect(control(nil) == disabled)
        #expect(control(target, index: -1) == disabled)
        #expect(control(.bot(botID: UUID())) == disabled)
        #expect(control(.group(groupID: UUID(), botID: bot.id)) == disabled)
        func approve() -> Bool {
            store.performCardAction(target: target, sourceID: card.id, index: 0, expected: .draft(.init(body: "Hello")))
        }
        card.isStreaming = true
        #expect(control(target) == disabled)
        card.isStreaming = false
        card.turnState = .incomplete
        #expect(control(target) == disabled)
        card.turnState = .finished
        bot.archivedMembers = []
        #expect(control(target) == disabled && !approve())
        bot.archivedMembers = nil
        store.storeRestoreOffer = .init(url: store.fileURL, digest: SHA256.hash(data: Data()), entries: [], modified: nil)
        #expect(control(target) == disabled && !approve())
        store.storeRestoreOffer = nil
        card.metadata["draftSent.0"] = "1"
        #expect(control(target) == DraftCardSendControl(canEdit: false, canSend: false, buttonTitle: "Sent", status: "Sent “Send it”"))

        #expect(NeutralPrimaryButtonStyle.backgroundOpacity(isEnabled: true, isPressed: false) == 1)
        #expect(NeutralPrimaryButtonStyle.backgroundOpacity(isEnabled: true, isPressed: true) < 1)
        #expect(NeutralPrimaryButtonStyle.backgroundOpacity(isEnabled: false, isPressed: false) < 0.2)
        #expect(NeutralPrimaryButtonStyle.backgroundOpacity(isEnabled: false, isPressed: true) ==
                NeutralPrimaryButtonStyle.backgroundOpacity(isEnabled: false, isPressed: false))
    }
}

extension DraftReviewCardTests {
    @Test(arguments: [false, true])
    func busyDraftsQueueInClickOrderWithExactFields(inGroup: Bool) async throws {
        let writer = Bot(name: "Writer"), peer = Bot(name: "Reviewer")
        let backend = GroupBackend(name: writer.name), other = GroupBackend(name: peer.name)
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { $0.id == writer.id ? backend : other },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let longBody = String(repeating: "Approved wording. ", count: 500)
        let card = ChatMessage(role: .assistant, content: "```message\nChannel: Slack\nTo: Team\n\n\(longBody)End.\n```\n\n```message\nSecond\n```",
                               authorID: writer.id)
        let group = GroupChat(name: "Team", memberIDs: [writer.id, peer.id])
        let chat: any Conversation = inGroup ? group : writer
        let target: ConversationActionTarget = inGroup ? .group(groupID: group.id, botID: writer.id) : .bot(botID: writer.id)
        store.bots = [writer, peer]
        store.groups = [group]
        let prior = ChatMessage(role: .user, content: "Earlier decision")
        let answer = ChatMessage(role: .assistant, content: "Working", isStreaming: true, metadata: [TurnKey.forUser: prior.id.uuidString])
        chat.messages = [prior, answer, card]
        let turn = store.beginTurn(in: chat, bot: writer, assistant: answer)
        turn.backend = backend
        turn.steerAvailable = true
        let blocks = ChatCardParser.parse(card.content)
        let second = try #require(blocks.indices.last)
        let edited = DraftCard(to: "Team", body: "Ask @Reviewer.\n\nKeep this wording.", channel: "Slack")
        func approve(_ index: Int, edits: DraftCard? = nil) -> Bool {
            store.performCardAction(target: target, sourceID: card.id, index: index, expected: blocks[index], editedDraft: edits)
        }
        // Click out of document order while even a steer-capable turn is active.
        #expect(approve(second, edits: edited))
        #expect(approve(0))
        #expect(!approve(second, edits: edited) && !approve(0))
        let rows = store.turns.nextMessages.map(\.bubble)
        try #require(rows.count == 2)
        #expect(rows.allSatisfy { $0.replyToID == card.id })
        #expect(rows.map { $0.metadata[ChoiceReply.cardKey] } == ["draftSent.\(second)", "draftSent.0"])
        let prefix = "Send this edited draft:\n"
        #expect(rows[0].content.hasPrefix(prefix))
        let approvedEdit = try JSONDecoder().decode([String: String].self, from: Data(rows[0].content.dropFirst(prefix.count).utf8))
        #expect(approvedEdit == ["to": "Team", "body": edited.body, "channel": "Slack"])
        let quote = try #require(rows[1].metadata[ChoiceReply.quoteKey])
        #expect(rows[1].content == "Send it")
        let original = try JSONDecoder().decode([String: String].self, from: Data(quote.utf8))
        #expect(original == ["to": "Team", "body": longBody + "End.", "channel": "Slack"])
        #expect(backend.sent.all.isEmpty && other.sent.all.isEmpty)
        let saved = try StoreFile.load(from: store.fileURL)
        let messages = inGroup ? saved.groups.first?.messages : saved.bots.first?.messages
        #expect(messages?.first(where: { $0.id == card.id })?.metadata == card.metadata)
        #expect(rows.allSatisfy { row in messages?.contains { $0.id == row.id } == true })
        let queued = DraftCardSendControl.resolve(store: store, message: card, target: target, index: second)
        #expect(queued == DraftCardSendControl(canEdit: false, canSend: false, buttonTitle: "Queued", status: "Queued edited draft"))
        answer.isStreaming = false
        answer.turnState = .finished
        store.endTurn(turn.token)
        store.sendQueuedNextMessage()
        try await waitUntil { store.isIdle(chat) && !store.hasWaitingTurn(in: chat) }
        let sent = backend.sent.all.map(\.text)
        try #require(sent.count == 2)
        #expect(sent[0].hasSuffix(rows[0].modelText) && sent[1].hasSuffix(rows[1].modelText))
        #expect(other.sent.all.isEmpty)
        #expect(DraftCardSendControl.resolve(store: store, message: card, target: target, index: second).status == "Sent edited draft")
    }

    @Test func mountedDraftQueuesCancelsAndDispatchesWhileBusy() async throws {
        let backend = GroupBackend(name: "Writer")
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let card = ChatMessage(role: .assistant, content: "```draft\nFor review\n```")
        let prior = ChatMessage(role: .user, content: "Previous")
        let answer = ChatMessage(role: .assistant, content: "Working", isStreaming: true, metadata: [TurnKey.forUser: prior.id.uuidString])
        let bot = Bot(name: "Writer", messages: [prior, answer, card])
        store.bots = [bot]
        let turn = store.beginTurn(in: bot, bot: bot, assistant: answer)
        let target = ConversationActionTarget.bot(botID: bot.id)
        _ = NSApplication.shared
        let frame = NSRect(x: 0, y: 0, width: 540, height: 240)
        let host = NSHostingView(rootView: MarkdownContent(message: card, actionTarget: target).environmentObject(store)
            .frame(width: frame.width, height: frame.height).background(Color.white).environment(\.colorScheme, .light))
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        defer { window.contentView = nil; window.close() }

        #expect(store.isStreaming(in: bot))
        #expect(try await mountedText(host).contains("Edit"))
        try clickMountedButton("Send", in: host)
        let claim = try #require(store.turns.nextMessages.first)
        let quote = try #require(claim.bubble.metadata[ChoiceReply.quoteKey])
        #expect(try JSONDecoder().decode([String: String].self, from: Data(quote.utf8)) == ["body": "For review"])
        #expect(try await mountedText(host).contains("Queued"))
        try clickMountedButton("Queued", in: host)
        #expect(store.turns.nextMessages.map(\.id) == [claim.id])
        #expect(store.cancelQueuedSend(claim))
        #expect(!store.canSendAsNextMessage(claim.bubble))
        #expect(try await mountedText(host).contains("Edit"))
        try clickMountedButton("Send", in: host)
        let retry = try #require(store.turns.nextMessages.first)
        #expect(retry.id != claim.id && !store.cancelQueuedSend(claim))
        answer.isStreaming = false
        answer.turnState = .finished
        store.endTurn(turn.token)
        store.sendQueuedNextMessage()
        try await waitUntil { store.isIdle(bot) }
        #expect(try await mountedText(host).contains("Sent"))
        #expect(!store.cancelQueuedSend(retry))
        #expect(card.metadata["draftSent.0"] == "1" && backend.sent.all.map(\.text) == [retry.bubble.modelText])
    }

    @Test func cancellingAfterPromptRefusalUnlocksOnlyTheUndispatchedFollower() async throws {
        let backend = ScriptedTurnBackend(steerless: true)
        let (store, bot) = steerStore(backend)
        let card = ChatMessage(role: .assistant, content: "```draft\nFirst\n```\n\n```draft\nSecond\n```")
        bot.messages.append(card)
        let blocks = ChatCardParser.parseVisibleReply(card.content)
        let second = try #require(blocks.indices.last)
        func approve(_ index: Int) -> Bool {
            store.performCardAction(target: .bot(botID: bot.id), sourceID: card.id, index: index, expected: blocks[index])
        }
        #expect(approve(0))
        try await backend.calls.wait { $0.count == 1 }
        #expect(approve(second))
        await backend.fail(HerdrClient.Failure.waitingAtPrompt)
        try await waitUntil { store.isIdle(bot) && store.turns.nextMessages.count == 2 }
        // Both approvals now look like waiting rows without an assistant, but the first
        // reached the backend. Cancelling its new claim also returns its undispatched follower.
        let claim = try #require(store.turns.nextMessages.first)
        #expect(claim.bubble.metadata[ChoiceReply.cardKey] == "draftSent.0")
        #expect(store.cancelQueuedSend(claim))
        #expect(store.turns.nextMessages.isEmpty && backend.calls.all.count == 1)
        #expect(!approve(0) && card.metadata["draftSent.0"] == "1")
        #expect(card.metadata["draftSent.\(second)"] == nil)
        #expect(DraftCardSendControl.resolve(store: store, message: card, target: .bot(botID: bot.id), index: second).canSend)
    }

    @Test(arguments: [NextMessageRecord.State.submitting, .uncertain])
    func ambiguousDraftClaimStaysLockedAfterRelaunch(state: NextMessageRecord.State) throws {
        let url = temporaryStore()
        let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let card = ChatMessage(role: .assistant, content: "```draft\nReview\n```")
        let bot = Bot(name: "Writer", messages: [card])
        store.bots = [bot]
        let target = ConversationActionTarget.bot(botID: bot.id)
        let block = try #require(ChatCardParser.parse(card.content).first)
        _ = store.beginTurn(in: bot, bot: bot, assistant: nil)
        #expect(store.performCardAction(target: target, sourceID: card.id, index: 0, expected: block))
        let claim = try #require(store.turns.nextMessages.first)
        #expect(store.recordNextMessage(claim, state))
        #expect(!store.cancelQueuedSend(claim))
        let restored = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let source = try #require(restored.bots.first?.messages.first { $0.id == card.id })
        #expect(restored.turns.nextMessages.isEmpty && source.metadata["draftSent.0"] == "1")
        #expect(!restored.performCardAction(target: target, sourceID: card.id, index: 0, expected: block))
    }

    @Test func draftCardQuoteAndMachineGoalReportsRenderHumanTextInsteadOfRawJSON() throws {
        let draft = DraftCard(to: "Maya", subject: nil, body: "See you at 3pm.", channel: "WhatsApp")
        let fields = try #require(draft.approvedFields)
        let reply = ChatMessage(
            role: .user,
            content: "Send it",
            metadata: [ChoiceReply.cardKey: "draftSent.0", ChoiceReply.quoteKey: fields]
        )
        #expect(reply.displayedChoiceQuote == draft.copyText)
        #expect(reply.displayedChoiceQuote?.contains("{\"") != true)

        let withProse = "Deployed the update.\n" + #"{"iteration":"11111111-1111-1111-1111-111111111111","outcome":"complete","evidence":"Deployed v0.8.159"}"#
        #expect(SwarmhubBlock.visibleText(withProse) == "Deployed the update.")

        let fencedOnly = "```json\n" + #"{"iteration":"11111111-1111-1111-1111-111111111111","outcome":"progress","evidence":"Built Linux binary"}"# + "\n```"
        #expect(SwarmhubBlock.visibleText(fencedOnly) == "Built Linux binary")

        let missionOnly = #"{"cycle":"22222222-2222-2222-2222-222222222222","outcome":"progress","did":"Triaged 3 alerts"}"#
        #expect(SwarmhubBlock.visibleText(missionOnly) == "Triaged 3 alerts")

        let normalJson = "Here is the config:\n```json\n{\"port\":8080,\"debug\":true}\n```"
        #expect(SwarmhubBlock.visibleText(normalJson) == normalJson)
    }

    @Test func serverWithdrawnDraftDisablesSendHidesSendButtonAndLeavesNeedsAttention() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let bot = Bot(name: "Comms", backend: .herdr)
        store.bots = [bot]
        store.setHerdrServer(fixture.server.id, for: bot)

        let draftMarkdown = """
        Here is a WhatsApp draft.

        ```draft
        channel: WhatsApp
        to: Anna

        Hi Anna, see you at 9.
        ```

        ```choices
        Also update the calendar?
        - Yes
        - No
        ```
        """
        let draftMessage = ChatMessage(role: .assistant, content: draftMarkdown,
                                       metadata: ["herdrJournal": "\(fixture.server.id):91"])
        let followUp = ChatMessage(role: .assistant, content: "Actually, hold off on messaging Anna.")
        bot.messages = [ChatMessage(role: .user, content: "Message Anna"), draftMessage, followUp]

        // Initially open: draft + choice are in Needs Attention, Send is enabled.
        let initialCards = store.attentionCache.openCards(in: .bot(bot))
        #expect(Set(initialCards.map(\.kind)) == [.message, .choice])
        #expect(store.canSendDraft(draftMessage, at: 1, bot: bot, in: bot))
        #expect(DraftCardSendControl.resolve(store: store, message: draftMessage, target: .bot(botID: bot.id), index: 1).canSend)

        // Plain user reply closes the choice locally, but never closes the draft.
        bot.messages.append(ChatMessage(role: .user, content: "Let me check my calendar first."))
        #expect(store.attentionCache.openCards(in: .bot(bot)).map(\.kind) == [.message])
        #expect(store.canSendDraft(draftMessage, at: 1, bot: bot, in: bot))

        // Server withdraws the draft card via `card_life::feed` with `kind: "draft"`.
        let botID = bot.id.uuidString.lowercased()
        let json = """
        {"items":[],"more":false,"cards":[
          {"id":42,"bot":"\(botID)","journal":91,"card":0,"kind":"draft","state":"withdrawn","reason":"Withdrawn by the bot: Superseded by call","note":"Superseded by call","asked_ms":1800000000000,"kept":false},
          {"id":41,"bot":"\(botID)","journal":91,"card":0,"state":"open","reason":"Open","note":null,"asked_ms":1800000000000,"kept":false}
        ]}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let page = try decoder.decode(HerdrClient.TeamPage.self, from: Data(json.utf8))
        #expect(store.applyServerCards(page.cards, on: fixture.server))
        #expect(!store.applyServerCards(page.cards, on: fixture.server))

        // Draft is now closed: canSendDraft is false, performCardAction refuses, Needs Attention hides it.
        #expect(!store.canSendDraft(draftMessage, at: 1, bot: bot, in: bot))
        let draftBlock = try #require(ChatCardParser.parseVisibleReply(draftMessage.content)[1] as ChatBlock?)
        #expect(!store.performCardAction(target: .bot(botID: bot.id), sourceID: draftMessage.id, index: 1, expected: draftBlock))
        #expect(store.attentionCache.openCards(in: .bot(bot)).isEmpty)
        #expect(store.attentionCache.snapshot([:]).count == 0)

        let control = DraftCardSendControl.resolve(store: store, message: draftMessage, target: .bot(botID: bot.id), index: 1)
        #expect(!control.canEdit && !control.canSend)
        #expect(control.closure == .withdrawn("Superseded by call"))
        #expect(control.status == "Withdrawn by the bot: Superseded by call")

        // Mounted DraftCardView hides the Send button and shows the withdrawn badge & reason.
        guard case .draft(let draft) = draftBlock else { Issue.record("Expected draft block"); return }
        let view = DraftCardView(message: draftMessage, target: .bot(botID: bot.id), index: 1, draft: draft, shownContent: draftMessage.content)
        try await withMountedBlock(view.environmentObject(store), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Cancelled"))
            #expect(text.contains("Withdrawn by the bot: Superseded by call"))
            #expect(!text.contains("Send"))
        }
    }

    @Test func multiReplyDraftCardMatchesByServerDraftFields() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let bot = Bot(name: "Comms", backend: .herdr)
        store.bots = [bot]
        store.setHerdrServer(fixture.server.id, for: bot)

        let row = ChatMessage(
            role: .assistant,
            content: "```draft\nchannel: WhatsApp\nto: Anna\n\nFirst\n```\n\n```draft\nchannel: Slack\nto: #ops\n\nSecond\n```",
            metadata: ["herdrJournal": "\(fixture.server.id):101 \(fixture.server.id):102"]
        )
        bot.messages = [row]
        let botID = bot.id.uuidString.lowercased()
        let firstOptions = try #require(DraftCard(to: "Anna", body: "First", channel: "WhatsApp").approvedFields)
            .split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.joined()
        let secondOptions = try #require(DraftCard(to: "#ops", body: "Second", channel: "Slack").approvedFields)
            .split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.joined()
        let cards = [
            HerdrServerCard(
                id: 9, bot: botID, journal: 101, card: 0, state: "open",
                reason: "Open", note: nil,
                askedMs: 1_800_000_000_000, question: "WhatsApp to Anna: First",
                options: [firstOptions], kind: "draft"
            ),
            HerdrServerCard(
                id: 10, bot: botID, journal: 102, card: 0, state: "withdrawn",
                reason: "Withdrawn by the bot: Wrong channel", note: "Wrong channel",
                askedMs: 1_800_000_000_000, question: "Slack to #ops: Second",
                options: [secondOptions], kind: "draft"
            ),
        ]
        #expect(store.applyServerCards(cards, on: fixture.server))
        #expect(store.canSendDraft(row, at: 0, bot: bot, in: bot))
        #expect(!store.canSendDraft(row, at: 1, bot: bot, in: bot))
        #expect(ChoiceLifecycle.draftClosure(for: row, key: "draftSent.1") == .withdrawn("Wrong channel"))
        #expect(store.attentionCache.openCards(in: .bot(bot)).map(\.key) == ["draftSent.0"])
    }

    @Test func queuedDraftSendIsBlockedWhenWithdrawnBeforeDispatch() async throws {
        let backend = GroupBackend(name: "Comms")
        let server = HerdrServer(id: "s1", name: "Local", kind: .local, address: "http://127.0.0.1:8787")
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend },
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.saveHerdrServers([server])
        let source = ChatMessage(
            role: .assistant,
            content: "```draft\nchannel: WhatsApp\nto: Anna\n\nHi Anna.\n```",
            metadata: ["herdrJournal": "\(server.id):88"],
            turnState: .finished
        )
        let prior = ChatMessage(role: .user, content: "Earlier")
        let answer = ChatMessage(role: .assistant, content: "Working", isStreaming: true, metadata: [TurnKey.forUser: prior.id.uuidString])
        let bot = Bot(name: "Comms", backend: .herdr, messages: [source, prior, answer])
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)
        let turn = store.beginTurn(in: bot, bot: bot, assistant: answer)
        let expected = try #require(ChatCardParser.parseVisibleReply(source.content).first)
        #expect(store.performCardAction(target: .bot(botID: bot.id), sourceID: source.id, index: 0, expected: expected))
        let claim = try #require(store.turns.nextMessages.first)
        #expect(source.metadata["draftSent.0"] == "1")
        #expect(DraftCard.permitsLegacyDelivery(claim.bubble, in: bot))

        let fields = try #require(DraftCard(to: "Anna", body: "Hi Anna.", channel: "WhatsApp").approvedFields)
            .split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.joined()
        let withdrawn = HerdrServerCard(
            id: 11, bot: bot.id.uuidString.lowercased(), journal: 88, card: 0, state: "withdrawn",
            reason: "Withdrawn by the bot: Wrong channel", note: "Wrong channel",
            askedMs: 1_800_000_000_000, question: "WhatsApp to Anna: Hi Anna.", options: [fields], kind: "draft"
        )
        #expect(store.applyServerCards([withdrawn], on: server))
        #expect(!DraftCard.permitsLegacyDelivery(claim.bubble, in: bot))

        answer.isStreaming = false
        answer.turnState = .finished
        store.endTurn(turn.token)
        store.sendQueuedNextMessage()
        try await waitUntil { store.isIdle(bot) }
        #expect(backend.sent.all.isEmpty)
        #expect(store.turns.nextMessages.isEmpty)
        #expect(source.metadata["draftSent.0"] == nil)
        #expect(ChoiceLifecycle.draftClosure(for: source, key: "draftSent.0") == .withdrawn("Wrong channel"))
    }
}

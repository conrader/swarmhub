import Foundation
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized)
@MainActor struct DirectMentionTests {
    @Test func directMentionCandidatesExcludeHiddenAndArchivedAndDisambiguateDuplicates() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: namedDefaults())
        let main = Bot(name: "Jarvis", backend: .herdr)
        let multiWord = Bot(name: "Swarm Efficiency", backend: .herdr)
        let hidden = Bot(name: "Hidden Helper", backend: .herdr, isHidden: true)
        let archived = Bot(name: "Old Grok", backend: .herdr)
        archived.archivedMembers = ["Jarvis", "Atlas"]
        let dupA = Bot(name: "Atlas", backend: .herdr)
        let dupB = Bot(name: "Atlas", backend: .herdr)
        store.bots = [main, multiWord, hidden, archived, dupA, dupB]

        let candidates = store.directMentionMembers
        #expect(candidates.map(\.id) == [main.id, multiWord.id, dupA.id, dupB.id])
        #expect(candidates.map(\.name) == [
            "Jarvis",
            "Swarm Efficiency",
            "Atlas#\(dupA.id.uuidString.prefix(8).lowercased())",
            "Atlas#\(dupB.id.uuidString.prefix(8).lowercased())",
        ])
    }

    @Test func typedMentionSuggestionsAndCompletionCoverBarePrefixMultiWordAndEmails() {
        let names = ["Jarvis", "Swarm Efficiency", "Finance Controller"]

        // Bare '@' at start and after whitespace
        #expect(GroupRouting.typedMention(in: "@") == "")
        #expect(GroupRouting.typedMention(in: "ask @") == "")
        #expect(GroupRouting.suggestions(for: "", names: names) == names)

        // Prefix match, case-insensitive, mid-sentence
        #expect(GroupRouting.typedMention(in: "please ask @sw") == "sw")
        #expect(GroupRouting.suggestions(for: "sw", names: names) == ["Swarm Efficiency"])
        #expect(GroupRouting.typedMention(in: "please ask @SWARM E") == "SWARM E")
        #expect(GroupRouting.suggestions(for: "SWARM E", names: names) == ["Swarm Efficiency"])

        // Completion adds a trailing space and preserves leading text
        #expect(GroupRouting.complete("@", with: "Swarm Efficiency") == "@Swarm Efficiency ")
        #expect(GroupRouting.complete("ask @", with: "Swarm Efficiency") == "ask @Swarm Efficiency ")
        #expect(GroupRouting.complete("please ask @sw", with: "Swarm Efficiency") == "please ask @Swarm Efficiency ")

        // Non-triggers: emails, space immediately after '@', newline in partial
        #expect(GroupRouting.typedMention(in: "user@example.com") == nil)
        #expect(GroupRouting.typedMention(in: "mail user@sw") == nil)
        #expect(GroupRouting.typedMention(in: "@ ") == nil)
        #expect(GroupRouting.typedMention(in: "@sw\nnext line") == nil)

        // Trailing mention after an earlier email still triggers and completes only the trailing mention
        #expect(GroupRouting.typedMention(in: "cc user@example.com and @sw") == "sw")
        #expect(GroupRouting.complete("cc user@example.com and @sw", with: "Swarm Efficiency")
                == "cc user@example.com and @Swarm Efficiency ")
    }

    @Test func composerIsGroupChatDecouplesCopyFromMentionMembers() {
        let roster = [
            GroupRouting.Member(id: UUID(), name: "Jarvis"),
            GroupRouting.Member(id: UUID(), name: "Swarm Efficiency"),
        ]

        // Direct chat with mentionMembers still uses direct-chat streaming placeholder and follow-up help
        let directQueued = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: false, awaitingSteer: false, send: {}, stop: {},
            mentionMembers: roster, isGroupChat: false, recipient: "Jarvis"
        )
        #expect(directQueued.placeholder == "Queue the next message…")
        #expect(directQueued.followUpHelp == "Queue as the next message")

        let directSteer = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: true, awaitingSteer: false, send: {}, stop: {},
            mentionMembers: roster, isGroupChat: false, recipient: "Jarvis"
        )
        #expect(directSteer.placeholder == SteerCopy.placeholder)
        #expect(directSteer.followUpHelp == "Send into the current answer")

        let directAwaiting = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: false, awaitingSteer: true, send: {}, stop: {},
            mentionMembers: roster, isGroupChat: false, recipient: "Jarvis"
        )
        #expect(directAwaiting.placeholder == "Add a follow-up…")
        #expect(directAwaiting.followUpHelp == "Send follow-up when the bot starts")

        // Group chat uses group-chat copy
        let groupStreaming = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: false, awaitingSteer: false, send: {}, stop: {},
            mentionMembers: roster, isGroupChat: true, recipient: "Team"
        )
        #expect(groupStreaming.placeholder == "Message Team…")
        #expect(groupStreaming.followUpHelp == "Send follow-up to the selected group members")

        // Direct chat composer computes @ suggestions for bare '@' and mid-sentence prefix
        let bareAt = ComposerView(
            text: .constant("@"), attachments: .constant([]), isStreaming: false,
            send: {}, stop: {}, mentionMembers: roster, isGroupChat: false, recipient: "Jarvis"
        )
        #expect(bareAt.suggestions == roster)

        let prefixAt = ComposerView(
            text: .constant("ask @sw"), attachments: .constant([]), isStreaming: false,
            send: {}, stop: {}, mentionMembers: roster, isGroupChat: false, recipient: "Jarvis"
        )
        #expect(prefixAt.suggestions == [roster[1]])
    }

    @Test func chatViewShowsVisibleBotMentionSuggestionsAndExcludesHiddenBots() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        let jarvis = Bot(name: "Jarvis", backend: .herdr)
        let swarm = Bot(name: "Swarm Efficiency", backend: .herdr)
        let hidden = Bot(name: "Swarm Secret", backend: .herdr, isHidden: true)
        fixture.store.bots = [jarvis, swarm, hidden]
        fixture.store.open(jarvis)

        try await withAccessibleBlock(ChatView(bot: jarvis, initialDraft: "ask @sw").frame(width: 640, height: 480),
                                      fixture: fixture, size: .init(width: 640, height: 480)) { host in
            let visible = try await mountedText(host)
            #expect(visible.contains("@Swarm Efficiency"), "rendered: \(visible)")
            #expect(!visible.contains("@Swarm Secret"))
            #expect(element("@Swarm Efficiency", in: host) != nil)
            #expect(element("@Swarm Secret", in: host) == nil)
        }
    }
}

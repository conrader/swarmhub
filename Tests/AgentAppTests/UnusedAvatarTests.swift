import Foundation
import Testing
@testable import AgentApp

/// #todo-6734: a new bot starts with an avatar no other bot has, as long as there is one.
@Suite struct UnusedAvatarTests {
    private static func look(_ mark: AvatarMark) -> AvatarLook { .resolve(mark: mark, classic: .faceCoral, seed: "x") }
    private static func drawn(_ mark: AvatarMark) throws -> UnusedAvatar.Drawn {
        #expect(AvatarShape.isValid(mark.shape), "\(mark.shape)")
        let colour = try #require(AvatarColour(rawValue: mark.colour))
        return UnusedAvatar.Drawn(shape: mark.shape, colour: colour)
    }

    @Test func everyAvatarIsUsedOnceBeforeAnyRepeatsAndThenInTurn() throws {
        let palette = UnusedAvatar.paletteSize
        #expect(palette == 180 && UnusedAvatar.shapes.count == 18 && UnusedAvatar.colours.count == 10)
        var looks: [AvatarLook] = [], uses: [UnusedAvatar.Drawn: Int] = [:]
        for index in 0..<(palette * 3) {
            let mark = UnusedAvatar.mark(besides: looks, seed: "bot-\(index)")
            let drawn = try Self.drawn(mark)
            looks.append(Self.look(mark)); uses[drawn, default: 0] += 1
            let round = index / palette + 1
            #expect(uses.values.max() == round, "bot \(index + 1) is no avatar's use \(round + 1)")
            if index % palette == palette - 1 { #expect(uses.count == palette && uses.values.min() == round, "all \(palette) are used \(round) times") }
        }
    }

    @Test func theFirstBotsDifferInBothBodyAndColour() throws {
        var looks: [AvatarLook] = [], seen: [UnusedAvatar.Drawn] = []
        for index in 0..<UnusedAvatar.colours.count {
            let mark = UnusedAvatar.mark(besides: looks, seed: "bot-\(index)")
            let drawn = try Self.drawn(mark)
            looks.append(Self.look(mark)); seen.append(drawn)
        }
        #expect(Set(seen.map(\.body)).count == seen.count && Set(seen.map(\.colour)).count == seen.count)
    }

    @Test func wordsThatDrawTheSameAvatarAreTheSame() throws {
        // Grok's words and the picker's: one body each.
        #expect(UnusedAvatar.Drawn(shape: "hex", colour: .red) == UnusedAvatar.Drawn(shape: "hexagon", colour: .red))
        #expect(UnusedAvatar.Drawn(shape: "squircle", colour: .red) == UnusedAvatar.Drawn(shape: "tablet", colour: .red))
        // All but the red hexagon are taken, once by Grok's word for it: the last one left is found under any name.
        let all = UnusedAvatar.shapes.flatMap { shape in UnusedAvatar.colours.map { AvatarMark(shape: shape, colour: $0.rawValue) } }
        let free = AvatarMark(shape: "cat", colour: "cyan")
        let looks = all.filter { $0 != free && $0 != AvatarMark(shape: "hexagon", colour: "red") }.map(Self.look) + [Self.look(AvatarMark(shape: "hex", colour: "red"))]
        for seed in ["a", "b", "c"] { #expect(UnusedAvatar.mark(besides: looks, seed: seed) == free) }
    }

    @Test func afterTheLastUnusedOneTheLeastUsedComesNext() {
        let all = UnusedAvatar.shapes.flatMap { shape in UnusedAvatar.colours.map { AvatarMark(shape: shape, colour: $0.rawValue) } }
        let least = AvatarMark(shape: "ghost", colour: "green")
        let looks = (all + all.filter { $0 != least }).map(Self.look)
        #expect(UnusedAvatar.mark(besides: looks, seed: "a") == least)
    }

    @Test func aChosenWordStaysAndOnlyTheOtherIsPicked() throws {
        let blueStar = Self.look(AvatarMark(shape: "star", colour: "blue"))
        #expect(UnusedAvatar.mark(besides: [blueStar], seed: "a", shape: "star", colour: "blue") == AvatarMark(shape: "star", colour: "blue"), "both chosen: kept, also when taken")
        let star = UnusedAvatar.mark(besides: [blueStar], seed: "a", shape: "star")
        #expect(star.shape == "star" && star.colour != "blue")
        let blue = UnusedAvatar.mark(besides: [blueStar], seed: "a", colour: "blue")
        #expect(blue.colour == "blue" && AvatarKitMap.body(for: blue.shape).type != .star)
        #expect(UnusedAvatar.mark(besides: [], seed: "a", colour: "black").colour == "black", "black only when asked for")
        #expect(UnusedAvatar.mark(besides: [], seed: "a", shape: "nonsense", colour: "pink") == UnusedAvatar.mark(besides: [], seed: "a"), "unknown words choose nothing")
    }

    @Test func aPreferredMarkStaysOnlyWhileNoBotHasIt() {
        let hex = AvatarMark(shape: "hex", colour: "red")
        #expect(UnusedAvatar.mark(besides: [.classic(.faceCoral)], seed: "a", preferred: hex) == hex, "a classic avatar takes no mark")
        let other = UnusedAvatar.mark(besides: [.mark(shape: "hexagon", colour: .red)], seed: "a", preferred: hex)
        #expect(other != hex && Self.look(other) != .mark(shape: "hexagon", colour: .red))
    }

    @Test func twoMacsWithTheSameBotsChooseTheSame() {
        let looks: [AvatarLook] = [.mark(shape: "star", colour: .blue), .mark(shape: "blob", colour: .green), .classic(.fox)]
        #expect(UnusedAvatar.mark(besides: looks, seed: "bot") == UnusedAvatar.mark(besides: looks.reversed(), seed: "bot"))
    }

    // MARK: Where bots are created

    @MainActor private func makeStore() -> AppStore {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = []
        return store
    }

    @MainActor private func distinct(_ store: AppStore) throws -> Bool {
        let marks = try store.bots.map { bot in
            let mark = try #require(bot.avatarMark)
            return try Self.drawn(mark)
        }
        return Set(marks).count == marks.count
    }

    @Test @MainActor func newBotsNeverShareAnAvatar() throws {
        let store = makeStore()
        for index in 0..<30 { #expect(store.addBot(name: "Bot \(index)", persona: "", backend: .herdr, avatarName: nil) != nil) }
        // The editor shows the avatar it then creates.
        for index in 30..<40 {
            let fields = BotEditorFields.newAgent(mark: store.unusedAvatar(seed: "editor-\(index)"))
            let bot = try #require(store.addBot(name: "Bot \(index)", persona: "", backend: .herdr, avatarName: nil, avatar: fields.avatar))
            #expect(AvatarChoice(bot: bot) == fields.avatar)
        }
        let starters = ["one", "two", "three"].map { HerdrStarter(template: $0, name: "Starter \($0)", title: "", model: nil) }
        #expect(store.addHerdrStarters(starters, on: store.herdrServers[0]).count == 3)
        let allDiffer = try distinct(store)
        #expect(store.bots.count == 43 && allDiffer)
    }

    @Test @MainActor func aChosenAvatarIsKeptAndARemovedBotsIsFreeAgain() throws {
        let store = makeStore()
        let first = try #require(store.addBot(name: "First", persona: "", backend: .herdr, avatarName: nil, avatar: .mark(shape: "star", colour: "blue")))
        let same = try #require(store.addBot(name: "Same", persona: "", backend: .herdr, avatarName: nil, avatar: .mark(shape: "star", colour: "blue")))
        #expect(first.avatarMark == AvatarMark(shape: "star", colour: "blue") && same.avatarMark == first.avatarMark, "the person chose it twice")
        let classic = try #require(store.addBot(name: "Fox", persona: "", backend: .herdr, avatarName: .fox))
        #expect(classic.avatarMark == nil && classic.avatarName == .fox)
        let wanted = AvatarMark(shape: "star", colour: "blue")
        #expect(store.unusedAvatar(seed: "a", preferred: wanted) != wanted)
        store.bots.removeAll { $0 === first || $0 === same }
        #expect(store.unusedAvatar(seed: "a", preferred: wanted) == wanted)
    }

    @Test @MainActor func botsTheMainBotCreatesGetUnusedAvatarsUnlessItNamesOne() throws {
        let store = makeStore()
        let jarvis = Bot(name: "Jarvis", backend: .herdr)
        jarvis.avatarMark = AvatarMark(shape: "star", colour: "blue")
        store.bots = [jarvis]
        store.setCanManageBots(jarvis, true)
        let rows = (0..<6).map { "{\"op\":\"create_bot\",\"name\":\"Bot \($0)\"}" } + ["{\"op\":\"create_bot\",\"name\":\"Star\",\"avatar\":{\"shape\":\"star\"}}"]
        jarvis.messages = [ChatMessage(role: .assistant, content: "```swarmhub\n[\(rows.joined(separator: ","))]\n```")]
        for pending in store.pendingHerdrBots(for: jarvis) { #expect(store.createHerdrBot(pending, manager: jarvis) != nil) }
        let allDiffer = try distinct(store)
        #expect(store.bots.count == 8 && allDiffer)
        let star = try #require(store.bots.first { $0.name == "Star" }?.avatarMark)
        #expect(star.shape == "star" && star.colour != "blue")
        // The main bot copies the note's example, so the example names no avatar.
        let example = try #require(HerdrBotRequest.requests(in: AppStore.herdrCreationNote).first)
        #expect(example.shape == nil && example.colour == nil && AppStore.herdrCreationNote.contains("\"avatar\":{\"shape\""))
    }

    @Test func theWizardsMainBotKeepsItsLookUnlessABotOnTheServerHasIt() {
        let usual = GrokDefaultLook.mark(for: HerdrMainBotDraft.avatarSeed)
        let offer = HerdrOffer(programs: [])
        var alone = HerdrMainBotDraft(); alone.begin(offer: offer, bots: [])
        #expect(alone.avatar == .mark(shape: usual.shape, colour: usual.colour))
        let taken = HerdrSetupBot(id: UUID(), name: "Ada", isMain: false, look: Self.look(usual))
        var beside = HerdrMainBotDraft(); beside.begin(offer: offer, bots: [taken])
        #expect(beside.avatar != alone.avatar && beside.avatar != .unpicked)
    }
}

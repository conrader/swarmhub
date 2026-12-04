import Foundation
import Testing
@testable import AgentApp

/// SwarmHub for iPhone draws a bot from the look the Mac stores on the workspace (`/api/app/layout`), or from the bot id
/// alone while there is none. Both go through `AvatarLook.stored` (shared with the phone target); it must give the Mac's
/// own `Bot.avatarLook`, seed and motion for every kind of bot.
@Suite struct PhoneAvatarParityTests {
    private static func bots() -> [Bot] {
        let fresh = Bot(name: "Fresh", backend: .herdr)
        let classic = Bot(name: "Classic", backend: .herdr, avatarName: .robot)
        let face = Bot(name: "Face", backend: .herdr, avatarName: .faceSky)
        face.accentColor = "#FF263C"
        let chosen = Bot(name: "Chosen", backend: .herdr)
        chosen.avatarMark = AvatarMark(shape: "star", colour: "magenta")
        let odd = Bot(name: "Odd", backend: .herdr)
        odd.avatarMark = AvatarMark(shape: "nonsense", colour: "Blue")
        let imported = Bot(name: "Imported", backend: .herdr)
        imported.grokSourceID = "AbC-grok-source"
        imported.avatarMark = AvatarMark(shape: "nonsense", colour: "nonsense")
        return [fresh, classic, face, chosen, odd, imported]
    }

    /// The look as the Mac writes it and the phone reads it back: through JSON, as on the wire.
    private static func served(_ bot: Bot) throws -> ServerSidebarLayout.Look {
        let data = try JSONEncoder().encode(ServerSidebarLayout.Look(bot: bot))
        return try JSONDecoder().decode(ServerSidebarLayout.Look.self, from: data)
    }

    @Test func theStoredLookDrawsWhatTheMacDraws() throws {
        for bot in Self.bots() {
            let look = try Self.served(bot)
            let botID = SidebarLayoutSync.key(bot.id)
            let seed = AvatarLook.seed(stored: look.avatarSeed, botID: botID)
            #expect(seed == bot.avatarSeed, "\(bot.name)")
            #expect(AvatarLook.stored(avatarName: look.avatarName, mark: look.avatarMark, seed: seed) == bot.avatarLook, "\(bot.name)")
        }
    }

    @Test func withoutAStoredLookABotShowsTheMarkTheMacGivesItAtCreation() {
        let bot = Bot(name: "Fresh", backend: .herdr)
        let botID = SidebarLayoutSync.key(bot.id)
        let seed = AvatarLook.seed(stored: nil, botID: botID.uppercased())
        #expect(seed == bot.avatarSeed, "the server's id case does not matter")
        #expect(AvatarLook.stored(avatarName: nil, mark: nil, seed: seed) == bot.avatarLook)
    }

    @Test func aClassicLookTheMacDoesNotKnowFallsBackLikeTheMac() {
        #expect(AvatarLook.stored(avatarName: "faceMint", mark: nil, seed: "x") == .classic(.faceMint))
        #expect(AvatarLook.stored(avatarName: "nothing-like-it", mark: nil, seed: "x") == .classic(.faceCoral))
    }

    @Test func listMarksMoveByTheSidebarsRules() {
        let mark = AvatarLook.mark(shape: "blob", colour: .green)
        func mode(_ look: AvatarLook = mark, working: Bool = false, reduce: Bool = false, canIdle: Bool = true, celebrating: Bool = false) -> AvatarMotionMode {
            AvatarMotion.mode(look: look, context: .list, isWorking: working, isHovered: false, reduceMotion: reduce,
                              preference: .byContext, isCelebrating: celebrating, canIdle: canIdle)
        }
        #expect(mode() == .idle, "a list mark breathes and blinks while browsing")
        #expect(mode(working: true) == .working)
        #expect(mode(celebrating: true) == .celebrating)
        #expect(mode(working: true, reduce: true) == .still)
        #expect(mode(working: true, canIdle: false) == .still, "nothing moves while the app is in the background")
        #expect(mode(.classic(.robot), working: true) == .still, "a classic avatar never moves")
        #expect(AvatarFacing.sidebar == .right)
        let playback = AvatarMotion.playback(mode: .idle, context: .list, calm: false)
        #expect(playback.state == .default && playback.speed == 0.55)
    }

    @Test func aCompletionCelebratesOnceWithinTheCooldown() {
        let start = Date(timeIntervalSinceReferenceDate: 1000)
        var reactions = AvatarCompletions()
        let first = reactions.completed("a", now: start)
        let tooSoon = reactions.completed("a", now: start.addingTimeInterval(AvatarCompletions.cooldown - 1))
        let later = reactions.completed("a", now: start.addingTimeInterval(AvatarCompletions.cooldown + 1))
        let other = reactions.completed("b", now: start)
        #expect(first && !tooSoon && later && other)
        #expect(AvatarCompletions.duration == 2)
    }
}

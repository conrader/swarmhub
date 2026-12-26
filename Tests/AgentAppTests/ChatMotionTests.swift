import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// What moves, when, and what never does: the sent message, the travelling rows and the eyes of the standing bot.
@MainActor @Suite struct ChatMotionTests {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)

    // MARK: The sent message

    @Test func onlyAMessageJustSentTravels() {
        let old = UUID(), new = UUID()
        var log = MessageFlightLog()
        #expect(!log.flies([old], now: now), "A chat that opens does not fly in")
        log.launch(newest: new, before: old, windowShown: true, now: now)
        #expect(log.flies([new], now: now) && log.flies([old, new], now: now + 0.5), "Lines sent together share one bubble")
        #expect(!log.flies([old], now: now))
        #expect(!log.flies([new], now: now + MessageFlightLog.window + 0.1), "A message that left the queue later did not come from the box")
        log.landed([new])
        #expect(!log.flies([new], now: now), "One flight for each message")
    }

    @Test func nothingTravelsWhenNothingWasSentOrNobodyCanSeeIt() {
        let old = UUID(), new = UUID()
        var log = MessageFlightLog()
        log.launch(newest: old, before: old, windowShown: true, now: now)
        #expect(!log.flies([old], now: now), "Refused, or waiting in the queue")
        log.launch(newest: nil, before: nil, windowShown: true, now: now)
        log.launch(newest: new, before: old, windowShown: false, now: now)
        #expect(!log.flies([new], now: now), "The window is hidden")
    }

    @Test func landingAnotherMessageKeepsTheFlight() {
        let new = UUID()
        var log = MessageFlightLog()
        log.launch(newest: new, before: nil, windowShown: true, now: now)
        log.landed([UUID()])
        #expect(log.flies([new], now: now))
    }

    @Test func aSendIsWrappedAndNotChanged() {
        var newest: UUID?
        let sent = UUID()
        let result = MessageFlights.following(newest: { newest }) { newest = sent; return "result" }
        #expect(result == "result" && newest == sent)
        MessageFlights.log.landed([sent])
    }

    @Test func theFlightStartsAtTheTextOfTheMessageBox() {
        // A bubble at x 500, y 300 in a chat of 900 by 500 points: the column is 720 wide and starts at 90.
        let start = MessageFlightPath.start(in: CGRect(x: -500, y: -300, width: 900, height: 500))
        #expect(start.width == 90 + ReadingMetrics.gutter(for: 720) + 16 - 500)
        #expect(start.height == 200, "Its lower edge is the message box")
        let far = MessageFlightPath.start(in: CGRect(x: 0, y: 0, width: 900, height: 2_000))
        #expect(far.height == MessageFlightPath.longest && far.width == 0, "Never from further away, and never from the right")
        #expect(MessageFlightPath.start(in: CGRect(x: 0, y: -900, width: 900, height: 500)).height == 0)
        #expect(MessageFlightPath.start(in: nil) == CGSize(width: 0, height: 40))
    }

    // MARK: Rows and cards

    @Test func aRowTravelsToItsCardAndOnlyFadesWithReduceMotion() {
        let id = UUID()
        #expect(RowTravel.key(id, place: .working, reduceMotion: false) == RowTravel.key(id, place: .needsYou, reduceMotion: false))
        #expect(RowTravel.key(id, place: .working, reduceMotion: true) != RowTravel.key(id, place: .needsYou, reduceMotion: true))
        #expect(RowTravel.key(id, place: .working, reduceMotion: true) == RowTravel.key(id, place: .working, reduceMotion: true))
    }

    // MARK: The eyes

    @Test func theEyesFollowOnlyWhereThePoseDoesNotSpeak() {
        #expect(PointerFollow.follows(.resting, typing: false) && PointerFollow.follows(.needsYou, typing: false))
        #expect(!PointerFollow.follows(.working, typing: false) && !PointerFollow.follows(.asleep, typing: false))
        #expect(AvatarPose.allCases.allSatisfy { !PointerFollow.follows($0, typing: true) }, "It watches the person write")
    }

    @Test func theEyesFollowAMovingPointerAndThenRest() throws {
        var rule = PointerFollow()
        let eyes = CGPoint(x: 400, y: 100)
        #expect(rule.aim(pointer: CGPoint(x: 10, y: 10), eyes: eyes, inWindow: true, now: 0) == nil, "A pointer that only stands there")
        let right = try #require(rule.aim(pointer: CGPoint(x: 530, y: 320), eyes: eyes, inWindow: true, now: 1))
        #expect(right.x == 0.5 && right.y == -1, "Up on the screen is up for the eyes")
        #expect(rule.aim(pointer: CGPoint(x: 530, y: 320), eyes: eyes, inWindow: true, now: 1 + PointerFollow.rest) != nil)
        #expect(rule.aim(pointer: CGPoint(x: 530, y: 320), eyes: eyes, inWindow: true, now: 1.1 + PointerFollow.rest) == nil)
        let far = try #require(rule.aim(pointer: CGPoint(x: -9_000, y: -9_000), eyes: eyes, inWindow: true, now: 9))
        #expect(far.x == -1.2 && far.y == 1.2, "Never further than the eyes turn")
        #expect(rule.aim(pointer: CGPoint(x: 0, y: 0), eyes: eyes, inWindow: false, now: 9.1) == nil, "Outside the window")
    }
}

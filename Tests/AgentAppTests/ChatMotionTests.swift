import BotAvatarsKit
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

    private struct TravellingParts: View {
        @Namespace private var travel
        let id = UUID()
        var body: some View {
            VStack(alignment: .leading, spacing: 0) {
                Group {
                    // Not texts: theirs is the frame of the letters, and those pass each other even on one place.
                    Color.clear.frame(height: 46).accessibilityElement().accessibilityIdentifier("travel.parent")
                    Color.clear.frame(height: 120).accessibilityElement().accessibilityIdentifier("travel.helpers")
                }.modifier(RowTravel(id: id, place: .working, namespace: travel))
            }.frame(width: 264, height: 200, alignment: .top)
        }
    }

    @Test func theViewsOfOneRowTravelTogetherAndNotToOnePlace() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        try await withAccessibleBlock(TravellingParts(), fixture: fixture, size: .init(width: 264, height: 200)) { host in
            try await waitUntil(timeout: .seconds(4)) { element("travel.helpers", in: host) != nil }
            let parent = try #require(element("travel.parent", in: host)?.accessibilityFrame?())
            let helpers = try #require(element("travel.helpers", in: host)?.accessibilityFrame?())
            #expect(parent.height == 46 && helpers.height == 120)
            // Screen coordinates: up is larger.
            #expect(helpers.maxY <= parent.minY + 0.5, "\(helpers) stands under \(parent)")
        }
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
        let aimed1 = rule.aim(pointer: CGPoint(x: 10, y: 10), eyes: eyes, inWindow: true, now: 0)
        #expect(aimed1 == nil, "A pointer that only stands there")
        let aimed2 = rule.aim(pointer: CGPoint(x: 530, y: 320), eyes: eyes, inWindow: true, now: 1)
        let right = try #require(aimed2)
        #expect(right.x == 0.5 && right.y == -1, "Up on the screen is up for the eyes")
        let aimed5 = rule.aim(pointer: CGPoint(x: 530, y: 320), eyes: eyes, inWindow: true, now: 1 + PointerFollow.rest)
        #expect(aimed5 != nil)
        let aimed6 = rule.aim(pointer: CGPoint(x: 530, y: 320), eyes: eyes, inWindow: true, now: 1.1 + PointerFollow.rest)
        #expect(aimed6 == nil)
        let aimed3 = rule.aim(pointer: CGPoint(x: -9_000, y: -9_000), eyes: eyes, inWindow: true, now: 9)
        let far = try #require(aimed3)
        #expect(far.x == -1.2 && far.y == 1.2, "Never further than the eyes turn")
        let aimed4 = rule.aim(pointer: CGPoint(x: 0, y: 0), eyes: eyes, inWindow: false, now: 9.1)
        #expect(aimed4 == nil, "Outside the window")
    }

    @Test func theBotLooksUpAfterTheMessageThatWasSent() {
        var log = MessageFlightLog()
        #expect(!log.travels(now: now))
        let sent = UUID()
        log.launch(newest: sent, before: nil, windowShown: true, now: now)
        log.landed([sent])
        #expect(log.travels(now: now + 0.3) && !log.travels(now: now + 1))
    }

    @Test func theStandIsLowAndAHopStaysInsideIt() {
        #expect(ChatBotStand.height <= 28, "Half of the 56 points it took before (#todo-6756)")
        // The kit draws a hop on a canvas larger than the avatar. Its top edge, measured from the top of the stand:
        let above = ChatBotStand.size * ((BOT_AVATAR_OVERSCAN - 1) / 2 + BOT_AVATAR_RISE)
        #expect(ChatBotStand.height + ChatBotStand.drop - ChatBotStand.size - above >= 0, "A hop never reaches into the messages")
    }
}

/// The work is said once: by the bot on the message box. The chat keeps count, the plan card keeps the steps.
@MainActor @Suite struct SayItOnceTests {
    private let start = Date(timeIntervalSinceReferenceDate: 1_000)

    private func plan(_ statuses: [TodoStepStatus], intro: String? = "Checking the numbers", phase: TurnPlan.Phase = .live, helpers: Int = 0) -> TurnPlan {
        TurnPlan(intro: intro, steps: statuses.enumerated().map { TodoStep(title: "Step \($0.offset)", status: $0.element) }, phase: phase, helpers: helpers)
    }

    private func working(_ line: String) -> ChatStanding {
        var facts = ChatFacts()
        facts.works = true; facts.workingLine = line
        return ChatStanding(facts)
    }

    @Test func theBotSaysTheSentenceOfItsPlanAndTroubleComesFirst() {
        let standing = working("Reading a file")
        #expect(standing.status(of: "Quill", sleeping: false) == "Reading a file")
        #expect(standing.status(of: "Quill", sleeping: false, plan: plan([.inProgress])) == "Checking the numbers")
        #expect(standing.status(of: "Quill", sleeping: false, plan: plan([.inProgress], intro: nil)) == "Reading a file")
        #expect(working("Connection lost").status(of: "Quill", sleeping: false, plan: plan([.inProgress]), lineMatters: true) == "Connection lost")
        #expect(standing.status(of: "Quill", sleeping: false, plan: plan([.done], phase: .ended)) == "Reading a file", "A plan that is over says nothing")
    }

    @Test func aWaitingPlanIsSaidByTheBotUnlessThePersonIsNeeded() {
        let waiting = plan([.done, .inProgress], phase: .waiting, helpers: 2)
        #expect(ChatStanding(ChatFacts()).status(of: "Quill", sleeping: false, plan: waiting) == waiting.waitingLabel(locale: L10n.renderLocale))
        var facts = ChatFacts()
        facts.need = .sleep(names: "Quill")
        #expect(ChatStanding(facts).status(of: "Quill", sleeping: false, plan: waiting) == L10n.tr("%@ waits for you", "Quill"))
    }

    @Test func theChatOnlyKeepsCountAndThenSaysHowLongItTook() {
        var activity = ToolActivity()
        #expect(ActivityCopy.runningLine(nil) == L10n.tr("Started") && ActivityCopy.runningLine(activity) == L10n.tr("Started"))
        activity.apply(.init(phase: .started, name: "read_file", preview: "notes.md", callID: "1"), at: start + 1)
        #expect(!ActivityCopy.runningLine(activity).contains("notes.md") && !ActivityCopy.runningLine(activity).contains(ActivityCopy.label("read_file")))
        activity.apply(.init(phase: .completed, name: "read_file", callID: "1"), at: start + 9)
        activity.apply(.init(phase: .started, name: "terminal", callID: "2"), at: start + 10)
        activity.apply(.init(phase: .completed, name: "terminal", callID: "2"), at: start + 31)
        activity.finish(at: start + 31)
        #expect(ActivityCopy.summary(activity, since: start) == L10n.tr("Worked for %@, %@", "31 s", TurnPlan.stepsLabel(2, locale: L10n.renderLocale)))
        #expect(ActivityCopy.summary(ToolActivity(), since: start) == nil)
    }

    @Test func theCardShowsOnlyStepsNothingTurnsAndASmallWindowKeepsThreeRows() {
        let tall = LiveChecklistView.style(tint: .app, low: false), low = LiveChecklistView.style(tint: .app, low: true)
        #expect(tall.saysOnlySteps && low.saysOnlySteps && !tall.turns && !low.turns)
        #expect(tall.rows == nil && low.rows == 3 && low.limit < tall.limit)
    }

    @Test func aFinishedStepOfThePlanHopsAndAToolCallOnlyWithoutOne() {
        let store = AppStore(storeURL: FileManager.default.temporaryDirectory.appending(path: "hops-\(UUID().uuidString)/store.json"), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults()), bot = UUID()
        func hops(_ change: () -> Void) -> Int {
            let before = AvatarReactions.shared.steps(of: bot).finished
            change()
            return AvatarReactions.shared.steps(of: bot).finished - before
        }
        #expect(hops { store.toolFinished(botID: bot) } == 1)
        #expect(hops { store.showLivePlan(plan([.done, .inProgress, .pending]), over: false, botID: bot) } == 0, "Steps done before the plan was known")
        #expect(hops { store.toolFinished(botID: bot) } == 0, "The plan's steps count now")
        #expect(hops { store.showLivePlan(plan([.done, .done, .inProgress]), over: false, botID: bot) } == 1)
        #expect(hops { store.showLivePlan(plan([.done, .done, .inProgress]), over: false, botID: bot) } == 0)
    }
}

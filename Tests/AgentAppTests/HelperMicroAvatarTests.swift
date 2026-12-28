import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// A helper's row begins with its bot's own small face; the ring round it or the badge on its corner says what the helper does.
@MainActor struct HelperMicroAvatarTests {
    private static let parent = HerdrClient.AgentRef(address: "t1", createdMs: 1)

    private func helper(_ state: String = "live", _ status: String? = nil, answered: Bool? = nil) -> HerdrClient.Helper {
        .init(address: "t9", createdMs: 2, name: "Fix CI", task: "Run CI", state: state, status: status.map { .init(state: $0) }, answered: answered)
    }

    private func bot(_ colour: AvatarColour) -> Bot {
        let bot = Bot(name: "Parent", backend: .herdr)
        bot.avatarMark = AvatarMark(shape: "hexagon", colour: colour.rawValue)
        return bot
    }

    // MARK: State

    @Test func aHelpersMarkFollowsItsState() {
        #expect(helper("live", "working").mark == .working)
        #expect(helper("live", "working", answered: true).mark == .working, "a follow-up runs after an earlier answer")
        #expect(helper("live", "blocked", answered: true).mark == .needsYou)
        #expect(helper("live", "error").mark == .failed)
        #expect(helper("live", "idle", answered: true).mark == .answered && helper("gone", answered: true).mark == .answered)
        #expect(helper().mark == .idle && helper("live", "done").mark == .idle)
        #expect(helper("finished").mark == .ended && helper("gone", "working").mark == .ended)
    }

    @Test func aProgramsOwnSessionUsesTheSameMarks() {
        func mark(_ state: String) -> HelperMark {
            HerdrClient.NativeThread(id: "x", parent: "root", name: "Review", model: nil, createdMs: 2, state: state, task: "", reply: "").mark
        }
        #expect(["working", "answered", "error", "stopped", "finished", "unheard-of"].map(mark) == [.working, .answered, .failed, .ended, .ended, .ended])
    }

    @Test func everyBadgeHasItsOwnSymbolAndThePoseFollows() {
        let badges = HelperMark.allCases.compactMap(\.badge)
        #expect(Set(badges).count == badges.count && badges.allSatisfy { NSImage(systemSymbolName: $0, accessibilityDescription: nil) != nil })
        #expect(HelperMark.working.badge == nil && HelperMark.idle.badge == nil, "work is the ring; a starting helper is the face alone")
        #expect(HelperMark.allCases.map(\.pose) == [.working, .resting, .needsYou, .resting, .asleep, .resting])
    }

    @Test func theRingTurnsOnlyWhereMarksMayMove() {
        #expect(HelperMark.turn(preference: .byContext, reduceMotion: false, canMove: true) == 8)
        #expect(HelperMark.turn(preference: .calm, reduceMotion: false, canMove: true) == 16)
        #expect(HelperMark.turn(preference: .off, reduceMotion: false, canMove: true) == nil)
        #expect(HelperMark.turn(preference: .byContext, reduceMotion: true, canMove: true) == nil)
        #expect(HelperMark.turn(preference: .byContext, reduceMotion: false, canMove: false) == nil)
        let diameter = SidebarMetrics.helperMark + 2 * HelperMarkFrame.ringRoom
        let around = HelperWorkRing.dash(diameter).reduce(0, +) * CGFloat(HelperWorkRing.dots)
        #expect(abs(around - .pi * (diameter - HelperWorkRing.line)) < 0.001, "a whole number of dots, so the turning ring has no seam")
    }

    // MARK: Pixels

    /// How many square points left of `width` have `hue`. Text and the row's own greys have too little colour to count.
    private static func ink(_ image: NSBitmapImageRep, hue: CGFloat, width: CGFloat, scale: CGFloat) -> CGFloat {
        var count: CGFloat = 0
        for x in 0..<min(image.pixelsWide, Int(width * scale)) {
            for y in 0..<image.pixelsHigh {
                guard let colour = image.colorAt(x: x, y: y)?.usingColorSpace(.sRGB), colour.alphaComponent > 0.5,
                      colour.saturationComponent > 0.3, colour.brightnessComponent > 0.4 else { continue }
                let away = abs(colour.hueComponent - hue)
                if min(away, 1 - away) < 0.035 { count += 1 }
            }
        }
        return count / (scale * scale)
    }

    private static func hue(_ hex: String) throws -> CGFloat {
        let colour = try #require(AvatarLook.accent(hex))
        return try #require(NSColor(colour).usingColorSpace(.sRGB)).hueComponent
    }

    private func row(_ helper: HerdrClient.Helper, of bot: Bot) async throws -> NSBitmapImageRep {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = [bot]
        let session = SidebarHelperSession(id: HerdrHelperParent(botID: bot.id).selection(for: helper), helper: helper, core: "c", depth: 0, hasChildren: false,
                                           branch: HelperBranch(core: "c", owner: Self.parent, child: helper.ref, groupRuntime: nil), folded: false)
        let view = HerdrHelperRow(bot: bot, row: session, selected: false, open: {}).environmentObject(store).background(AppColor.sidebar)
        let data = try #require(await SnapshotRenderer.png(view, size: NSSize(width: 236, height: HerdrHelperRow.height), scale: 2, scheme: .dark))
        return try #require(NSBitmapImageRep(data: data))
    }

    /// The face's column ends where the name begins.
    private static let column: CGFloat = 5 + SidebarMetrics.helperMark + 6

    @Test func theRowShowsItsOwnBotsFace() async throws {
        let blue = try Self.hue(AvatarColour.blue.hex), orange = try Self.hue(AvatarColour.orange.hex)
        let parent = bot(.blue)
        let first = try await row(helper(), of: parent)
        #expect(Self.ink(first, hue: blue, width: Self.column, scale: 2) > 80)
        #expect(Self.ink(first, hue: orange, width: Self.column, scale: 2) == 0)
        parent.avatarMark = AvatarMark(shape: "hexagon", colour: AvatarColour.orange.rawValue)
        let changed = try await row(helper(), of: parent)
        #expect(Self.ink(changed, hue: orange, width: Self.column, scale: 2) > 80, "a new look for the bot is a new look for its helpers")
        #expect(Self.ink(changed, hue: blue, width: Self.column, scale: 2) == 0)
    }

    @Test func eachStateHasItsBadgeAndKeepsTheFace() async throws {
        let parent = bot(.violet), violet = try Self.hue(AvatarColour.violet.hex)
        func dark(_ tone: FactChipTone) throws -> CGFloat { try Self.hue(String(format: "#%06X", tone.tint.dark)) }
        let tones: [(FactChipTone, CGFloat)] = [(.good, try dark(.good)), (.caution, try dark(.caution)), (.failure, try dark(.failure))]
        let cases: [(HerdrClient.Helper, FactChipTone?)] = [(helper("live", "idle", answered: true), .good), (helper("live", "blocked"), .caution),
                                                            (helper("live", "error"), .failure), (helper("finished"), nil), (helper(), nil)]
        for (helper, shown) in cases {
            let image = try await row(helper, of: parent)
            #expect(Self.ink(image, hue: violet, width: Self.column, scale: 2) > 60, "\(helper.mark): the face")
            for (tone, hue) in tones {
                let ink = Self.ink(image, hue: hue, width: Self.column, scale: 2)
                #expect(tone == shown ? ink > 15 : ink < 3, "\(helper.mark): \(tone) \(ink)")
            }
        }
    }

    @Test func theRingStandsOutsideTheFaceAndNothingMovesTheName() async throws {
        let size = SidebarMetrics.helperMark, orange = try Self.hue(AvatarColour.orange.hex)
        for mark in HelperMark.allCases {
            #expect(NSHostingView(rootView: HelperBotAvatar(bot: bot(.blue), mark: mark)).fittingSize == CGSize(width: size, height: size), "\(mark)")
        }
        func beside(_ mark: HelperMark) async throws -> CGFloat {
            let view = Color.clear.frame(width: size, height: size)
                .modifier(HelperMarkFrame(mark: mark, size: size, colour: Color(red: 1, green: 0.404, blue: 0), turn: nil))
                .padding(.leading, HelperMarkFrame.ringRoom).frame(width: 40, height: 40, alignment: .leading).background(.black)
            let data = try #require(await SnapshotRenderer.png(view, size: NSSize(width: 40, height: 40), scale: 2, scheme: .dark))
            return Self.ink(try #require(NSBitmapImageRep(data: data)), hue: orange, width: HelperMarkFrame.ringRoom, scale: 2)
        }
        #expect(try await beside(.working) > 1)
        #expect(try await beside(.answered) == 0)
    }

    /// The unbroken bands of grey ink between two columns, top to bottom, in points: one for each line of text there.
    private static func lines(_ image: NSBitmapImageRep, _ columns: Range<CGFloat>, scale: CGFloat) -> [ClosedRange<CGFloat>] {
        var bands: [ClosedRange<Int>] = []
        for y in 0..<image.pixelsHigh {
            let inked = (Int(columns.lowerBound * scale)..<Int(columns.upperBound * scale)).contains { x in
                guard let colour = image.colorAt(x: x, y: y)?.usingColorSpace(.sRGB) else { return false }
                return colour.brightnessComponent > 0.35 && colour.saturationComponent < 0.3
            }
            guard inked else { continue }
            if let last = bands.last, last.upperBound == y { bands[bands.count - 1] = last.lowerBound...(y + 1) } else { bands.append(y...(y + 1)) }
        }
        return bands.map { CGFloat($0.lowerBound) / scale...CGFloat($0.upperBound) / scale }
    }

    /// #todo-6765: a running time hung a line below the name and pushed the state another line down.
    @Test func nameTimeAndTerminalShareOneLineAndTheStateFollowsDirectly() async throws {
        let started = UInt64((Date().timeIntervalSince1970 - 748) * 1000)
        let working = HerdrClient.Helper(address: "t9", createdMs: started, name: "fix-ci", modelLabel: "Opus 5.6", sidebarSummary: "Read · flame.png",
                                         state: "live", status: .init(state: "working"))
        let parent = bot(.blue), image = try await row(working, of: parent)
        let left = Self.lines(image, Self.column..<62, scale: 2), time = Self.lines(image, 160..<207, scale: 2), button = Self.lines(image, 213..<233, scale: 2)
        try #require(left.count == 2 && time.count == 1 && button.count == 1, "\(left) \(time) \(button)")
        #expect(abs(time[0].upperBound - left[0].upperBound) <= 0.5, "the name and the time stand on one baseline")
        let middle = { (line: ClosedRange<CGFloat>) in (line.lowerBound + line.upperBound) / 2 }
        #expect(abs(middle(button[0]) - middle(time[0])) <= 1.5, "the terminal button is on the same line")
        #expect(left[1].lowerBound - left[0].upperBound < 10, "no empty line between the name and the state")
        #expect(HerdrHelperRow.height - left[1].upperBound < 10, "nor under the state")
    }

    /// #todo-6702: a helper has its bot's face, a script under the same bot has a dot.
    @Test func aHelperHasAFaceAndAScriptHasADot() async throws {
        let parent = bot(.orange), orange = try Self.hue(AvatarColour.orange.hex)
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = [parent]
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let agent = try decoder.decode(HerdrClient.Agent.self, from: Data(#"""
            {"address":"t1","created_ms":1,"name":"a","state":"live","status":{"state":"working"},"background_only":true,
             "background_commands":[{"id":"b1","command":"npm run dev"}]}
            """#.utf8))
        store.herdrAgentPresence[parent.id] = HerdrAgentPresence(server: store.herdrServer(for: parent), agent: agent)
        try #require(store.backgroundCommands(of: parent).count == 1)
        func under(expanded: Bool) async throws -> NSBitmapImageRep {
            store.setSessionsExpanded(expanded, for: parent)
            let view = VStack(spacing: 0) { SidebarBotSessions(bot: parent, groups: []) { _ in Color.clear.frame(height: 30) } }
                .environmentObject(store).frame(width: 236, height: 70, alignment: .top).background(AppColor.sidebar)
            let data = try #require(await SnapshotRenderer.png(view, size: NSSize(width: 236, height: 70), scale: 2, scheme: .dark))
            return try #require(NSBitmapImageRep(data: data))
        }
        /// Bright pixels below the bot's own row.
        func ink(_ image: NSBitmapImageRep) -> Int {
            var count = 0
            for x in 60..<image.pixelsWide {
                for y in 62..<image.pixelsHigh where (image.colorAt(x: x, y: y)?.usingColorSpace(.sRGB)?.brightnessComponent ?? 0) > 0.4 { count += 1 }
            }
            return count
        }
        let open = try await under(expanded: true), folded = try await under(expanded: false)
        #expect(ink(open) > 60 && ink(folded) == 0, "the script stands under the bot and folds with its helpers")
        #expect(Self.ink(open, hue: orange, width: 236, scale: 2) < 3, "a script has no face")
        #expect(Self.ink(try await row(helper(), of: parent), hue: orange, width: Self.column, scale: 2) > 80, "a helper keeps its face")
    }
}

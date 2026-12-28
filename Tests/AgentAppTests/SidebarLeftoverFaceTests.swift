import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// A moving face is the one part of a chat's row that is an AppKit view with a picture of its own. In 0.8.260 the face of
/// a row that had left stood on the line beside another bot's helpers, without a name (#todo-6950).
@MainActor @Suite(.serialized) struct SidebarLeftoverFaceTests {
    @Observable final class Rows { var ids: [Int]; init(_ ids: [Int]) { self.ids = ids } }

    private struct Faces: View {
        let rows: Rows
        var body: some View {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(rows.ids, id: \.self) { _ in
                        AvatarLiveMark(type: .hexagon, colourHex: "#54B9A6", size: SidebarMetrics.mark, seed: 0.2, facing: .down,
                                       playback: AvatarMotion.playback(mode: .working, context: .list, calm: false))
                            .frame(height: SidebarMetrics.rowHeight).transition(.opacity)
                    }
                }
            }.frame(width: 264, height: 276)
        }
    }

    private func faces(in view: NSView) -> [NSView] {
        (String(describing: type(of: view)) == "BotAvatarNSView" ? [view] : []) + view.subviews.flatMap { faces(in: $0) }
    }

    private func shown(in host: NSView) -> [NSView] {
        faces(in: host).filter { !$0.isHiddenOrHasHiddenAncestor && !$0.visibleRect.isEmpty }
    }

    /// Lets the test hold the view, as SwiftUI did, and asks what it still shows.
    @Test func theFaceOfARowThatLeftShowsNothingWhoeverStillHoldsIt() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }, rows = Rows([1, 2, 3])
        fixture.store.launchWorkEnabled = false
        try await withMountedBlock(Faces(rows: rows), fixture: fixture, size: .init(width: 264, height: 276)) { host in
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 }
            let held = shown(in: host).sorted { $0.convert($0.bounds, to: host).midY < $1.convert($1.bounds, to: host).midY }
            withAnimation(.easeOut(duration: 0.1)) { rows.ids = [1, 3] }
            try await waitUntil(timeout: .seconds(5)) { held.contains(where: \.isHidden) }
            #expect(held.map(\.isHidden) == [false, true, false], "only the row that left")
            #expect(shown(in: host).count == 2)

            withAnimation(.easeOut(duration: 0.1)) { rows.ids = [1, 2, 3] }
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 }
        }
    }

    @Test func aFaceThatScrollsAwayIsThereAgainOnReturn() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }, rows = Rows(Array(0..<80))
        fixture.store.launchWorkEnabled = false
        try await withMountedBlock(Faces(rows: rows), fixture: fixture, size: .init(width: 264, height: 276)) { host in
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count >= 6 }
            let initialTop = shown(in: host)
            let scroll = try #require(initialTop.first?.enclosingScrollView)
            @MainActor func go(to y: CGFloat) {
                scroll.contentView.scroll(to: CGPoint(x: 0, y: y))
                scroll.reflectScrolledClipView(scroll.contentView)
            }
            go(to: 50 * SidebarMetrics.rowHeight)
            try await waitUntil(timeout: .seconds(5)) {
                let live = Set(shown(in: host).map(ObjectIdentifier.init))
                return scroll.contentView.bounds.minY > 0
                    && live.count >= 6
                    && initialTop.contains { !live.contains(ObjectIdentifier($0)) || $0.isHidden }
            }
            go(to: 0)
            try await waitUntil(timeout: .seconds(5)) { scroll.contentView.bounds.minY <= 0 && shown(in: host).count >= 6 }
        }
    }

    /// The list of the report: a bot with helpers under it, and the row of another working bot that leaves.
    @Test func everyFaceInTheListStandsOnTheRowOfABot() async throws {
        let priorMotion = AvatarMotionSettings.shared.probeOverride
        AvatarMotionSettings.shared.probeOverride = .byContext
        AvatarActivity.shared.setCanIdleOverride(true)
        defer {
            AvatarMotionSettings.shared.probeOverride = priorMotion
            AvatarActivity.shared.setCanIdleOverride(nil)
        }
        let fixture = ServerFixture { _ in (404, [:]) }, store = fixture.store
        store.launchWorkEnabled = false
        let bots = ["Oskar", "Teal", "Cinemax"].map { Bot(name: $0, backend: .herdr) }
        store.bots = bots
        store.selectedBot = nil
        for (index, bot) in bots.enumerated() {
            store.herdrHelpers[bot.id] = .init(core: "c", parent: .init(address: "t\(index)", createdMs: 1), helpers: ["first", "second"].enumerated().map { number, name in
                .init(address: "t\(index)-\(number)", createdMs: UInt64(number + 2), name: "\(bot.name) \(name)", state: "live", status: .init(state: "working"))
            })
        }
        let size = CGSize(width: SidebarMetrics.width.ideal, height: 900)
        let view = SidebarView(selection: .constant(nil)).frame(width: size.width, height: size.height)
        try await withAccessibleBlock(view, fixture: fixture, size: size) { host in
            // Only the bots' own faces move; the small ones of their helpers are drawings without a view.
            @MainActor func check(_ names: [String]) throws {
                let window = try #require(host.window)
                for name in names {
                    let row = try #require(element("sidebar.bot." + name, in: host)?.accessibilityFrame?(), "\(name)")
                    let on = shown(in: host).filter { face in
                        let frame = window.convertToScreen(face.convert(face.bounds, to: nil))
                        return row.contains(CGPoint(x: frame.midX, y: frame.midY))
                    }
                    #expect(on.count == 1, "\(name) has its one face")
                }
                #expect(shown(in: host).count == names.count, "and there is no face without a row")
            }
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 && element("Helper Cinemax second, Working", in: host) != nil }
            try check(["Oskar", "Teal", "Cinemax"])
            store.bots.removeAll { $0.name == "Teal" }
            try await waitUntil(timeout: .seconds(5)) { element("sidebar.bot.Teal", in: host) == nil && shown(in: host).count == 2 }
            // The rows under it are still on their way up.
            try await Task.sleep(for: .seconds(1))
            try check(["Oskar", "Cinemax"])
        }
    }

    // MARK: While SwiftUI still holds the view (#todo-7178)

    @Observable final class Sidebar { var ids = [1, 2, 3]; var mode = AvatarMotionMode.working; var top: CGFloat = 0 }

    /// Rows as the list has them: the mark with its two layers, in a row that travels.
    private struct TravellingFaces: View {
        let scene: Sidebar
        @Namespace private var travel
        var body: some View {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    Color.clear.frame(height: scene.top)
                    ForEach(scene.ids, id: \.self) { id in
                        AvatarMarkView(shape: "hex", colour: .gray, size: SidebarMetrics.mark, mode: scene.mode, seed: "\(id)", context: .list)
                            .frame(height: SidebarMetrics.rowHeight)
                            .modifier(RowTravel(id: UUID(uuidString: "00000000-0000-0000-0000-00000000000\(id)")!, place: .working, namespace: travel))
                    }
                }
            }.frame(width: 264, height: 276)
        }
    }

    /// Far longer than a test waits, so that a face that is gone did not wait for the end of the fade.
    private static let endless = Animation.linear(duration: 120)

    @Test func aFaceGoesWhenItsRowBeginsToLeaveAndNotWhenTheFadeEnds() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }, scene = Sidebar()
        fixture.store.launchWorkEnabled = false
        try await withMountedBlock(TravellingFaces(scene: scene), fixture: fixture, size: .init(width: 264, height: 276)) { host in
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 }
            withAnimation(Self.endless) { scene.ids = [1, 3] }
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 2 }
            withAnimation(.easeOut(duration: 0.1)) { scene.ids = [1, 2, 3] }
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 }
        }
    }

    /// The window goes to the back and comes to the front again while the rows move: every mark changes its layer.
    @Test func aMarkThatChangesItsLayerWhileItsRowMovesLeavesNoSecondFace() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }, scene = Sidebar()
        fixture.store.launchWorkEnabled = false
        try await withMountedBlock(TravellingFaces(scene: scene), fixture: fixture, size: .init(width: 264, height: 276)) { host in
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 }
            withAnimation(Self.endless) { scene.mode = .still; scene.top = 26 }
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).isEmpty }
            withAnimation(Self.endless) { scene.mode = .idle; scene.top = 0 }
            try await waitUntil(timeout: .seconds(5)) { shown(in: host).count == 3 }
            try await Task.sleep(for: .milliseconds(300))
            #expect(shown(in: host).count == 3, "one face for each row")
        }
    }
}

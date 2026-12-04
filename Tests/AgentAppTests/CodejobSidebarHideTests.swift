import Foundation
import Testing
@testable import AgentApp

/// sb-codejob workers under a bot in the sidebar. The server reports an ended job for 15 minutes; the sidebar hid
/// finished helper sessions after the setting's delay but showed every ended job for all those 15 minutes, so a busy
/// bot's list grew past the window.
@MainActor @Suite struct CodejobSidebarHideTests {
    private func job(_ owner: UUID, _ letter: Character, _ state: HerdrClient.CodejobActivity.Job.State, label: String) -> HerdrClient.CodejobActivity.Job {
        state == .ended
            ? .init(owner: owner, job: String(repeating: letter, count: 64), state: .ended, provider: nil, label: label, exitCode: 0, minutes: 2.4)
            : .init(owner: owner, job: String(repeating: letter, count: 64), state: state, provider: .codex, label: label)
    }

    @Test func anEndedJobHidesAfterTheSettingsDelayAndAWorkingOneStays() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "SwarmHub", backend: .herdr)
        store.bots = [bot]
        let server = store.herdrServer(for: bot)
        var clock = Date(timeIntervalSince1970: 1_000_000)
        store.now = { clock }
        #expect(store.autoHideFinishedHelpers && store.autoHideFinishedHelpersMinutes == 5)
        func read(_ jobs: [HerdrClient.CodejobActivity.Job]) {
            store.herdrCodejobReads[server.id] = .init(server: server, hosts: [.init(host: "ovh", complete: true, jobs: jobs)], observed: .now)
        }
        func shown() -> [String] { store.sidebarCodejobs[bot.id]?.map(\.job.title) ?? [] }

        read([job(bot.id, "a", .working, label: "comms-next-turn"), job(bot.id, "b", .ended, label: "1624-mac")])
        #expect(shown() == ["comms-next-turn", "1624-mac"], "a job that just ended shows")

        clock += 6 * 60
        read([job(bot.id, "a", .working, label: "comms-next-turn"), job(bot.id, "b", .ended, label: "1624-mac"),
              job(bot.id, "c", .ended, label: "1624-opus")])
        #expect(shown() == ["comms-next-turn", "1624-opus"], "ended 6 minutes ago: hidden; ended just now: shown; working: stays")

        // A failed read does not make an old ended job new again.
        store.herdrCodejobReads[server.id] = .init(server: server, hosts: nil, observed: .now)
        read([job(bot.id, "a", .working, label: "comms-next-turn"), job(bot.id, "b", .ended, label: "1624-mac")])
        #expect(shown() == ["comms-next-turn"])

        // With hiding off, ended jobs stay for as long as the server reports them.
        store.setAutoHideFinishedHelpers(false)
        #expect(shown() == ["comms-next-turn", "1624-mac"])
    }
}

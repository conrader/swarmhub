import Foundation
import Testing
@testable import AgentApp

// One server (0.8.154): bots live on one machine. A saved install with several servers keeps the one holding the
// bots; the others are kept, unused, as retired records. Nothing in the app adds a second server any more.

@MainActor private func oneServerStore(_ defaults: UserDefaults = isolatedDefaults(), keys: InMemoryKeyStore = InMemoryKeyStore()) -> AppStore {
    AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: defaults)
}

private let thisMac = HerdrServer(id: HerdrServer.defaultID, name: "This Mac", kind: .local, address: HerdrServer.loopback(port: 8787))
private let dmt = HerdrServer(id: "dmt1", name: "dmt", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "dmt.example.com", sshUser: "konrad")
private let ovh = HerdrServer(id: "ovh1", name: "ovh", kind: .address, address: "http://127.0.0.1:8790")

/// A store whose saved list is `servers` and whose bots are bound as given (`nil`: no binding of its own, so the
/// first server), as an older build left them; the one-time migration has not run on it yet.
@MainActor private func olderInstall(_ servers: [HerdrServer], bots: [(name: String, server: String?, main: Bool)],
                                     keys: InMemoryKeyStore = InMemoryKeyStore()) -> (AppStore, [Bot]) {
    let store = oneServerStore(keys: keys)
    store.saveHerdrServers(servers)
    for server in servers { store.setHerdrToken("token-\(server.id)", for: server) }
    let made = bots.map { spec -> Bot in
        let bot = Bot(name: spec.name, backend: .herdr); bot.canManageBots = spec.main
        if let id = spec.server { store.defaults.set(id, forKey: HerdrServer.botKey(bot.id)) }
        return bot
    }
    store.bots = made
    store.defaults.removeObject(forKey: HerdrOneServer.migratedKey)
    return (store, made)
}

@Suite struct OneServerMigrationTests {
    @MainActor @Test func oneRemoteServerIsTheServer() {
        let (store, bots) = olderInstall([dmt], bots: [("Jarvis", "dmt1", true), ("Writer", nil, false)])
        store.migrateToOneServer()
        #expect(store.herdrServers == [dmt] && store.theHerdrServer == dmt)
        #expect(bots.allSatisfy { store.herdrServer(for: $0) == dmt })
        #expect(store.retiredHerdrServers.servers.isEmpty && store.oneServerLocalNotice == nil)
    }

    @MainActor @Test func remotePlusLocalKeepsTheRemoteAndRetiresThisMac() {
        let keys = InMemoryKeyStore()
        // Konrad's install: This Mac first (no bots), dmt second holding every bot.
        let (store, bots) = olderInstall([thisMac, dmt], bots: [("Jarvis", "dmt1", true), ("Writer", "dmt1", false), ("Old", "default", false)], keys: keys)
        store.migrateToOneServer()
        #expect(store.herdrServers == [dmt], "THE server is the only active one, so it is first")
        #expect(bots.allSatisfy { store.herdrServer(for: $0) == dmt }, "a bot on This Mac is re-bound to THE server")
        #expect(store.defaults.string(forKey: HerdrServer.botKey(bots[2].id)) == "dmt1")
        let retired = store.retiredHerdrServers
        #expect(retired.servers == [thisMac] && retired.bindings[bots[2].id.uuidString.lowercased()] == "default")
        #expect(keys.key(for: "herdr") == "token-default" && keys.key(for: "herdr.dmt1") == "token-dmt1", "no Keychain token is deleted")
        #expect(store.oneServerLocalNotice == "dmt")
    }

    @MainActor @Test func localOnlyStaysTheServer() {
        let (store, bots) = olderInstall([thisMac], bots: [("Jarvis", nil, true)])
        store.migrateToOneServer()
        #expect(store.herdrServers == [thisMac] && store.herdrServer(for: bots[0]) == thisMac)
        #expect(store.retiredHerdrServers.servers.isEmpty && store.oneServerLocalNotice == nil, "a Mac-only install is not broken")
    }

    @MainActor @Test func severalRemoteServersKeepTheOneWithTheMostBots() {
        let (store, bots) = olderInstall([thisMac, ovh, dmt], bots: [("A", "ovh1", false), ("B", "dmt1", false), ("C", "dmt1", true), ("D", nil, false)])
        store.migrateToOneServer()
        #expect(store.herdrServers == [dmt])
        #expect(bots.allSatisfy { store.herdrServer(for: $0) == dmt })
        #expect(store.retiredHerdrServers.servers == [thisMac, ovh])
    }

    @MainActor @Test func aTieBetweenRemoteServersGoesToTheMainBot() {
        let (store, _) = olderInstall([ovh, dmt], bots: [("A", "ovh1", false), ("Jarvis", "dmt1", true)])
        store.migrateToOneServer()
        #expect(store.herdrServers == [dmt])
        #expect(HerdrOneServer.pick([ovh, dmt], bots: { _ in 1 }, hasMain: { _ in false }) == ovh, "no main bot: the earlier one")
        #expect(HerdrOneServer.pick([thisMac], bots: { _ in 0 }, hasMain: { _ in false }) == thisMac)
        #expect(HerdrOneServer.pick([thisMac, ovh], bots: { $0.kind == .local ? 9 : 0 }, hasMain: { _ in false }) == ovh, "exactly one remote: that one")
    }

    @MainActor @Test func botsOnARetiredServerAreReboundAndOnlyOneMainBotRemains() {
        let (store, bots) = olderInstall([ovh, dmt], bots: [("OvhMain", "ovh1", true), ("Jarvis", "dmt1", true), ("Writer", "dmt1", false), ("Helper", "ovh1", false), ("Coder", "dmt1", false)])
        store.migrateToOneServer()
        #expect(store.herdrServers == [dmt])
        #expect(bots.allSatisfy { store.herdrServer(for: $0) == dmt })
        #expect(bots.filter(\.canManageBots).map(\.name) == ["Jarvis"], "THE server's main bot keeps its role")
        #expect(store.herdrMainBot(on: dmt)?.name == "Jarvis")
        #expect(store.retiredHerdrServers.servers == [ovh])
        #expect(store.retiredHerdrServers.bindings[bots[0].id.uuidString.lowercased()] == "ovh1")
        #expect(store.retiredHerdrServers.revokedMainBots == [bots[0].id.uuidString.lowercased()], "the role that was taken is recorded")
    }

    /// Before the migration runs (a store-restore offer pauses it), THE server is already the one it will keep.
    @MainActor @Test func theServerIsRightBeforeTheMigrationRuns() async {
        let (store, _) = olderInstall([thisMac, dmt], bots: [("Jarvis", "dmt1", true)])
        #expect(store.herdrServers.count == 2 && store.theHerdrServer == dmt)
        #expect(SoftwareUpdateModel.listed(store: store) == [dmt] && !store.thisMacIsTheServer)
        do { _ = try await store.setUpThisMac(port: 8787, answerFirstTime: false) { _ in }; Issue.record("must be refused") }
        catch { #expect((error as? HerdrLocalFailure)?.kind == HerdrOneServer.notTheServerKind) }
    }

    /// Saving the main-bot change fails: nothing changes, the next launch tries again, and THE server is right meanwhile.
    @MainActor @Test func aMigrationThatCannotSaveChangesNothingAndTriesAgain() throws {
        let (store, bots) = olderInstall([ovh, dmt], bots: [("OvhMain", "ovh1", true), ("Jarvis", "dmt1", true), ("Writer", "dmt1", false)])
        let folder = store.fileURL.deletingLastPathComponent()
        try FileManager.default.removeItem(at: folder)
        try Data("not a folder".utf8).write(to: folder)
        defer { try? FileManager.default.removeItem(at: folder) }
        store.migrateToOneServer()
        #expect(!store.defaults.bool(forKey: HerdrOneServer.migratedKey), "the next launch tries again")
        #expect(store.herdrServers == [ovh, dmt] && bots[0].canManageBots && bots[1].canManageBots)
        #expect(store.theHerdrServer == dmt && SoftwareUpdateModel.listed(store: store) == [dmt])
    }

    @MainActor @Test func theMigrationRunsOnceAtLaunch() {
        let defaults = isolatedDefaults()
        defaults.set(HerdrServerList.json([thisMac, dmt]), forKey: HerdrServer.listKey)
        let store = oneServerStore(defaults)
        #expect(store.herdrServers == [dmt] && defaults.bool(forKey: HerdrOneServer.migratedKey))
        // A later launch does not run it again: a list an older build wrote back is left alone.
        defaults.set(HerdrServerList.json([thisMac, dmt]), forKey: HerdrServer.listKey)
        let again = oneServerStore(defaults)
        #expect(again.herdrServers == [thisMac, dmt])
    }
}

@Suite struct OneServerUseTests {
    /// Every path that saves a server (the wizard, Settings' Change server, the Grok import) goes through
    /// `saveHerdrServer`: a server with a new id replaces THE server instead of being added beside it.
    @MainActor @Test func savingAnotherServerReplacesTheServer() {
        let keys = InMemoryKeyStore()
        let (store, bots) = olderInstall([dmt], bots: [("Jarvis", "dmt1", true)], keys: keys)
        store.migrateToOneServer()
        store.saveHerdrServer(ovh, token: "token-new")
        #expect(store.herdrServers == [ovh], "no second server")
        #expect(store.herdrServer(for: bots[0]) == ovh && store.herdrMainBot(on: ovh)?.name == "Jarvis")
        #expect(store.retiredHerdrServers.servers == [dmt] && keys.key(for: "herdr.dmt1") == "token-dmt1")
        // Renaming THE server keeps it.
        var renamed = ovh; renamed.name = "New home"
        store.saveHerdrServer(renamed, token: nil)
        #expect(store.herdrServers == [renamed])
    }

    /// The same machine typed another way (an ssh alias, then user@address) stays THE server: same id, projects kept.
    @MainActor @Test func theSameMachineTypedDifferentlyKeepsItsIdAndProjects() async {
        let (store, bots) = olderInstall([dmt], bots: [("Jarvis", "dmt1", true)])
        store.migrateToOneServer()
        store.herdrMachineIdentity = { server in
            let host = ["dmt.example.com": "203.0.113.7", "203.0.113.7": "203.0.113.7"][server.sshHost] ?? server.sshHost
            return HerdrMachineIdentity(kind: server.kind, host: host, user: "konrad", sshPort: 22, bridgePort: server.port)
        }
        let projects = [HerdrBotProject(id: 4, name: "shop", machine: "web-1")]
        store.setHerdrProjects(projects, for: bots[0])
        store.defaults.set(["x"], forKey: "herdrSleepingBots.dmt1")
        let typed = HerdrServer(id: "fresh", name: "dmt", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "203.0.113.7", sshUser: "konrad")
        #expect(await store.confirmSameMachine(typed, as: store.theHerdrServer), "found off the main thread before saving")
        store.saveHerdrServer(typed, token: nil)
        #expect(store.herdrServers.map(\.id) == ["dmt1"] && store.theHerdrServer.sshHost == "203.0.113.7")
        #expect(store.herdrProjects(for: bots[0]) == projects && store.retiredHerdrServers.servers.isEmpty)
        #expect(store.defaults.stringArray(forKey: "herdrSleepingBots.dmt1") == ["x"])
        #expect(store.herdrSameMachine.isEmpty, "a save uses up the check, so a later edit cannot reuse it")
        var draft = HerdrServerDraft(kind: .ssh); draft.sshDestination = "konrad@203.0.113.7"
        #expect(await store.resolveSetupHerdrID(for: draft) == "dmt1", "Change server's Test runs under THE server's id too")
    }

    /// A different machine: the bots' projects are kept in the retired record and the old server's values stay.
    @MainActor @Test func aDifferentMachineKeepsTheOldValues() {
        let (store, bots) = olderInstall([dmt], bots: [("Jarvis", "dmt1", true)])
        store.migrateToOneServer()
        let projects = [HerdrBotProject(id: 4, name: "shop", machine: "web-1")]
        store.setHerdrProjects(projects, for: bots[0])
        store.defaults.set(["x"], forKey: "herdrSleepingBots.dmt1")
        store.saveHerdrServer(ovh, token: "t")
        #expect(store.herdrServers == [ovh] && store.herdrProjects(for: bots[0]).isEmpty)
        #expect(store.retiredHerdrServers.projects["dmt1"]?[bots[0].id.uuidString.lowercased()] == projects, "kept by the server they were on")
        #expect(store.defaults.stringArray(forKey: "herdrSleepingBots.dmt1") == ["x"], "kept under the old id")
    }

    /// `ssh -G` that hangs (a `Match exec`, say) does not hold up the app: past the limit the machines count as different.
    @MainActor @Test func aMachineCheckThatTakesTooLongMeansADifferentMachine() async {
        let store = oneServerStore()
        store.saveHerdrServer(dmt, token: "t")
        store.herdrMachineIdentity = { server in
            Thread.sleep(forTimeInterval: 2)
            return HerdrMachineIdentity(kind: .ssh, host: "same", user: "u", sshPort: 22, bridgePort: server.port)
        }
        store.herdrMachineTimeout = .milliseconds(200)
        let typed = HerdrServer(id: "fresh", name: "x", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "alias")
        let started = ContinuousClock.now
        #expect(await !store.confirmSameMachine(typed, as: dmt))
        #expect(ContinuousClock.now - started < .seconds(1.5))
        store.saveHerdrServer(typed, token: nil)
        #expect(store.herdrServers.map(\.id) == ["fresh"], "a different machine replaces THE server")
    }

    /// The same address through another jump host, proxy command or host-key alias is another machine.
    @Test func aDifferentProxyIsADifferentMachine() {
        let plain = "hostname 203.0.113.7\nuser konrad\nport 22\n"
        let jumped = plain + "proxyjump bastion.example.com\n"
        let one = HerdrMachineIdentity.parse(plain, bridgePort: 8787), two = HerdrMachineIdentity.parse(jumped, bridgePort: 8787)
        #expect(one != nil && one == HerdrMachineIdentity.parse(plain, bridgePort: 8787))
        #expect(two?.proxyJump == "bastion.example.com" && one != two)
        #expect(HerdrMachineIdentity.parse(plain + "proxycommand nc %h %p\n", bridgePort: 8787) != one)
        #expect(HerdrMachineIdentity.parse(plain + "hostkeyalias other\n", bridgePort: 8787) != one)
    }

    /// While This Mac's retired service is still installed, an SSH forward keeps off its port.
    @MainActor @Test func thisMacsPortStaysReservedWhileItsServiceIsInstalled() {
        let (store, _) = olderInstall([thisMac, dmt], bots: [("Jarvis", "dmt1", true)])
        store.migrateToOneServer()
        #expect(store.herdrReservedPorts(localServicePlaced: true) == [8787])
        #expect(store.herdrReservedPorts(localServicePlaced: false).isEmpty)
    }

    @MainActor @Test func theWizardNeverOffersToAddAServer() throws {
        let store = oneServerStore()
        #expect(!store.setupAddsServer)
        store.saveHerdrServer(dmt, token: "t")
        let main = Bot(name: "Jarvis", backend: .herdr); main.canManageBots = true
        store.bots = [main]; store.setHerdrServer(dmt.id, for: main)
        #expect(store.herdrServers == [dmt] && !store.setupAddsServer, "every server has its main bot, and still no Add a server")
        let flow = store.wizardStart()
        #expect(flow.step == .mainBot && flow.readsSavedServer, "the wizard opens on THE server")
    }

    @MainActor @Test func starterBotsCarryNoServerSuffix() {
        let store = oneServerStore()
        store.saveHerdrServer(dmt, token: "t")
        let added = store.addHerdrStarters([HerdrStarter(template: "one", name: "Claude", title: "Claude Code", model: nil)], on: dmt)
        #expect(added.map(\.title) == ["Claude Code"])
    }

    @MainActor @Test func softwareUpdateListsOnlyTheServer() {
        let store = oneServerStore()
        store.saveHerdrServers([dmt, thisMac])
        let summary = SoftwareUpdateModel().summary(store: store, updater: AppUpdater(environment: ["SWARMHUB_DISABLE_UPDATES": "1"]))
        #expect(summary.servers.count == 1)
        #expect(SoftwareUpdateModel.listed(store: store) == [dmt])
    }

    @MainActor @Test func thisMacIsNotSetUpOrUpdatedWhenItIsNotTheServer() async {
        let store = oneServerStore()
        store.saveHerdrServer(dmt, token: "t")
        var steps: [HerdrLocalSetup.Step] = []
        do {
            _ = try await store.setUpThisMac(port: 8787, answerFirstTime: false) { steps.append($0) }
            Issue.record("setting up This Mac must be refused")
        } catch let failure as HerdrLocalFailure {
            #expect(failure.kind == HerdrOneServer.notTheServerKind)
        } catch { Issue.record("unexpected \(error)") }
        #expect(steps.isEmpty, "nothing was fetched, checked or installed")
    }

    @MainActor @Test func theLocalServerNoticeAppearsOnce() {
        let (store, _) = olderInstall([thisMac, dmt], bots: [("Jarvis", "dmt1", true)])
        store.migrateToOneServer()
        #expect(store.oneServerLocalNotice == "dmt")
        #expect(HerdrOneServer.noticeTitle("dmt") == "SwarmHub now uses one server: dmt. This Mac's own SwarmHub server isn't used any more.")
        store.dismissOneServerLocalNotice()
        #expect(store.oneServerLocalNotice == nil)
        let reopened = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: store.defaults)
        #expect(reopened.oneServerLocalNotice == nil, "not again on the next launch")
    }
}

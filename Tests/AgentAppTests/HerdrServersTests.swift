import Foundation
import Testing
@testable import AgentApp

// Several Herdr servers, moving bots to Herdr, and a Herdr bot that creates bots. The setup wizard: `SetupWizardTests`.

@MainActor private func herdrStore(_ defaults: UserDefaults = isolatedDefaults(), keys: InMemoryKeyStore = InMemoryKeyStore()) -> AppStore {
    AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: defaults)
}

private let boxServer = HerdrServer(id: "box1", name: "Box", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "box.example.com", sshUser: "deploy", sshKeyPath: "~/.ssh/id_box")

@Test func herdrServerListMigratesSilently() {
    let fresh = HerdrServerList.servers(json: nil, legacyAddress: nil)
    #expect(fresh == [HerdrServer(id: "default", name: "This Mac", kind: .local, address: "http://127.0.0.1:8787")] && fresh[0].keyAccount == "herdr")
    let old = HerdrServerList.servers(json: nil, legacyAddress: "http://127.0.0.1:9000")
    #expect(old.count == 1 && old[0].id == "default" && old[0].kind == .address && old[0].port == 9000 && old[0].keyAccount == "herdr")
    let saved = HerdrServerList.servers(json: HerdrServerList.json(old + [boxServer]), legacyAddress: "http://ignored:1")
    #expect(saved == old + [boxServer] && saved[1].keyAccount == "herdr.box1" && saved[1].place == "deploy@box.example.com")
    #expect(HerdrServerList.servers(json: "not json", legacyAddress: nil) == fresh && HerdrServerList.servers(json: "[]", legacyAddress: nil) == fresh)
    #expect(HerdrServerList.server(bound: "gone", in: saved)?.id == "default" && HerdrServerList.server(bound: "box1", in: saved)?.id == "box1")
}

/// The forward uses the same port on both ends (the bridge checks it), passes the key file's path and never a key,
/// and refuses a host that ssh could read as an option.
@Test func herdrTunnelArgumentsAreSafe() {
    let forward = HerdrTunnel.forwardArguments(for: boxServer, home: "/Users/me") ?? []
    #expect(forward.starts(with: ["-N", "-L", "127.0.0.1:8787:127.0.0.1:8787", "-o", "ExitOnForwardFailure=yes"]) && forward.suffix(2) == ["--", "box.example.com"])
    #expect(forward.contains("BatchMode=yes") && forward.contains("/Users/me/.ssh/id_box") && forward.contains("IdentitiesOnly=yes") && forward.contains("deploy"))
    var hostile = boxServer; hostile.sshHost = "-oProxyCommand=touch /tmp/x"
    #expect(HerdrTunnel.forwardArguments(for: hostile) == nil && !HerdrTunnel.isSafe(host: "a b") && !HerdrTunnel.isSafe(user: "-x"))
    #expect(HerdrTunnel.forwardArguments(for: HerdrServerList.servers(json: nil, legacyAddress: nil)[0]) == nil, "only an SSH server gets a forward")
    var draft = HerdrServerDraft(kind: .ssh); #expect(draft.problem != nil && draft.server(id: "n") == nil)
    draft.sshDestination = " box.example.com "; draft.port = "9001"
    #expect(draft.server(id: "n") == HerdrServer(id: "n", name: "box.example.com", kind: .ssh, address: "http://127.0.0.1:9001", sshHost: "box.example.com"))
    #expect(HerdrServerDraft(server: boxServer).server(id: "box1") == boxServer)
    #expect(HerdrTunnel.reason("Warning: Permanently added 'x' to the list of known hosts.\nme@x: Permission denied (publickey).\n") == "me@x: Permission denied (publickey).")
}

@Test func onlySSHPasswordAuthenticationFailuresOfferSignIn() {
    for methods in ["password", "publickey,password", "publickey,keyboard-interactive"] {
        #expect(HerdrTunnel.offersPassword(HerdrTunnel.Failure.ended("user@host: Permission denied (\(methods)).")))
    }
    for line in ["user@host: Permission denied (publickey).", "Host key verification failed.",
                 "Connection refused", "cat: token: Permission denied"] {
        #expect(!HerdrTunnel.offersPassword(HerdrTunnel.Failure.ended(line)))
    }
    #expect(!HerdrTunnel.offersPassword(HerdrTunnel.Failure.timedOut))
}

@Suite struct HerdrServersTests {
    @Test func sshForwardRecoversFromACachedPortCollisionAndRetargetsExistingClients() async throws {
        let tunnels = HerdrTunnels(isPortFree: { [8787, 49152, 49153].contains($0) })
        let reserved: Set<Int> = [49152]
        let cached = try tunnels.forwardPort(for: boxServer, avoiding: reserved)
        #expect(cached == 8787)
        var attempts: [Int] = []
        let port = try await tunnels.startForward(boxServer, avoiding: reserved) { port, arguments in
            attempts.append(port)
            #expect(arguments.contains("127.0.0.1:\(port):127.0.0.1:8787"))
            if port == cached {
                throw HerdrTunnels.PortBindFailure(line: "Could not request local forwarding.")
            }
        }
        #expect(attempts == [8787, 49153])
        #expect(port == 49153)
        #expect(try tunnels.forwardPort(for: boxServer, avoiding: reserved) == port)

        let originalURL = try #require(URL(string: HerdrServer.loopback(port: cached)))
        var client = HerdrClient(baseURL: originalURL, token: "test")
        client.forwardedHost = "127.0.0.1:8787"
        client.prepare = { port }
        let original = try client.request("/api/agents/t1/42/events?after=8", method: "GET", body: nil)
        let request = try await client.prepared(original)
        #expect(request.url?.absoluteString == "http://127.0.0.1:49153/api/agents/t1/42/events?after=8")
        #expect(request.value(forHTTPHeaderField: "Host") == "127.0.0.1:8787")
        #expect(request.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1:8787")
        #expect(request.value(forHTTPHeaderField: "X-SwarmHub-SSH-Forward") == "1")
        #expect(try await client.connectedBaseURL().port == port)
    }

    /// Exercise URLSession on the wire. A URLProtocol mock only sees the headers before Foundation sends them.
    @Test func alternateForwardPortPassesLegacyHostAndOriginChecks() async throws {
        let process = Process(), output = Pipe()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/python3")
        process.arguments = ["-c", """
            from http.server import BaseHTTPRequestHandler, HTTPServer
            class Bridge(BaseHTTPRequestHandler):
                def do_POST(self):
                    host = self.server.bridge_host
                    ok = (self.headers.get('Host') == host and self.headers.get('Origin') == 'http://' + host
                          and self.headers.get('Authorization') == 'Bearer fixture')
                    self.send_response(200 if ok else 403)
                    self.end_headers()
                def log_message(self, *args): pass
            with HTTPServer(('127.0.0.1', 0), Bridge) as occupied, HTTPServer(('127.0.0.1', 0), Bridge) as server:
                server.timeout = 10
                server.bridge_host = '127.0.0.1:' + str(occupied.server_port)
                print(occupied.server_port, server.server_port, flush=True)
                server.handle_request()
            """]
        process.standardOutput = output
        try process.run()
        defer {
            if process.isRunning { process.terminate() }
            process.waitUntilExit()
        }
        let ports = String(decoding: output.fileHandleForReading.availableData, as: UTF8.self)
            .split(whereSeparator: \.isWhitespace).compactMap { Int($0) }
        let bridgePort = try #require(ports.first), forwardPort = try #require(ports.last)
        #expect(bridgePort != forwardPort && !HerdrTunnels.isFree(port: bridgePort))
        var client = HerdrClient(baseURL: URL(string: HerdrServer.loopback(port: bridgePort))!, token: "fixture")
        client.forwardedHost = "127.0.0.1:\(bridgePort)"
        client.prepare = { forwardPort }
        let response = try await client.raw(client.request("/api/bots", method: "POST", body: Data("{}".utf8), timeout: 5))
        #expect(response.status == 200)
    }

    @Test func sshForwardRetriesOnlyOnceOnBindFailures() async {
        let stderr = """
            bind [127.0.0.1]:8787: Address already in use
            channel_setup_fwd_listener_tcpip: cannot listen to port: 8787
            Could not request local forwarding.
            """
        #expect(HerdrTunnel.cannotBind(8787, stderr: stderr))
        #expect(HerdrTunnel.cannotBind(8787, stderr: "cannot listen to port: 8787"))
        #expect(!HerdrTunnel.cannotBind(878, stderr: stderr))
        #expect(!HerdrTunnel.cannotBind(8787, stderr: "Permission denied (publickey)."))
        let tunnels = HerdrTunnels(isPortFree: { _ in true })
        var attempts: [Int] = []
        let line = "Could not request local forwarding."
        do {
            _ = try await tunnels.startForward(boxServer, avoiding: []) { port, _ in
                attempts.append(port)
                throw HerdrTunnels.PortBindFailure(line: line)
            }
            Issue.record("Both attempts collided.")
        } catch {
            #expect(error as? HerdrTunnel.Failure == .ended(line))
        }
        #expect(attempts == [8787, 49152])
    }

    @Test func idempotentRequestsRetryOnceWithRecoverAndConnectionClose() async throws {
        for code: URLError.Code in [.networkConnectionLost, .cannotConnectToHost] {
            let attempts = LockedBox(0)
            let (host, session) = MockHTTPProtocol.serve { _ in
                let count = attempts.withLock { value -> Int in value += 1; return value }
                if count == 1 { return (0, URLError(code)) }
                return (200, ["ok": true])
            }
            let recovered = LockedBox(0)
            var client = HerdrClient(baseURL: URL(string: "http://\(host):8787")!, token: "fixture", session: session)
            client.forwardedHost = "127.0.0.1:8787"
            client.prepare = { 8787 }
            client.recover = {
                recovered.withLock { $0 += 1 }
                return 49153
            }

            let response = try await client.raw(client.request("/api/workspace", method: "GET", body: nil))
            #expect(response.status == 200)
            #expect(recovered.withLock { $0 } == 1)
            let recorded = MockHTTPProtocol.recorded(host)
            #expect(recorded.count == 2)
            #expect(recorded[0].url?.port == 8787)
            #expect(recorded[0].value(forHTTPHeaderField: "Connection") == nil)
            #expect(recorded[1].url?.port == 49153)
            #expect(recorded[1].value(forHTTPHeaderField: "Connection") == "close")
            #expect(recorded[1].value(forHTTPHeaderField: "Host") == "127.0.0.1:8787")
            #expect(recorded[1].value(forHTTPHeaderField: "X-SwarmHub-SSH-Forward") == "1")
        }

        // At most one retry: a second drop propagates the error instead of looping.
        let (failingHost, failingSession) = MockHTTPProtocol.serve { _ in (0, URLError(.networkConnectionLost)) }
        let recoverCalls = LockedBox(0)
        var failingClient = HerdrClient(baseURL: URL(string: "http://\(failingHost):8787")!, token: "fixture", session: failingSession)
        failingClient.recover = {
            recoverCalls.withLock { $0 += 1 }
            return 8787
        }
        do {
            _ = try await failingClient.raw(failingClient.request("/api/workspace", method: "HEAD", body: nil))
            Issue.record("Expected second drop to throw.")
        } catch let error as URLError {
            #expect(error.code == .networkConnectionLost)
        }
        #expect(recoverCalls.withLock { $0 } == 1)
        #expect(MockHTTPProtocol.recorded(failingHost).count == 2)
        #expect(MockHTTPProtocol.recorded(failingHost).last?.value(forHTTPHeaderField: "Connection") == "close")
    }

    @Test func nonIdempotentPostDoesNotRetryOnConnectionDrop() async throws {
        let (host, session) = MockHTTPProtocol.serve { _ in (0, URLError(.networkConnectionLost)) }
        let recoverCalls = LockedBox(0)
        var client = HerdrClient(baseURL: URL(string: "http://\(host):8787")!, token: "fixture", session: session)
        client.prepare = { 8787 }
        client.recover = {
            recoverCalls.withLock { $0 += 1 }
            return 49153
        }
        do {
            _ = try await client.raw(client.request("/api/agents", method: "POST", body: Data("{}".utf8)))
            Issue.record("POST must not retry after a connection drop.")
        } catch let error as URLError {
            #expect(error.code == .networkConnectionLost)
        }
        #expect(recoverCalls.withLock { $0 } == 0)
        #expect(MockHTTPProtocol.recorded(host).count == 1)
    }

    @Test func sshTunnelRecoverKeepsHealthyTunnelReopensDeadOneAndCoalescesConcurrentCalls() async throws {
        let tunnels = HerdrTunnels(isPortFree: { [8787, 49153].contains($0) })
        let cached = try tunnels.forwardPort(for: boxServer, avoiding: [])
        #expect(cached == 8787)

        let probed = LockedBox<[Int]>([])
        let reopens = LockedBox(0)
        let kept = try await tunnels.recover(
            boxServer,
            avoiding: [],
            isAlive: { true },
            probe: { port in probed.withLock { $0.append(port) }; return true },
            reopen: { reopens.withLock { $0 += 1 }; return 49153 }
        )
        #expect(kept == 8787)
        #expect(probed.withLock { $0 } == [8787])
        #expect(reopens.withLock { $0 } == 0)

        let reopened = try await tunnels.recover(
            boxServer,
            avoiding: [],
            isAlive: { true },
            probe: { port in probed.withLock { $0.append(port) }; return false },
            reopen: { reopens.withLock { $0 += 1 }; return 49153 }
        )
        #expect(reopened == 49153)
        #expect(probed.withLock { $0 } == [8787, 8787])
        #expect(reopens.withLock { $0 } == 1)

        // Concurrent callers share one in-flight recovery rather than tearing down each other's fresh tunnel.
        let concurrentReopens = LockedBox(0)
        let probeStarted = AwaitableLog<Int>()
        let releaseProbe = AwaitableLog<String>()
        let first = Task {
            try await tunnels.recover(
                boxServer,
                avoiding: [],
                isAlive: { true },
                probe: { port in
                    probeStarted.append(port)
                    try? await releaseProbe.wait { !$0.isEmpty }
                    return false
                },
                reopen: {
                    concurrentReopens.withLock { $0 += 1 }
                    return 49154
                }
            )
        }
        try await probeStarted.wait { !$0.isEmpty }
        let second = Task {
            try await tunnels.recover(
                boxServer,
                avoiding: [],
                isAlive: { true },
                probe: { _ in false },
                reopen: {
                    concurrentReopens.withLock { $0 += 1 }
                    return 49155
                }
            )
        }
        try await Task.sleep(for: .milliseconds(25))
        releaseProbe.append("go")
        let firstPort = try await first.value
        let secondPort = try await second.value
        #expect(firstPort == 49154 && secondPort == 49154)
        #expect(concurrentReopens.withLock { $0 } == 1)
    }
}

private final class LockedBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: T
    init(_ value: T) { self.value = value }
    func withLock<R>(_ body: (inout T) -> R) -> R {
        lock.lock(); defer { lock.unlock() }
        return body(&value)
    }
}

@Test func sshPasswordInputOnlyAnswersItsOwnPasswordPromptOnce() throws {
    let secret = "test $value ' with spaces"
    let input = try SSHPasswordInput(password: secret)
    let process = Process()
    input.configure(process, arguments: [])
    #expect(!(process.arguments ?? []).contains(where: { $0.contains(secret) }))
    #expect(!(process.environment ?? [:]).values.contains(where: { $0.contains(secret) }))
    process.arguments = ["-c", #"""
        export SWARMHUB_SSH_PID=0
        "$SSH_ASKPASS" "Password:" && exit 1
        export SWARMHUB_SSH_PID=$$
        "$SSH_ASKPASS" "Verification code:" && exit 2
        "$SSH_ASKPASS" "Password:" || exit 3
        "$SSH_ASKPASS" "Password:" && exit 4
        exit 0
        """#]
    let output = Pipe()
    process.standardOutput = output
    try process.run()
    process.waitUntilExit()
    withExtendedLifetime(input) {}
    #expect(process.terminationStatus == 0)
    #expect(output.fileHandleForReading.readDataToEndOfFile() == Data((secret + "\n").utf8))
}

@Test func oneSSHFieldAcceptsTerminalDestinations() throws {
    var draft = HerdrServerDraft(kind: .ssh)
    for (input, host, user) in [("mini-m4", "mini-m4", ""), ("deploy@studio", "studio", "deploy"),
                                ("  ssh deploy@studio\n", "studio", "deploy"), ("2001:db8::1", "2001:db8::1", "")] {
        draft.sshDestination = input
        let server = try #require(draft.server(id: "test"))
        #expect(server.sshHost == host && server.sshUser == user && server.name == host)
    }
    for input in ["user@", "@studio", "a@b@studio", "ssh -p 2222 studio", "ssh studio ls", "-oSomething"] {
        draft.sshDestination = input
        #expect(draft.server(id: "test") == nil)
    }
}

@Test func sshPortIsPreservedAndAppliedToCommandsAndForwards() throws {
    var draft = HerdrServerDraft(kind: .ssh)
    for (input, host) in [("qa@server:2222", "server"), ("qa@[2001:db8::1]:2222", "2001:db8::1")] {
        draft.sshDestination = input
        let server = try #require(draft.server(id: "remote"))
        #expect(HerdrServerDraft(server: server).sshDestination == input)
        let args = try #require(HerdrTunnel.forwardArguments(for: server))
        #expect(args.suffix(2) == ["--", host])
        let index = try #require(args.firstIndex(of: "-p"))
        #expect(args[index + 1] == "2222" && args.contains("127.0.0.1:8787:127.0.0.1:8787"))
        #expect(HerdrTunnel.commandArguments(for: server, command: "uname")?.suffix(3) == ["--", host, "uname"])
    }
    for input in ["server:", "server:0", "server:65536", "server:any", "[::1]:-1", "[::1", ":2222"] {
        draft.sshDestination = input
        #expect(draft.server(id: "remote") == nil)
    }
}

@MainActor @Test func herdrStartersAreAddedPerServer() {
    let store = herdrStore()
    store.saveHerdrServer(store.herdrServers[0], token: "t"); store.addLegacyHerdrServer(boxServer, token: "t")
    let starters = [HerdrStarter(template: "one", name: "Claude", title: "Claude Code on Herdr", model: "first-model"), HerdrStarter(template: "two", name: "Codex", title: "Codex on Herdr", model: nil)]
    let added = store.addHerdrStarters(starters, on: store.herdrServers[0])
    #expect(added.map(\.name) == ["Claude", "Codex"] && added.allSatisfy { $0.backend == .herdr && store.herdrServer(for: $0).id == "default" })
    #expect(store.herdrTemplate(for: added[0]) == "one" && store.herdrModel(for: added[0]) == "first-model" && store.herdrModel(for: added[1]).isEmpty)
    #expect(store.addHerdrStarters(starters, on: store.herdrServers[0]).isEmpty, "a program that has a bot on the server is skipped")
    let onBox = store.addHerdrStarters(starters, on: boxServer)
    #expect(onBox.map(\.title) == ["Claude Code on Herdr", "Codex on Herdr"] && onBox.allSatisfy { store.herdrServer(for: $0).id == "box1" })
    #expect(store.missingHerdrStarters(starters, on: boxServer).isEmpty)
}

@MainActor @Test func eachHerdrBotIsBoundToAServerWithItsOwnToken() throws {
    let keys = InMemoryKeyStore(), store = herdrStore(keys: keys)
    #expect(store.herdrServers.map(\.id) == ["default"] && !store.herdrConfigured)
    let first = Bot(name: "One", backend: .herdr), second = Bot(name: "Two", backend: .herdr)
    store.bots = [first, second]
    store.saveHerdrServer(store.herdrServers[0], token: "token-one")
    store.addLegacyHerdrServer(boxServer, token: "token-two")
    #expect(store.herdrServers.map(\.id) == ["default", "box1"] && store.herdrConfigured)
    #expect(keys.key(for: "herdr") == "token-one" && keys.key(for: "herdr.box1") == "token-two")
    #expect(store.herdrServer(for: second).id == "default", "a bot starts on the first server")
    store.setHerdrServer("box1", for: second)
    #expect(store.herdrServer(for: second) == boxServer && store.herdrBots(on: boxServer).map(\.name) == ["Two"] && store.connection(of: second) == "herdr:box1")
    let onDefault = try store.herdrBackend(for: first).client, onBox = try store.herdrBackend(for: second).client
    #expect(onDefault.token == "token-one" && onBox.token == "token-two")
    #expect(onBox.prepare != nil && onDefault.prepare == nil, "only an SSH server opens a forward")
    #expect(onBox.recoverTunnel != nil && onDefault.recoverTunnel == nil, "only an SSH server recovers a forward")
    store.removeHerdrServer(boxServer)
    #expect(store.herdrServers.map(\.id) == ["default"] && store.herdrServer(for: second).id == "default" && keys.key(for: "herdr.box1").isEmpty)
    store.removeHerdrServer(store.herdrServers[0])
    #expect(store.herdrServers.count == 1, "the last server stays")
}

@MainActor @Test func herdrBotRequestsAreReadFromAReply() {
    let reply = """
    I proposed two bots.

    ```swarmhub
    [{"op":"create_bot","name":" Research ","instructions":"You find sources.","avatar":{"shape":"Star","color":"blue"},"runtime":"Codex"},
     {"op":"create_bot","name":"research"}, {"op":"create_bot","name":""}, {"op":"bot_created","name":"other"},
     {"op":"create_bot","name":"Writer","instructions":"You write."}]
    ```
    """
    #expect(HerdrBotRequest.requests(in: reply) == [HerdrBotRequest(name: "Research", instructions: "You find sources.", shape: "star", colour: "blue", runtime: "Codex"),
                                                   HerdrBotRequest(name: "Writer", instructions: "You write.")])
    #expect(SwarmhubBlock.visibleText(reply) == "I proposed two bots.", "the chat hides the block")
    for none in ["no block", "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Half\"", "```swarmhub\nnot json\n```", "```json\n{\"op\":\"create_bot\",\"name\":\"X\"}\n```"] {
        #expect(HerdrBotRequest.requests(in: none).isEmpty, "\(none)")
    }
    let note = AppStore.herdrCreationNote
    #expect(HerdrBotRequest.requests(in: note).map(\.name) == ["Research"] && note.utf8.count < 2_400 && note.contains(HerdrBotRequest.marker), "the note's own example is a valid request")
    let templates = [HerdrClient.Template(name: "one", description: nil, error: nil, runtime: .init(harness: "Claude Code", provider: nil, model: nil)),
                     HerdrClient.Template(name: "two", description: nil, error: nil, runtime: .init(harness: "Codex", provider: nil, model: nil))]
    #expect(HerdrBotRequest.template(for: "codex", in: templates)?.name == "two" && HerdrBotRequest.template(for: "Claude", in: templates)?.name == "one" && HerdrBotRequest.template(for: "none", in: templates) == nil)
}

@MainActor @Test func aHerdrBotCreatesBotsOnlyAfterConfirmation() throws {
    let store = herdrStore()
    store.saveHerdrServer(store.herdrServers[0], token: "t"); store.addLegacyHerdrServer(boxServer, token: "t")
    let jarvis = Bot(name: "Jarvis", backend: .herdr), taken = Bot(name: "Writer", backend: .herdr)
    store.bots = [jarvis, taken]
    store.setHerdrServer("box1", for: jarvis); store.setHerdrServer("box1", for: taken); store.setHerdrTemplate("one", for: jarvis); store.setHerdrModel("own-model", for: jarvis)
    let block = "Proposed.\n\n```swarmhub\n[{\"op\":\"create_bot\",\"name\":\"Research\",\"instructions\":\"You find sources.\",\"avatar\":{\"shape\":\"star\",\"colour\":\"blue\"}},{\"op\":\"create_bot\",\"name\":\"Writer\"}]\n```"
    jarvis.messages = [ChatMessage(role: .user, content: "Create a new bot called Research"), ChatMessage(role: .assistant, content: block)]
    let before = try store.herdrBackend(for: jarvis)
    #expect(store.pendingHerdrBots(for: jarvis).isEmpty && before.creationNote == nil, "nothing is offered until the bot may create bots")
    store.setCanManageBots(jarvis, true)
    #expect(jarvis.canManageBots && store.createsHerdrBots(jarvis))
    let backend = try store.herdrBackend(for: jarvis)
    #expect(backend.creationNote == AppStore.herdrCreationNote && backend.launchInstructions?.contains("create_bot") == true)
    let pending = store.pendingHerdrBots(for: jarvis)
    #expect(pending.map(\.request.name) == ["Research", "Writer"] && pending.map(\.taken) == [false, true])
    #expect(store.bots.count == 2, "reading a request creates nothing")
    #expect(store.createHerdrBot(pending[1], manager: jarvis) == nil && store.bots.count == 2, "a taken name is not created")
    let created = try #require(store.createHerdrBot(pending[0], manager: jarvis))
    #expect(created.name == "Research" && created.persona == "You find sources." && created.backend == .herdr && created.avatarMark == AvatarMark(shape: "star", colour: "blue"))
    #expect(store.herdrServer(for: created).id == "box1" && store.herdrTemplate(for: created) == "one" && store.herdrModel(for: created) == HerdrModelChoice.recommended, "a new bot inherits the agent program and follows its recommended model")
    #expect(store.pendingHerdrBots(for: jarvis).isEmpty && jarvis.messages.last?.content == "Jarvis created Research")
    // Another agent program by name, on the model the server lists first.
    jarvis.messages.append(ChatMessage(role: .assistant, content: "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Coder\",\"runtime\":\"Codex\"}\n```"))
    let templates = [HerdrClient.Template(name: "two", description: nil, error: nil, runtime: .init(harness: "Codex", provider: nil, model: nil))]
    let wanted = try #require(store.pendingHerdrBots(for: jarvis).first)
    let coder = try #require(store.createHerdrBot(wanted, manager: jarvis, templates: templates, offered: [.init(id: "first-model", label: nil)]))
    #expect(store.herdrTemplate(for: coder) == "two" && store.herdrModel(for: coder) == HerdrModelChoice.recommended && coder.persona == Bot.defaultPersona)
    jarvis.messages.append(ChatMessage(role: .assistant, content: "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Extra\"}\n```"))
    let extra = try #require(store.pendingHerdrBots(for: jarvis).first)
    store.dismissHerdrBot(extra, manager: jarvis)
    #expect(store.pendingHerdrBots(for: jarvis).isEmpty && !store.bots.contains { $0.name == "Extra" }, "a dismissed request is gone and nothing was created")
}

/// An imported template becomes a Herdr bot, and its report promises nothing a Herdr agent does not do.
@MainActor @Test func anImportedTemplateBecomesAHerdrBot() throws {
    let store = herdrStore()
    let manifest = try GrokTemplateParser.parse(Data(#"{"name":"Garden","slug":"garden","instructions":"You tend the garden.","routines":[{"name":"Water","prompt":"Water it","schedule":"0 8 * * *"}],"skills":[{"name":"Pruning","markdown":"Cut back."}]}"#.utf8))
    store.saveHerdrServer(store.herdrServers[0], token: "t")
    let plan = TemplateImportMapper.makePlan(from: manifest)
    #expect(plan.report.contains { $0.name == "Herdr agent" && $0.status == .mapped })
    #expect(plan.report.contains { $0.name == "Water" && $0.status == .skipped } && plan.report.contains { $0.name == "Pruning" && $0.status == .skipped })
    let bot = store.importTemplate(plan)
    #expect(bot.backend == .herdr && bot.name == "Garden" && bot.persona == "You tend the garden." && store.herdrServer(for: bot).id == HerdrServer.defaultID)
    #expect(store.bots.first === bot && store.selectedBot === bot)
}

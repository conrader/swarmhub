import Foundation
import Testing
import Vision
@testable import AgentApp

actor TestBackend: AgentBackend {
    nonisolated let kind = BackendKind.herdr
    enum StreamMode { case reply, longRunning, response(String), failure, hanging }
    let streamMode: StreamMode
    nonisolated let stopTrace: LockedTrace?
    let stopDelay: Duration
    let failingStopCalls: Set<Int>
    let clearTargetOnCancel: Bool
    private var runActive = false
    nonisolated let calls = AwaitableLog<String>()
    init(streamMode: StreamMode = .reply, stopTrace: LockedTrace? = nil, stopDelay: Duration = .milliseconds(80), failingStopCalls: Set<Int> = [], clearTargetOnCancel: Bool = false) {
        self.streamMode = streamMode; self.stopTrace = stopTrace; self.stopDelay = stopDelay; self.failingStopCalls = failingStopCalls; self.clearTargetOnCancel = clearTargetOnCancel
    }
    func send(_ request: AgentRequest) async throws -> AsyncThrowingStream<AgentEvent, Error> {
        calls.append("send")
        runActive = true
        return AsyncThrowingStream { continuation in
            let mode = streamMode
            let task = Task {
                switch mode {
                case .reply:
                    continuation.yield(.token("ok")); continuation.yield(.completed)
                case .longRunning:
                    continuation.yield(.token("running")); await hangUntilCancelled()
                case .response(let value): continuation.yield(.token(value)); continuation.yield(.completed)
                case .failure: continuation.yield(.failed("review failed"))
                case .hanging: continuation.yield(.token("reviewing")); await hangUntilCancelled()
                }
                self.streamDidFinish()
                continuation.finish()
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }
    func cancel(sessionID: String) async throws -> StopOutcome { .requested }
    private func streamDidFinish() { runActive = false }
    func stopTarget(sessionID: String) async throws -> StopTarget { calls.append("capture"); return clearTargetOnCancel && !runActive ? .noActiveRun : .serverRun("run-1") }
    func requestStop(_ target: StopTarget) async throws -> StopOutcome {
        stopTrace?.add("post"); let callNumber = calls.all.filter { $0 == "post" }.count + 1; calls.append("post")
        switch target {
        case .serverRun(let runID): calls.append("post:\(runID)")
        case .noRunControl: calls.append("post:legacy")
        case .noActiveRun: calls.append("post:none")
        }
        try? await Task.sleep(for: stopDelay)
        if failingStopCalls.contains(callNumber) { calls.append("post-failed"); throw BackendError.unavailable("old stop failed") }
        return .requested
    }
    func testConnection() async throws -> String { "ok" }
    func recordedCalls() -> [String] { calls.all }
}

final class LockedTrace: @unchecked Sendable {
    private let lock = NSLock(); private var values: [String] = []
    func add(_ value: String) { lock.lock(); values.append(value); lock.unlock() }
    func read() -> [String] { lock.lock(); defer { lock.unlock() }; return values }
}

func temporaryStore(_ name: String = UUID().uuidString) -> URL {
    FileManager.default.temporaryDirectory.appending(path: "AgentAppTests-\(name)/store.json")
}

struct WaitTimeout: Error {}

/// Full PNG render sets (every setup shot, every import-sheet step, the snapshot set with OCR) run only with
/// `SWARMHUB_RENDER_TESTS=1`; a plain `swift test` renders one screen per renderer so a crashing view still fails.
let renderTests = ProcessInfo.processInfo.environment["SWARMHUB_RENDER_TESTS"] == "1"
let renderTestsOnly = Testing.ConditionTrait.enabled(if: renderTests, "full render set: SWARMHUB_RENDER_TESTS=1")

/// At most `limit` script tests run at once: each starts dozens of short processes, and all of them together starved
/// the rest of the parallel suite (load-timing failures in unrelated tests).
actor ScriptSlots {
    static let shared = ScriptSlots(limit: 6)
    private let limit: Int; private var used = 0; private var queue: [CheckedContinuation<Void, Never>] = []
    init(limit: Int) { self.limit = limit }
    func take() async {
        if used < limit { used += 1; return }
        await withCheckedContinuation { queue.append($0) }
    }
    func give() { if queue.isEmpty { used -= 1 } else { queue.removeFirst().resume() } }
}

/// The text lines Vision reads in `image` (accurate, en-US), recognised on a GCD thread: a pass takes seconds, and on the
/// main actor it held up every other @MainActor test of the parallel suite.
func recognizedLines(in image: CGImage) async throws -> [String] {
    nonisolated(unsafe) let image = image
    return try await withCheckedThrowingContinuation { continuation in
        DispatchQueue.global().async {
            let recognition = VNRecognizeTextRequest()
            recognition.recognitionLevel = .accurate; recognition.recognitionLanguages = ["en-US"]
            do {
                try VNImageRequestHandler(cgImage: image).perform([recognition])
                continuation.resume(returning: recognition.results?.compactMap { $0.topCandidates(1).first?.string } ?? [])
            } catch { continuation.resume(throwing: error) }
        }
    }
}

/// Runs a script test's process to its end on a GCD thread (stdout and stderr together), so the parallel suite's shell
/// tests never block the Swift concurrency threads the async tests wait on (that starved them into WaitTimeouts).
func runToEnd(_ process: Process, timeout: TimeInterval) async throws -> (status: Int32, output: String) {
    nonisolated(unsafe) let process = process
    await ScriptSlots.shared.take()
    defer { Task { await ScriptSlots.shared.give() } }
    return try await withCheckedThrowingContinuation { continuation in
        DispatchQueue.global().async {
            do {
                // A detached descendant can inherit stdout. Reading a regular file after the fixture exits
                // avoids waiting for that descendant to close a pipe.
                let log = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
                try Data().write(to: log, options: .withoutOverwriting)
                defer { try? FileManager.default.removeItem(at: log) }
                let handle = try FileHandle(forWritingTo: log)
                defer { try? handle.close() }
                process.standardOutput = handle
                process.standardError = handle
                let done = DispatchSemaphore(value: 0)
                process.terminationHandler = { _ in done.signal() }
                try process.run()
                if done.wait(timeout: .now() + timeout) == .timedOut {
                    // Python unwinds the fixture's gate, bridge and private Core on KeyboardInterrupt.
                    if process.isRunning { process.interrupt() }
                    if done.wait(timeout: .now() + 30) == .timedOut, process.isRunning { process.terminate() }
                    let output = String(decoding: try Data(contentsOf: log), as: UTF8.self)
                    throw NSError(domain: "ScriptFixture", code: 1, userInfo: [NSLocalizedDescriptionKey:
                        "Fixture timed out after \(timeout) seconds. \(output)"])
                }
                let output = String(decoding: try Data(contentsOf: log), as: UTF8.self)
                continuation.resume(returning: (process.terminationStatus, output))
            } catch { continuation.resume(throwing: error) }
        }
    }
}

/// A shell suite that cannot run on this box prints one `SKIP:` line and exits 77 (the automake/meson skip code)
/// instead of running cases. Mixed diagnostics or partial test results are failures, never a skip.
func shellSuiteSkipped(_ status: Int32, _ output: String) -> Bool {
    let lines = output.split(whereSeparator: \.isNewline)
    guard status == 77, lines.count == 1, lines[0].hasPrefix("SKIP: "),
          !lines[0].dropFirst(6).allSatisfy(\.isWhitespace), !output.contains("FAIL:") else { return false }
    print(output.trimmingCharacters(in: .whitespacesAndNewlines))
    return true
}

/// Hang ceiling for every test wait. Waits end on the awaited state or event, never on a timer; this only
/// bounds a real hang, it is not an assertion. Under the parallel run on a loaded Mac (1-min load 8–20) waits
/// that end fine took over 30 s, so it is very generous: a passing wait never comes near it.
let waitCeiling: Duration = .seconds(300)

/// Waits for store state that has no event to await. The condition is always checked after the last
/// suspension, so a main thread blocked past the ceiling cannot turn a satisfied condition into a timeout;
/// between checks it sleeps instead of spinning (1 ms, backing off to 20 ms), leaving the main actor to the work
/// being waited for even when hundreds of parallel tests wait at once.
@MainActor func waitUntil(timeout: Duration = waitCeiling, _ condition: @escaping @MainActor () async -> Bool) async throws {
    let clock = ContinuousClock(); let deadline = clock.now.advanced(by: timeout)
    var pause: Duration = .milliseconds(1)
    while !(await condition()) {
        guard clock.now < deadline else { throw WaitTimeout() }
        try await Task.sleep(for: pause); pause = min(pause * 2, .milliseconds(20))
    }
}

/// A mock turn that is still working: it ends when the run is cancelled (Stop), never on a timer.
func hangUntilCancelled() async { try? await Task.sleep(for: .seconds(86_400)) }

/// What a mock records, awaitable: `wait { $0.contains("send") }` resumes on the append that satisfies it
/// (no polling). The ceiling only bounds a real hang.
final class AwaitableLog<Element: Sendable>: @unchecked Sendable {
    private typealias Waiter = (matches: @Sendable ([Element]) -> Bool, continuation: CheckedContinuation<Void, Error>)
    private let lock = NSLock(); private var values: [Element] = []; private var waiters: [UUID: Waiter] = [:]
    var all: [Element] { lock.withLock { values } }
    func append(_ value: Element) {
        let ready: [Waiter] = lock.withLock {
            values.append(value)
            return waiters.filter { $0.value.matches(values) }.compactMap { waiters.removeValue(forKey: $0.key) }
        }
        ready.forEach { $0.continuation.resume() }
    }
    func wait(ceiling: Duration = waitCeiling, until matches: @escaping @Sendable ([Element]) -> Bool) async throws {
        let id = UUID()
        let timer = Task { [weak self] in try await Task.sleep(for: ceiling); self?.fail(id, WaitTimeout()) }
        defer { timer.cancel() }
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                let satisfied = lock.withLock { () -> Bool in
                    if matches(values) { return true }
                    waiters[id] = (matches, continuation); return false
                }
                if satisfied { continuation.resume() } else if Task.isCancelled { fail(id, CancellationError()) }
            }
        } onCancel: { fail(id, CancellationError()) }
    }
    private func fail(_ id: UUID, _ error: Error) { lock.withLock { waiters.removeValue(forKey: id) }?.continuation.resume(throwing: error) }
}

final class InMemoryKeyStore: KeyStore, @unchecked Sendable {
    private let lock = NSLock(); private var values: [String: String]
    init(_ values: [String: String] = [:]) { self.values = values }
    func key(for account: String) -> String { lock.lock(); defer { lock.unlock() }; return values[account] ?? "" }
    func setKey(_ value: String, for account: String) { lock.lock(); values[account] = value.isEmpty ? nil : value; lock.unlock() }
    func all() -> [String: String] { lock.lock(); defer { lock.unlock() }; return values }
}

func isolatedDefaults() -> UserDefaults { IsolatedDefaults() }

/// A throwaway settings suite that removes its domain when the test lets go of it. A plain suite name lands in
/// ~/Library/Preferences, and cfprefsd writes the (emptied) plist back asynchronously even after the file is deleted,
/// so the suite is an absolute path in a temporary folder instead: a run leaves no `AgentAppTests-<uuid>.plist` in
/// ~/Library/Preferences, and the folder's leftovers are swept on the next run.
final class IsolatedDefaults: UserDefaults, @unchecked Sendable {
    private static let folder: URL = {
        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentAppTests-defaults")
        try? FileManager.default.removeItem(at: folder)
        try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        return folder
    }()
    let domainName: String
    init() {
        let name = Self.folder.appending(path: "AgentAppTests-\(UUID().uuidString)").path
        domainName = name
        super.init(suiteName: name)!
    }
    override init?(suiteName: String?) { fatalError("use isolatedDefaults()") }
    func reopen() -> UserDefaults? { UserDefaults(suiteName: domainName) }
    deinit { removePersistentDomain(forName: domainName) }
}

/// Isolated settings whose "Your name" is "Konrad", so group-context expectations hold on any machine (P21 D6).
func namedDefaults(_ name: String = "Konrad") -> UserDefaults {
    let defaults = isolatedDefaults(); defaults.set(name, forKey: UserIdentity.key)
    return defaults
}

/// Synthetic HTTP server keyed by a unique host per test, so parallel tests never share state.
final class MockHTTPProtocol: URLProtocol, @unchecked Sendable {
    struct PendingResponse {}
    /// An answer held back, off the loading thread, until every path in `until` has been requested from this host
    /// (a barrier: only requests in flight together get through); after 5 s without them it answers 500.
    struct Later: @unchecked Sendable { let until: Set<String>; let status: Int; let body: Any }
    /// An answer delayed off the loading thread so concurrent requests on the same URLSession are not blocked.
    struct Delayed: @unchecked Sendable { let after: Duration; let status: Int; let body: Any }
    typealias Handler = @Sendable (URLRequest) -> (Int, Any)
    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: Handler] = [:]
    nonisolated(unsafe) private static var requests: [String: AwaitableLog<URLRequest>] = [:]

    static func serve(host: String = "mock-\(UUID().uuidString.lowercased()).test",
                      _ handler: @escaping Handler) -> (host: String, session: URLSession) {
        lock.lock(); handlers[host] = handler; lock.unlock()
        let configuration = URLSessionConfiguration.ephemeral; configuration.protocolClasses = [MockHTTPProtocol.self]
        return (host, URLSession(configuration: configuration))
    }
    static func recorded(_ host: String) -> [URLRequest] { log(host).all }
    static func log(_ host: String) -> AwaitableLog<URLRequest> {
        lock.lock(); defer { lock.unlock() }
        if let log = requests[host] { return log }
        let log = AwaitableLog<URLRequest>(); requests[host] = log; return log
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        let host = request.url?.host ?? ""
        Self.lock.lock(); let handler = Self.handlers[host]; Self.lock.unlock(); Self.log(host).append(request)
        let (status, body) = handler?(request) ?? (404, ["error": "no route"])
        if body is PendingResponse { return }
        if let later = body as? Later {
            nonisolated(unsafe) let me = self, answer = later.body
            let log = Self.log(host), deadline = Date.now.addingTimeInterval(5)
            DispatchQueue.global().async {
                while !later.until.isSubset(of: Set(log.all.compactMap { $0.url?.path })) {
                    guard Date.now < deadline else { return me.answer(status: 500, body: ["error": "barrier timed out"]) }
                    Thread.sleep(forTimeInterval: 0.01)
                }
                me.answer(status: later.status, body: answer)
            }
            return
        }
        if let delayed = body as? Delayed {
            nonisolated(unsafe) let me = self, answer = delayed.body
            let seconds = Double(delayed.after.components.seconds) + Double(delayed.after.components.attoseconds) / 1e18
            DispatchQueue.global().asyncAfter(deadline: .now() + seconds) {
                me.answer(status: delayed.status, body: answer)
            }
            return
        }
        answer(status: status, body: body)
    }

    private func answer(status: Int, body: Any) {
        if let error = body as? Error {
            client?.urlProtocol(self, didFailWithError: error)
            return
        }
        // A 3xx with `["location": path or URL]` redirects; URLSession follows it like GitHub's renamed-repo redirect.
        if (300..<400).contains(status), let location = (body as? [String: Any])?["location"] as? String, let target = URL(string: location, relativeTo: request.url)?.absoluteURL {
            let redirect = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Location": target.absoluteString])!
            var next = URLRequest(url: target); next.allHTTPHeaderFields = request.allHTTPHeaderFields
            client?.urlProtocol(self, wasRedirectedTo: next, redirectResponse: redirect); return
        }
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        // P52: a `Data` body is sent as it is (an answer that is not JSON).
        client?.urlProtocol(self, didLoad: (body as? Data) ?? (try? JSONSerialization.data(withJSONObject: body)) ?? Data())
        client?.urlProtocolDidFinishLoading(self)
    }
    override func stopLoading() {}
}

/// Fails every request as unreachable, like a fixture host that does not exist, so no probe ever reaches the system
/// HTTP stack.
final class UnreachableProtocol: URLProtocol, @unchecked Sendable {
    static let session: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral; configuration.protocolClasses = [UnreachableProtocol.self]
        return URLSession(configuration: configuration)
    }()
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() { client?.urlProtocol(self, didFailWithError: URLError(.cannotConnectToHost)) }
    override func stopLoading() {}
}

extension AppStore {
    /// P39: tests with one chat streaming read its turn without naming the chat.
    var soleTurn: ConversationTurn? { runningTurns.count == 1 ? runningTurns.values.first : nil }
}

extension URLRequest {
    /// The body of a request as a URL protocol sees it: `httpBody`, or the stream URLSession turned it into.
    var bodyData: Data? {
        if let httpBody { return httpBody }
        guard let stream = httpBodyStream else { return nil }
        stream.open(); defer { stream.close() }
        var data = Data(), buffer = [UInt8](repeating: 0, count: 4_096)
        while stream.hasBytesAvailable { let read = stream.read(&buffer, maxLength: buffer.count); if read <= 0 { break }; data.append(buffer, count: read) }
        return data
    }
}

extension AppStore {
    /// A server beside THE server, as a list an older build saved it: one server's `saveHerdrServer` replaces THE
    /// server instead (0.8.154). For tests of what still copes with such a list (migration, removal, moves).
    func addLegacyHerdrServer(_ server: HerdrServer, token: String?) {
        saveHerdrServers(herdrServers.filter { $0.id != server.id } + [server])
        if let token, !token.isEmpty { setHerdrToken(token, for: server) }
    }
}

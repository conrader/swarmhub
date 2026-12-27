import Foundation
import Testing
@testable import AgentApp

@Test @MainActor func unsupportedRuntimeSignInShowsAndAnnouncesServerReason() async {
    let reason = "SwarmHub can sign in Codex, Claude Code and Antigravity. Sign this AI in on the server."
    let http = MockHTTPProtocol.serve { _ in (400, ["error": reason]) }
    let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
    let state = RuntimeSignInState()
    var announcements = [String]()
    await state.begin { try await client.startSignIn(template: "opencode") } announce: { announcements.append($0) }
    #expect(state.sheet == nil)
    #expect(state.errorMessage == "Sign-in failed. " + reason)
    #expect(announcements == [state.errorMessage])
    #expect(MockHTTPProtocol.recorded(http.host).last?.url?.path == "/api/runtime-account/opencode/sign-in")
}

@Test @MainActor func olderServerSignInShowsAndAnnouncesUpdateAdvice() async {
    let http = MockHTTPProtocol.serve { _ in (404, [:]) }
    let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
    let state = RuntimeSignInState()
    var announcements = [String]()
    await state.begin { try await client.startSignIn(template: nil) } announce: { announcements.append($0) }
    #expect(state.sheet == nil)
    #expect(state.errorMessage == "Sign-in failed. Update the SwarmHub service to sign in here, or sign in directly on the server.")
    #expect(announcements == [state.errorMessage])
    #expect(MockHTTPProtocol.recorded(http.host).last?.url?.path == "/api/runtime-account/sign-in")

    let success = HerdrClient.SignInStart(agent: .init(address: "login", createdMs: 42), program: "Codex")
    await state.begin { success } announce: { announcements.append($0) }
    #expect(state.sheet == success && state.errorMessage == nil)
    #expect(announcements.count == 1)
}

/// Only an app beside its server asks for this Mac's browser; every other sign-in is asked for as before.
@Test func aSignInAsksForTheLocalBrowserOnlyBesideTheServer() async throws {
    let bodies = LockedTrace()
    let http = MockHTTPProtocol.serve { request in
        bodies.add(String(decoding: request.bodyData ?? Data(), as: UTF8.self))
        return (200, ["agent": ["address": "t1", "created_ms": 7], "program": "Codex", "template": "swarmhub-codex"] as [String: Any])
    }
    let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
    let start = try await client.startSignIn(template: "swarmhub-codex", localBrowser: true)
    #expect(start.template == "swarmhub-codex", "the sheet starts the same sign-in again with it")
    _ = try await client.startSignIn(template: "swarmhub-codex")
    #expect(bodies.read() == [#"{"local_browser":true}"#, "{}"])
}

/// A login that ended with an error keeps the sheet open; one that ended well, or on an older server that does not
/// say how, closes it.
@Test func aFailedSignInIsToldFromAFinishedOne() async throws {
    let answers: [([String: Any], AISignInSheet.Ending)] = [
        (["live": true, "url": "https://auth.openai.com/oauth/authorize", "browser": true], .running),
        (["live": false, "failed": true, "exit_code": 1], .failed),
        (["live": false], .done),
    ]
    for (answer, ending) in answers {
        let data = try JSONSerialization.data(withJSONObject: answer)
        let http = MockHTTPProtocol.serve { _ in (200, (try? JSONSerialization.jsonObject(with: data)) ?? [String: Any]()) }
        let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
        let status = try await client.signInStatus(.init(address: "t1", createdMs: 7))
        #expect(AISignInSheet.ending(status) == ending)
        #expect(status.browser == (answer["browser"] as? Bool) && status.exitCode == (answer["exit_code"] as? Int))
    }
    let hints = [AISignInSheet.hint(code: true), AISignInSheet.hint(code: false), AISignInSheet.hint(code: false, browser: true)]
    #expect(Set(hints).count == 3)
}

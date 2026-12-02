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

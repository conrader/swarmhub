import Testing
@testable import AgentApp

/// "Sign in…" showed beside an AI that was signed in (reported 2 Dec 14:02): the server could not tell (Antigravity's
/// account was "unreported"), and the row offered a sign-in for anything not confirmed signed in. The link is for a
/// program that is signed out or whose status cannot be read; an account the server does not report is no reason.
@Suite("RuntimeAccountSignInLinkTests")
struct RuntimeAccountSignInLinkTests {
    @Test func linkShowsOnlyForSignedOutOrUnreadableStatus() {
        let row = RuntimeAccountRow.self
        #expect(row.showsSignIn(state: .signedOut, hasAccount: true, unavailable: false, legacyStatus: false))
        #expect(!row.showsSignIn(state: .signedIn, hasAccount: true, unavailable: false, legacyStatus: false))
        #expect(!row.showsSignIn(state: .unreported, hasAccount: true, unavailable: false, legacyStatus: false))
        #expect(row.showsSignIn(state: nil, hasAccount: false, unavailable: true, legacyStatus: false))
        #expect(row.showsSignIn(state: nil, hasAccount: false, unavailable: false, legacyStatus: true))
        #expect(!row.showsSignIn(state: nil, hasAccount: false, unavailable: false, legacyStatus: false))
    }
}

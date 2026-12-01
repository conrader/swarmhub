import Foundation
import Testing
@testable import AgentApp

@Test func thePairingCodeCarriesTheAddressAndTokenAsAURL() throws {
    let token = String(repeating: "ab", count: 32)
    let link = try #require(PhonePairing.link(host: " serwerdmt.tail9861ea.ts.net:8444 ", token: token))
    #expect(link == "swarmhub://connect?v=1&address=https://serwerdmt.tail9861ea.ts.net:8444&token=\(token)")
    let parts = try #require(URLComponents(string: link))
    #expect(parts.queryItems?.first { $0.name == "address" }?.value == "https://serwerdmt.tail9861ea.ts.net:8444")
    #expect(PhonePairing.link(host: "", token: token) == nil && PhonePairing.link(host: "a.ts.net", token: "") == nil)
    #expect(PhonePairing.image(link) != nil)
}

@Test func aWorkspaceSaysWhichPhoneAddressesItAllows() throws {
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    let page = try decoder.decode(HerdrClient.Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[],"remote_hosts":["a.ts.net:8444"]}"#.utf8))
    #expect(page.remoteHosts == ["a.ts.net:8444"])
    let older = try decoder.decode(HerdrClient.Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[]}"#.utf8))
    #expect(older.remoteHosts == nil)
}

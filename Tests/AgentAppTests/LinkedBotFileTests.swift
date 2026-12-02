import Foundation
import Testing
@testable import AgentApp

private let bot = UUID(uuidString: "264AA7D8-3C46-48C1-974A-D13023343A35")!
private let source = LinkedBotFiles(serverID: "vps", botID: bot)
private let studyLink = URL(string: "file:///root/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/research/studies/study.md")!
private let published = HerdrReplyResults(serverID: "vps", items: [
    HerdrPublishedResult(.init(id: 7, kind: "artifact", text: "", state: "saved", detail: "report.pdf"))!,
])

@Test func aLinkToAnUnpublishedFileOnARemoteBotGoesToItsServer() throws {
    let action = ReplyLinkAction.resolve(studyLink, published: published, media: [], localMedia: false, linkedFiles: source)
    let file = LinkedBotFile(serverID: "vps", botID: bot, path: "/root/swarmhub-agents/264aa7d8-3c46-48c1-974a-d13023343a35/research/studies/study.md")
    #expect(action == .linked(file))
    #expect(file.name == "study.md")
    #expect(file.openingLabel == "Opening study.md from the bot’s server…")
    // A bare absolute path is a link to the same machine.
    #expect(ReplyLinkAction.resolve(URL(string: "/srv/notes.md")!, published: nil, media: [], localMedia: false, linkedFiles: source)
        == .linked(.init(serverID: "vps", botID: bot, path: "/srv/notes.md")))
}

@Test func publicationsMediaAndOtherLinksKeepTheirOwnHandling() {
    let report = URL(string: "file:///root/swarmhub-agents/x/report.pdf")!
    #expect(ReplyLinkAction.resolve(report, published: published, media: [], localMedia: false, linkedFiles: source) == .publication(URL(fileURLWithPath: "/root/swarmhub-agents/x/report.pdf")))
    let shot = URL(fileURLWithPath: "/tmp/shot.png")
    #expect(ReplyLinkAction.resolve(shot, published: nil, media: [shot], localMedia: false, linkedFiles: source) == .media(shot))
    #expect(ReplyLinkAction.resolve(URL(string: "https://example.com/a.md")!, published: nil, media: [], localMedia: false, linkedFiles: source) == .none)
    // On this Mac the path opens as it is.
    #expect(ReplyLinkAction.resolve(studyLink, published: nil, media: [], localMedia: true, linkedFiles: source) == .none)
    // Without a bot server to ask (a helper's reply, a demo bot) the alert explains.
    #expect(ReplyLinkAction.resolve(studyLink, published: nil, media: [], localMedia: false, linkedFiles: nil) == .serverOnly("study.md"))
}

@Test func theRouteNamesTheBotsFolderAndEncodesThePathAsOneQueryValue() {
    let file = LinkedBotFile(serverID: "vps", botID: bot, path: "/root/a b/R&D=1+2#3%?.md")
    #expect(file.route == "/api/bots/264aa7d8-3c46-48c1-974a-d13023343a35/linked-file?path=/root/a%20b/R%26D%3D1%2B2%233%25%3F.md")
    let other = LinkedBotFile(serverID: "vps", botID: bot, path: "/root/other/R&D=1+2#3%?.md")
    #expect(file.keptFolder != other.keptFolder)
    #expect(file.keptFolder == LinkedBotFile(serverID: "other", botID: bot, path: file.path).keptFolder)
}

@Test func aRefusalCarriesTheServersReasonAndAnOldServerSaysToUpdate() {
    let refused = HerdrClient.linkedFileFailure(status: 422, body: Data(#"{"error":"This file is outside the bot’s own folder."}"#.utf8))
    #expect(refused.errorDescription == "This file is outside the bot’s own folder.")
    let gone = HerdrClient.linkedFileFailure(status: 404, body: Data(#"{"error":"This file is no longer on the bot’s machine."}"#.utf8))
    #expect(gone.errorDescription == "This file is no longer on the bot’s machine.")
    #expect(HerdrClient.linkedFileFailure(status: 404, body: Data()).errorDescription == HerdrClient.linkedFilesUnsupported)
    #expect(HerdrClient.linkedFileFailure(status: 401, body: Data()) == .unauthorized)
}

import Foundation
import Testing
@testable import AgentApp

struct ReplyAttachmentTests {
    @Test func groupsMediaIndependentlyAndPreservesOrder() throws {
        let message = UUID()
        let files = ["one.PNG", "report.pdf", "movie.mp4", "two.jpg", "package.zip", "demo.mov"]
        let attachments = try files.enumerated().map { index, filename in
            let row = HerdrClient.Item(id: index + 1, kind: "artifact", text: "", detail: filename)
            let item = try #require(HerdrPublishedResult(row))
            return ReplyAttachment(item, messageID: message, serverID: "workspace")
        }
        let groups = ChatAttachmentGroups(attachments)
        #expect(groups.images.map(\.filename) == ["one.PNG", "two.jpg"])
        #expect(groups.videos.map(\.filename) == ["movie.mp4", "demo.mov"])
        #expect(groups.files.map(\.filename) == ["report.pdf", "package.zip"])
    }

    @Test func columnCountUsesTwoColumnsForTwoOrFourImages() {
        #expect((0...8).map(ChatAttachmentGroups.columns(for:)) == [1, 1, 2, 3, 2, 3, 3, 3, 3])
    }

    @Test func lightboxNavigationStopsAtEitherEnd() {
        #expect(ChatAttachmentGroups.nextIndex(from: 0, by: -1, count: 0) == 0)
        #expect(ChatAttachmentGroups.nextIndex(from: 0, by: -1, count: 3) == 0)
        #expect(ChatAttachmentGroups.nextIndex(from: 0, by: 1, count: 3) == 1)
        #expect(ChatAttachmentGroups.nextIndex(from: 2, by: -1, count: 3) == 1)
        #expect(ChatAttachmentGroups.nextIndex(from: 2, by: 1, count: 3) == 2)
    }

    @Test func downloadNameUsesOnlySafeLeaf() {
        #expect(ChatAttachmentFileActions.safeName("../../photo.jpg") == "photo.jpg")
        #expect(ChatAttachmentFileActions.safeName("..\\folder\\report.csv") == "report.csv")
        #expect(ChatAttachmentFileActions.safeName(" /folder/.hidden") == "Attachment")
        #expect(ChatAttachmentFileActions.safeName("/") == "Attachment")
        #expect(ChatAttachmentFileActions.safeName("report:\u{0000}final.pdf") == "report-final.pdf")
    }

    @Test func savesWithoutReplacingFilesOrFollowingDestinationSymlinks() async throws {
        let fm = FileManager.default
        let folder = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try fm.createDirectory(at: folder, withIntermediateDirectories: false)
        defer { try? fm.removeItem(at: folder) }

        let source = folder.appendingPathComponent("source")
        let bytes = Data("new attachment".utf8)
        try bytes.write(to: source)
        let existing = folder.appendingPathComponent("photo.jpg")
        let previous = Data("previous attachment".utf8)
        try previous.write(to: existing)
        let symlink = folder.appendingPathComponent("photo (2).jpg")
        let missing = folder.appendingPathComponent("missing")
        try fm.createSymbolicLink(at: symlink, withDestinationURL: missing)

        async let first = ChatAttachmentFileActions.shared.save(source, filename: "../../photo.jpg", directory: folder)
        async let second = ChatAttachmentFileActions.shared.save(source, filename: "photo.jpg", directory: folder)
        let saved = try await [first, second]
        #expect(Set(saved.map(\.lastPathComponent)) == ["photo (3).jpg", "photo (4).jpg"])
        #expect(try Data(contentsOf: existing) == previous)
        #expect(!fm.fileExists(atPath: missing.path))
        for url in saved {
            #expect(try Data(contentsOf: url) == bytes)
        }
    }
}

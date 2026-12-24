import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

struct RelativeMarkdownLinkTests {
    private let botID = UUID(uuidString: "264AA7D8-3C46-48C1-974A-D13023343A35")!
    private let workspaceRoot = "/Users/example/swarmhub-agents"
    private var botWorkspaceURL: URL {
        URL(fileURLWithPath: "\(workspaceRoot)/\(botID.uuidString.lowercased())", isDirectory: true)
    }

    // MARK: - Relative media & docs resolution

    @Test func relativeMediaLinksResolveAgainstWorkspaceDirectory() throws {
        let shot = try #require(URL(string: "./shot.png"))
        let video = try #require(URL(string: "assets/demo.mp4"))
        let nested = try #require(URL(string: "screenshots/shot.png"))

        #expect(ReplyMediaLink.relativeFilePath(shot) == "shot.png")
        #expect(ReplyMediaLink.relativeFilePath(video) == "assets/demo.mp4")
        #expect(ReplyMediaLink.relativeFilePath(nested) == "screenshots/shot.png")

        let resolvedShot = try #require(ReplyMediaLink.resolvedMediaFileURL(shot, relativeTo: [botWorkspaceURL]))
        let resolvedVideo = try #require(ReplyMediaLink.resolvedMediaFileURL(video, relativeTo: [botWorkspaceURL]))
        #expect(resolvedShot.path == "\(botWorkspaceURL.path)/shot.png")
        #expect(resolvedVideo.path == "\(botWorkspaceURL.path)/assets/demo.mp4")
        #expect(ChatMediaKind(filename: resolvedShot.path) == .image)
        #expect(ChatMediaKind(filename: resolvedVideo.path) == .video)

        // Markdown prose extraction with workspace base resolves relative media links.
        let markdown = "Preview [shot](./shot.png), [demo](assets/demo.mp4), and [spec](docs/spec.md)."
        let prose = TranscriptText(reply: markdown, segments: nil).parts.flatMap { $0 }.flatMap(\.prose)
        let mediaLinks = ReplyMediaLink.links(in: prose, anyFile: false, relativeTo: [botWorkspaceURL])
        #expect(mediaLinks.map(\.url.path) == [
            "\(botWorkspaceURL.path)/shot.png",
            "\(botWorkspaceURL.path)/assets/demo.mp4",
        ])
        let allFileLinks = ReplyMediaLink.links(in: prose, anyFile: true, relativeTo: [botWorkspaceURL])
        #expect(allFileLinks.map(\.url.path) == [
            "\(botWorkspaceURL.path)/shot.png",
            "\(botWorkspaceURL.path)/assets/demo.mp4",
            "\(botWorkspaceURL.path)/docs/spec.md",
        ])
    }

    @Test func relativeDocsStripLineAnchorsDecodeSpacesAndNormalizeSubpaths() throws {
        let spec = try #require(URL(string: "docs/spec.md"))
        let anchored = try #require(URL(string: "README.md#L10-L20"))
        let encoded = try #require(URL(string: "docs/my%20notes/final%20spec.md#L10-L20"))
        let innerParent = try #require(URL(string: "docs/sub/../spec.md"))
        let mediaEncoded = try #require(URL(string: "./my%20shots/screen%201.png"))

        #expect(ReplyMediaLink.relativeFilePath(spec) == "docs/spec.md")
        #expect(ReplyMediaLink.relativeFilePath(anchored) == "README.md")
        #expect(ReplyMediaLink.relativeFilePath(encoded) == "docs/my notes/final spec.md")
        #expect(ReplyMediaLink.relativeFilePath(innerParent) == "docs/spec.md")
        #expect(ReplyMediaLink.relativeFilePath(mediaEncoded) == "my shots/screen 1.png")

        #expect(ReplyMediaLink.resolvedFileURL(anchored, relativeTo: botWorkspaceURL)?.path == "\(botWorkspaceURL.path)/README.md")
        #expect(ReplyMediaLink.resolvedFileURL(encoded, relativeTo: botWorkspaceURL)?.path == "\(botWorkspaceURL.path)/docs/my notes/final spec.md")
        #expect(ReplyMediaLink.resolvedMediaFileURL(mediaEncoded, relativeTo: [botWorkspaceURL])?.path == "\(botWorkspaceURL.path)/my shots/screen 1.png")
    }

    @Test func pathTraversalCannotEscapeBaseDirectory() throws {
        for raw in ["../other.md", "../../etc/passwd", "docs/../../etc/passwd", "./../secret.txt"] {
            let url = try #require(URL(string: raw))
            #expect(ReplyMediaLink.isEscapingRelativePath(url), "expected escaping traversal for \(raw)")
            #expect(ReplyMediaLink.relativeFilePath(url) == nil, "must refuse \(raw)")
            #expect(ReplyMediaLink.resolvedFileURL(url, relativeTo: botWorkspaceURL) == nil, "must not resolve \(raw)")
            let action = ReplyLinkAction.resolve(
                url,
                published: nil,
                media: [],
                localMedia: false,
                linkedFiles: LinkedBotFiles(serverID: "mini-m4", botID: botID, workspaceRoot: workspaceRoot)
            )
            if case .refused = action {
                // expected
            } else {
                Issue.record("Expected .refused for \(raw), got \(action)")
            }
        }
    }

    // MARK: - Library & Multi-Directory Resolution

    @Test func libraryRelativeLinksResolveWithinSkillAndRefuseEscape() throws {
        let files = ["SKILL.md", "references/guide.md", "references/my api.md", "scripts/check.sh"]
        let expected = [
            ("references/guide.md", "SKILL.md", "references/guide.md"),
            ("./references/guide.md#L10-L20", "SKILL.md", "references/guide.md"),
            ("references/my%20api.md", "SKILL.md", "references/my api.md"),
            ("../SKILL.md", "references/guide.md", "SKILL.md"),
        ]
        for (raw, current, target) in expected {
            let url = try #require(URL(string: raw))
            #expect(ReplyMediaLink.resolveLibraryFile(url, currentFile: current, availableFiles: files) == target)
        }
        for (raw, current) in [("../../etc/passwd", "references/guide.md"), ("https://example.com/guide.md", "SKILL.md"), ("missing.md", "SKILL.md")] {
            let url = try #require(URL(string: raw))
            #expect(ReplyMediaLink.resolveLibraryFile(url, currentFile: current, availableFiles: files) == nil)
        }
    }

    @Test func publishedLibraryFilesMatchRelativeLinks() throws {
        let published = HerdrReplyResults(serverID: "mini-m4", items: [
            try #require(HerdrPublishedResult(.init(id: 42, kind: "artifact", text: "", state: "saved", detail: "overview.png"))),
            try #require(HerdrPublishedResult(.init(id: 43, kind: "artifact", text: "", state: "saved", detail: "spec.md"))),
        ])
        let pubOverview = try #require(URL(string: "./overview.png"))
        let pubSubOverview = try #require(URL(string: "screenshots/overview.png"))
        let pubSpec = try #require(URL(string: "docs/spec.md#L10-L20"))
        let pubEscape = try #require(URL(string: "../../overview.png"))
        let pubExternal = try #require(URL(string: "https://example.com/overview.png"))
        #expect(published.publication(forLink: pubOverview)?.id == 42)
        #expect(published.publication(forLink: pubSubOverview)?.id == 42)
        #expect(published.publication(forLink: pubSpec)?.id == 43)
        #expect(published.publication(forLink: pubEscape) == nil)
        #expect(published.publication(forLink: pubExternal) == nil)

        let action = ReplyLinkAction.resolve(
            pubOverview,
            published: published,
            media: [],
            localMedia: false,
            linkedFiles: LinkedBotFiles(serverID: "mini-m4", botID: botID, workspaceRoot: workspaceRoot)
        )
        #expect(action == .publication(URL(fileURLWithPath: "\(botWorkspaceURL.path)/overview.png")))
    }

    @Test func localResolutionChecksWorkspaceProjectAndLibraryDirectories() throws {
        let temp = FileManager.default.temporaryDirectory.appending(path: "rel-links-\(UUID().uuidString)", directoryHint: .isDirectory)
        defer { try? FileManager.default.removeItem(at: temp) }
        let workspace = temp.appending(path: "workspace", directoryHint: .isDirectory)
        let project = temp.appending(path: "project", directoryHint: .isDirectory)
        let library = temp.appending(path: "library", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: workspace, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: project.appending(path: "docs"), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: library.appending(path: "skills/demo"), withIntermediateDirectories: true)
        let projectDoc = project.appending(path: "docs/spec.md")
        let libraryDoc = library.appending(path: "skills/demo/SKILL.md")
        try Data("# Spec".utf8).write(to: projectDoc)
        try Data("# Skill".utf8).write(to: libraryDoc)

        let bases = [workspace, project, library]
        let resolvedProject = ReplyLinkAction.resolve(
            try #require(URL(string: "docs/spec.md#L10-L20")),
            published: nil,
            media: [],
            localMedia: true,
            linkedFiles: nil,
            baseDirectories: bases,
            checkExistence: true
        )
        #expect(resolvedProject == .localFile(URL(fileURLWithPath: projectDoc.path)))

        let resolvedLibrary = ReplyLinkAction.resolve(
            try #require(URL(string: "skills/demo/SKILL.md")),
            published: nil,
            media: [],
            localMedia: true,
            linkedFiles: nil,
            baseDirectories: bases,
            checkExistence: true
        )
        #expect(resolvedLibrary == .localFile(URL(fileURLWithPath: libraryDoc.path)))
    }

    // MARK: - Remote Workspace URL Routing

    @Test func remoteWorkspaceRoutesRelativeLinksToBotLinkedFileEndpoint() throws {
        let withRoot = LinkedBotFiles(serverID: "mini-m4", botID: botID, workspaceRoot: workspaceRoot)
        let action = ReplyLinkAction.resolve(
            try #require(URL(string: "docs/my%20spec.md#L10-L20")),
            published: nil,
            media: [],
            localMedia: false,
            linkedFiles: withRoot
        )
        let expectedPath = "\(workspaceRoot)/\(botID.uuidString.lowercased())/docs/my spec.md"
        let expectedFile = LinkedBotFile(serverID: "mini-m4", botID: botID, path: expectedPath)
        #expect(action == .linked(expectedFile))
        #expect(expectedFile.route == "/api/bots/\(botID.uuidString.lowercased())/linked-file?path=\(workspaceRoot)/\(botID.uuidString.lowercased())/docs/my%20spec.md")

        // When workspaceRoot is not cached yet, LinkedBotFile carries the safe relative path for lazy resolution.
        let withoutRoot = LinkedBotFiles(serverID: "mini-m4", botID: botID)
        let lazyAction = ReplyLinkAction.resolve(
            try #require(URL(string: "./shot.png")),
            published: nil,
            media: [],
            localMedia: false,
            linkedFiles: withoutRoot
        )
        let lazyFile = LinkedBotFile(serverID: "mini-m4", botID: botID, path: "shot.png")
        #expect(lazyAction == .linked(lazyFile))
        #expect(lazyFile.isRelative)
        #expect(lazyFile.resolved(workspaceRoot: workspaceRoot) == LinkedBotFile(
            serverID: "mini-m4",
            botID: botID,
            path: "\(workspaceRoot)/\(botID.uuidString.lowercased())/shot.png"
        ))
    }

    @MainActor @Test func storeLazilyResolvesRemoteWorkspaceRootAndFetchesRelativeFile() async throws {
        let remoteRoot = "/Users/remote/swarmhub-agents"
        let expectedPath = "\(remoteRoot)/\(botID.uuidString.lowercased())/docs/spec.md"
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": [], "workspace_root": remoteRoot])
            case "/api/bots/\(self.botID.uuidString.lowercased())/linked-file":
                return (200, Data("# Remote Spec\n".utf8))
            default:
                return (404, ["error": "Unknown route"])
            }
        }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "mini-m4", name: "Mini M4", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }

        let relativeFile = LinkedBotFile(serverID: server.id, botID: botID, path: "docs/spec.md")
        let data = try await store.linkedBotFile(relativeFile)
        #expect(String(decoding: data, as: UTF8.self) == "# Remote Spec\n")
        #expect(store.herdrWorkspaceRoots[server.id] == remoteRoot)
        let expectedRoute = LinkedBotFile(serverID: server.id, botID: botID, path: expectedPath).route
        #expect(MockHTTPProtocol.recorded(http.host).contains { $0.url?.absoluteString == "http://\(http.host)\(expectedRoute)" })
    }

    // MARK: - External Links Untouched & Scheme-less URLs Blocked From NSWorkspace

    @MainActor @Test func externalLinksStayUntouchedAndSchemelessURLsNeverReachNSWorkspace() throws {
        let source = LinkedBotFiles(serverID: "mini-m4", botID: botID, workspaceRoot: workspaceRoot)
        for external in ["https://example.com/docs/spec.md", "http://example.com/shot.png", "mailto:ops@example.com"] {
            let url = try #require(URL(string: external))
            #expect(ReplyLinkAction.resolve(url, published: nil, media: [], localMedia: false, linkedFiles: source) == .none)
            #expect(ExternalLink.canOpenURL(url), "external URL must stay openable: \(external)")
        }

        // Valid absolute file:// URLs remain intact for ExternalLink.
        let absoluteFile = try #require(URL(string: "file:///tmp/report.pdf"))
        #expect(ExternalLink.canOpenURL(absoluteFile))

        // Invalid / scheme-less URLs MUST NOT reach NSWorkspace.shared.open (would trigger OSStatus -50).
        let probe = "probe-rel-\(UUID().uuidString)"
        let invalidRawURLs = [
            "./foo.png",
            "docs/bar.md",
            "screenshots/shot.png",
            "README.md#L10-L20",
            "../other.md",
            "../../etc/passwd",
            "#section-heading",
            "//example.com/no-scheme.png",
            "https://",
            "mailto:",
        ]
        for raw in invalidRawURLs {
            let url = try #require(URL(string: raw))
            #expect(!ExternalLink.canOpenURL(url), "must reject invalid/scheme-less URL: \(raw)")
            #expect(!ExternalLink.open(url, probe: probe), "ExternalLink.open must return false for \(raw)")
        }
        #expect(TestRunSentinelRecorder.probes.all.filter { $0.hasPrefix(probe) }.isEmpty,
                "invalid/scheme-less URLs must be rejected before reaching NSWorkspace or TestRunGuard")
    }

    @MainActor @Test func clickingRelativeMarkdownLinkInRemoteReplyRoutesToServerAndNeverOpensExternally() async throws {
        let remoteRoot = "/Users/remote/swarmhub-agents"
        let bot = Bot(id: botID, name: "RemoteBot", backend: .herdr)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": [], "workspace_root": remoteRoot])
            case "/api/bots/\(self.botID.uuidString.lowercased())/linked-file":
                return (422, ["error": "Fixture refusal"])
            default:
                return (404, ["error": "Unknown route"])
            }
        }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "mini-m4", name: "Mini M4", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)
        let message = ChatMessage(role: .assistant, content: "See [Spec](docs/spec.md#L10-L20) and [Bad](../../etc/passwd).")
        bot.messages = [message]

        let selection = MessageSelection()
        selection.show(rows: [message], conversation: UUID(), body: store.transcriptBody) { store.copiedMessage($0, botName: "RemoteBot") }
        var externallyOpened: [URL] = []
        let row = MessageView(message: message, actionTarget: .bot(botID: bot.id))
            .environment(\.openURL, OpenURLAction { externallyOpened.append($0); return .handled })
        let host = NSHostingView(rootView: ScrollView {
            row.selectableMessage(message.id, in: selection)
                .messageSelectionContent(selection)
        }.environmentObject(store).defaultAppStorage(store.defaults))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 360, height: 360), styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        selection.hoverTranscript(true)

        func runs(in root: NSView) -> [TranscriptTextView] {
            ((root as? TranscriptTextView).map { [$0] } ?? []) + root.subviews.flatMap(runs)
        }
        let contentView = try #require(window.contentView)
        let view = try #require(runs(in: contentView).first { $0.string.contains("Spec") })
        view.clicked(onLink: try #require(URL(string: "docs/spec.md#L10-L20")), at: 0)
        let expectedRoute = LinkedBotFile(
            serverID: server.id,
            botID: bot.id,
            path: "\(remoteRoot)/\(bot.id.uuidString.lowercased())/docs/spec.md"
        ).route
        try await waitUntil {
            MockHTTPProtocol.recorded(http.host).contains { $0.url?.absoluteString == "http://\(http.host)\(expectedRoute)" }
        }
        // Traversal link must also never escape to external opener.
        view.clicked(onLink: try #require(URL(string: "../../etc/passwd")), at: 0)
        #expect(externallyOpened.isEmpty)
    }

    // MARK: - Review-22 Regressions

    @MainActor @Test func remoteRelativeLinkIgnoresProjectAndLibraryFallbacksWhenWorkspaceRootIsUncached() async throws {
        let remoteRoot = "/Users/remote/swarmhub-agents"
        let projectDir = "/Users/remote/my-project"
        let libraryDir = "/Users/remote/.config/skillshare"

        // 1. Model-level check: LinkedBotFiles.file(forLink:) must resolve relative links ONLY against
        //    botWorkspaceDirectory, falling back to a relative LinkedBotFile when workspaceRoot == nil.
        let uncachedRemote = LinkedBotFiles(
            serverID: "mini-m4",
            botID: botID,
            workspaceRoot: nil,
            projectDirectories: [projectDir],
            libraryDirectory: libraryDir
        )
        let specURL = try #require(URL(string: "docs/spec.md#L10-L20"))
        let relativeFile = LinkedBotFile(serverID: "mini-m4", botID: botID, path: "docs/spec.md")
        #expect(uncachedRemote.file(forLink: specURL) == relativeFile)
        #expect(relativeFile.isRelative)
        #expect(ReplyLinkAction.resolve(specURL, published: nil, media: [], localMedia: false, linkedFiles: uncachedRemote) == .linked(relativeFile))

        // 2. Store + UI click check: remote bot with granted project + library and workspaceRoot == nil
        //    must omit project/library fallbacks and lazily resolve via /api/workspace.
        let bot = Bot(id: botID, name: "RemoteBot", backend: .herdr)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace":
                return (200, ["core": "c", "agents": [], "templates": [], "workspace_root": remoteRoot])
            case "/api/bots/\(self.botID.uuidString.lowercased())/linked-file":
                return (200, Data("# Remote Spec\n".utf8))
            default:
                return (404, ["error": "Unknown route"])
            }
        }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: "mini-m4", name: "Mini M4", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)

        let project = HerdrProject(id: 7, name: "MyProject", machine: "mini-m4", folder: projectDir)
        store.herdrProjectModels[server.id] = HerdrProjectsModel(showing: HerdrMachines(), projects: [project])
        store.setHerdrProjects([HerdrBotProject(project)], for: bot)
        store.herdrLibraryModels[server.id] = HerdrLibraryModel(
            preset: .init(library: HerdrLibrary(installed: true, source: libraryDir))
        )
        #expect(store.herdrWorkspaceRoots[server.id] == nil)

        let message = ChatMessage(role: .assistant, content: "See [Spec](docs/spec.md#L10-L20) and [Shot](./shot.png).")
        bot.messages = [message]

        let linked = try #require(store.linkedFiles(message, target: .bot(botID: bot.id)))
        #expect(linked.workspaceRoot == nil)
        #expect(linked.projectDirectories == [projectDir])
        #expect(linked.libraryDirectory == libraryDir)
        #expect(store.replyLinkBaseDirectories(message, target: .bot(botID: bot.id)).isEmpty)

        let selection = MessageSelection()
        selection.show(rows: [message], conversation: UUID(), body: store.transcriptBody) { store.copiedMessage($0, botName: "RemoteBot") }
        var externallyOpened: [URL] = []
        let row = MessageView(message: message, actionTarget: .bot(botID: bot.id))
            .environment(\.openURL, OpenURLAction { externallyOpened.append($0); return .handled })
        let host = NSHostingView(rootView: ScrollView {
            row.selectableMessage(message.id, in: selection)
                .messageSelectionContent(selection)
        }.environmentObject(store).defaultAppStorage(store.defaults))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 360, height: 360), styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        selection.hoverTranscript(true)

        func runs(in root: NSView) -> [TranscriptTextView] {
            ((root as? TranscriptTextView).map { [$0] } ?? []) + root.subviews.flatMap(runs)
        }
        let contentView = try #require(window.contentView)
        let view = try #require(runs(in: contentView).first { $0.string.contains("Spec") })
        view.clicked(onLink: specURL, at: 0)

        let expectedRoute = LinkedBotFile(
            serverID: server.id,
            botID: bot.id,
            path: "\(remoteRoot)/\(bot.id.uuidString.lowercased())/docs/spec.md"
        ).route
        try await waitUntil {
            MockHTTPProtocol.recorded(http.host).contains { $0.url?.absoluteString == "http://\(http.host)\(expectedRoute)" }
        }
        let recorded = MockHTTPProtocol.recorded(http.host).compactMap { $0.url?.absoluteString }
        #expect(recorded.contains("http://\(http.host)/api/workspace"))
        #expect(!recorded.contains { $0.contains("my-project") || $0.contains("skillshare") })
        #expect(externallyOpened.isEmpty)
    }

    @MainActor @Test func schemelessLinkDoesNotFallThroughToOpenURLWhenOpenAttachmentReturnsFalse() throws {
        var externallyOpened: [URL] = []
        let message = ChatMessage(role: .assistant, content: "Open [Spec](docs/spec.md), [Bare](/tmp/bare.md), [BadFile](file:docs/spec.md), and [Web](https://example.com/ok).")
        let selection = MessageSelection()
        selection.show(rows: [message], conversation: UUID(), body: { $0.content }) {
            CopiedMessage(author: "Test", date: Date(), text: $0.content)
        }
        // No appStoreRef injected -> openAttachment returns false for non-media local files.
        let view = ProseBlock(
            text: message.content,
            replyID: message.id,
            localMedia: true,
            baseDirectories: [botWorkspaceURL]
        ).environment(\.openURL, OpenURLAction { externallyOpened.append($0); return .handled })
        let host = NSHostingView(rootView: ScrollView {
            view.selectableMessage(message.id, in: selection)
                .messageSelectionContent(selection)
        })
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 360, height: 240), styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        selection.hoverTranscript(true)

        func runs(in root: NSView) -> [TranscriptTextView] {
            ((root as? TranscriptTextView).map { [$0] } ?? []) + root.subviews.flatMap(runs)
        }
        let contentView = try #require(window.contentView)
        let textView = try #require(runs(in: contentView).first { $0.string.contains("Spec") })

        textView.clicked(onLink: try #require(URL(string: "docs/spec.md")), at: 0)
        textView.clicked(onLink: try #require(URL(string: "/tmp/bare.md")), at: 0)
        textView.clicked(onLink: try #require(URL(string: "file:docs/spec.md")), at: 0)
        textView.clicked(onLink: try #require(URL(string: "file:../etc/passwd")), at: 0)
        #expect(externallyOpened.isEmpty, "scheme-less and malformed file: links must never fall through to SwiftUI openURL")

        let external = try #require(URL(string: "https://example.com/ok"))
        textView.clicked(onLink: external, at: 0)
        #expect(externallyOpened == [external])
    }

    @Test func malformedRelativeFileURLsAreRefusedAndNeverFallThrough() throws {
        let source = LinkedBotFiles(serverID: "mini-m4", botID: botID, workspaceRoot: workspaceRoot)
        for raw in ["file:docs/spec.md", "file:../etc/passwd", "file://otherhost/etc/passwd", "file:"] {
            let url = try #require(URL(string: raw))
            #expect(ReplyMediaLink.localFileURL(url) == nil, "must not parse as valid local file URL: \(raw)")
            for isLocal in [false, true] {
                let action = ReplyLinkAction.resolve(
                    url,
                    published: nil,
                    media: [],
                    localMedia: isLocal,
                    linkedFiles: source
                )
                if case .refused = action {
                    // expected
                } else {
                    Issue.record("Expected .refused for \(raw) (localMedia=\(isLocal)), got \(action)")
                }
            }
        }
        for raw in ["file:docs/spec.md", "file:../etc/passwd", "file:"] {
            let url = try #require(URL(string: raw))
            #expect(!ExternalLink.canOpenURL(url), "ExternalLink.canOpenURL must reject malformed relative file URL: \(raw)")
        }
    }

    @MainActor @Test func missingSkillLibraryLinksReturnLibraryRefusalAndNeverReachRemoteAlertOrOpenURL() throws {
        let files = ["SKILL.md", "references/guide.md"]

        #expect(
            ReplyMediaLink.libraryLinkAction(for: try #require(URL(string: "references/guide.md")), currentFile: "SKILL.md", availableFiles: files)
                == .openFile("references/guide.md")
        )
        #expect(
            ReplyMediaLink.libraryLinkAction(for: try #require(URL(string: "../SKILL.md")), currentFile: "references/guide.md", availableFiles: files)
                == .openFile("SKILL.md")
        )
        #expect(
            ReplyMediaLink.libraryLinkAction(for: try #require(URL(string: "#overview")), currentFile: "SKILL.md", availableFiles: files)
                == .ignored
        )
        #expect(
            ReplyMediaLink.libraryLinkAction(for: try #require(URL(string: "https://example.com/guide.md")), currentFile: "SKILL.md", availableFiles: files)
                == .external
        )

        for (raw, current, expectedName) in [
            ("missing.md", "SKILL.md", "missing.md"),
            ("../missing.md", "references/guide.md", "missing.md"),
            ("../../etc/passwd", "references/guide.md", "passwd"),
            ("file:docs/spec.md", "SKILL.md", "spec.md"),
            ("file:///etc/passwd", "SKILL.md", "passwd"),
        ] {
            let url = try #require(URL(string: raw))
            let action = ReplyMediaLink.libraryLinkAction(for: url, currentFile: current, availableFiles: files)
            if case .unavailable(let name, let reason) = action {
                #expect(name == expectedName)
                #expect(!reason.localizedCaseInsensitiveContains("bot’s machine"))
                #expect(!reason.localizedCaseInsensitiveContains("publish"))
            } else {
                Issue.record("Expected .unavailable for \(raw), got \(action)")
            }
        }

        // Verify clicking a broken relative link in MarkdownContent with LibraryPreviewFile's handler
        // consumes the click with a library refusal and never falls through to ReplyLinkAction or openURL.
        var externallyOpened: [URL] = []
        var refusedInLibrary: [(String, String)] = []
        let message = ChatMessage(role: .assistant, content: "See [Missing](missing.md) and [External](https://example.com/docs).")
        let selection = MessageSelection()
        selection.show(rows: [message], conversation: UUID(), body: { $0.content }) {
            CopiedMessage(author: "Test", date: Date(), text: $0.content)
        }
        let view = MarkdownContent(
            message: message,
            onLibraryLink: { url in
                switch ReplyMediaLink.libraryLinkAction(for: url, currentFile: "SKILL.md", availableFiles: files) {
                case .openFile, .ignored:
                    return true
                case .unavailable(let name, let reason):
                    refusedInLibrary.append((name, reason))
                    return true
                case .external:
                    return false
                }
            }
        ).environment(\.openURL, OpenURLAction { externallyOpened.append($0); return .handled })
        let host = NSHostingView(rootView: ScrollView {
            view.selectableMessage(message.id, in: selection)
                .messageSelectionContent(selection)
        })
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 360, height: 240), styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        selection.hoverTranscript(true)

        func runs(in root: NSView) -> [TranscriptTextView] {
            ((root as? TranscriptTextView).map { [$0] } ?? []) + root.subviews.flatMap(runs)
        }
        let contentView = try #require(window.contentView)
        let textView = try #require(runs(in: contentView).first { $0.string.contains("Missing") })

        textView.clicked(onLink: try #require(URL(string: "missing.md")), at: 0)
        #expect(refusedInLibrary.count == 1)
        #expect(refusedInLibrary.first?.0 == "missing.md")
        #expect(externallyOpened.isEmpty)

        let external = try #require(URL(string: "https://example.com/docs"))
        textView.clicked(onLink: external, at: 0)
        #expect(externallyOpened == [external])
    }
}

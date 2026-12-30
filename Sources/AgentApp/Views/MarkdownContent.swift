import AppKit
import SwarmHubCore
import SwarmHubUI
import SwiftUI

/// Assistant Markdown with inline cards: choices, drafts, link pills and images (see `ChatCardParser`); swarmhub blocks read
/// as one folded line each (P51).
struct MarkdownContent: View {
    @Environment(\.appStoreRef) private var storeRef
    @ObservedObject var message: ChatMessage
    /// Where the cards answer; nil (renders) shows them without actions.
    var actionTarget: ConversationActionTarget? = nil
    var helperMedia: HelperReplyMedia?
    /// One text segment of an ordered reply (nil = the whole text), and for each of its blocks the place that block
    /// has in the whole reply (`ReplyLayout.blockIndexes`), which is what a card's answer is stored and checked by.
    var text: String? = nil; var indexes: [Int]? = nil
    var renderedBlocks: [TranscriptText.Block]? = nil
    /// The swarmhub lines of `text`, when the reply's render already read them (`RenderedReply.summaries`).
    var summaryLines: [SwarmhubSummary.Line]? = nil
    var attachmentsShownInMessage = false
    /// Optional base directories (workspace / project / library) for resolving relative markdown links.
    var baseDirectories: [URL] = []
    /// Optional handler for library-relative links (e.g. `SKILL.md` linking to `references/guide.md`).
    var onLibraryLink: ((URL) -> Bool)? = nil
    var body: some View {
        let shownContent = message.content
        let source = text ?? shownContent
        let blocks = renderedBlocks ?? (text == nil && message.replyLayout.segments == nil
            ? message.replyLayout.text.parts[0] : TranscriptText(reply: source, segments: nil).parts[0])
        VStack(alignment: .leading, spacing: 10) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { offset, rendered in
                let block = rendered.card
                let index = indexes.map { $0.indices.contains(offset) ? $0[offset] : -1 } ?? offset
                switch block {
                case .markdown(let text):
                    ProseBlock(text: text, rendered: rendered.prose, parsedLinks: rendered.links, replyID: message.id, helperMedia: helperMedia, published: helperMedia?.published ?? message.publishedResults,
                               localMedia: helperMedia.map { $0.server.kind == .local } ?? storeRef?.store.replyMediaIsOnThisMac(message, target: actionTarget) ?? false,
                               linkedFiles: helperMedia == nil ? storeRef?.store.linkedFiles(message, target: actionTarget) : nil,
                               baseDirectories: !baseDirectories.isEmpty ? baseDirectories : (helperMedia == nil ? storeRef?.store.replyLinkBaseDirectories(message, target: actionTarget) ?? [] : []),
                               onLibraryLink: onLibraryLink,
                               attachmentsShownInMessage: attachmentsShownInMessage, replyMedia: { message.replyAttachmentLinks })
                case .code(_, let body):
                    if let run = rendered.run { CodeBlock(code: body, run: run) }
                case .choices(let prompt, let options, _, let recommended):
                    MarkdownChoicesCard(message: message, actionTarget: actionTarget, index: index, block: block,
                                        prompt: prompt, promptRun: rendered.run, options: options,
                                        recommended: recommended, shownContent: shownContent)
                case .multiChoices(let prompt, let options):
                    MarkdownMultiChoicesCard(message: message, actionTarget: actionTarget, index: index, block: block,
                                             prompt: prompt, promptRun: rendered.run, options: options,
                                             shownContent: shownContent)
                        .id(options)
                case .pageDraft(let draft):
                    MarkdownPageDraftCard(message: message, actionTarget: actionTarget, index: index, block: block,
                                          draft: draft, title: rendered.run, prose: rendered.prose,
                                          shownContent: shownContent)
                case .draft(let draft):
                    DraftCardView(message: message, target: actionTarget, index: index, draft: draft, shownContent: shownContent).id(draft)
                case .image(let alt, let url):
                    if let video = URL(string: url), ["http", "https"].contains(video.scheme?.lowercased() ?? ""), ChatMediaKind(filename: video.lastPathComponent) == .video {
                        ChatLinkedVideo(url: video, title: alt)
                    } else { InlineImage(alt: alt, url: url) }
                }
            }
            // What the reply asked the app for, each as one plain line; the block itself is never drawn.
            ForEach(Array((summaryLines ?? SwarmhubSummary.lines(in: source)).enumerated()), id: \.offset) { _, line in FoldedBlockLine(line: line) }
        }
    }
}

private struct MarkdownChoicesCard: View {
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget?
    let index: Int
    let block: ChatBlock
    let prompt: String
    let promptRun: TranscriptText.Run?
    let options: [String]
    let recommended: String?
    let shownContent: String

    var body: some View {
        StoreAware { relay in
            MarkdownChoicesCardBody(store: relay.store, message: message, actionTarget: actionTarget, index: index, block: block,
                                    prompt: prompt, promptRun: promptRun, options: options, recommended: recommended, shownContent: shownContent)
        }
    }
}

private struct MarkdownChoicesCardBody: View {
    let store: AppStore
    @ObservedObject private var updates = SoftwareUpdateModel.shared
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget?
    let index: Int
    let block: ChatBlock
    let prompt: String
    let promptRun: TranscriptText.Run?
    let options: [String]
    let recommended: String?
    let shownContent: String

    var body: some View {
        let key = "picked.\(index)"
        let state = actionTarget.map { store.choiceState(message, target: $0, key: key, binary: ChoiceReply.isYesNo(options)) }
        let picked = state?.picked ?? message.metadata[key]
        let closed = index >= 0 ? state?.closed : nil
        let canAskAgain = picked == nil && closed?.asksAgain == true
        ChoicesCard(prompt: prompt, promptRun: promptRun, options: options.map { ChatChoiceOption(label: $0, reply: $0) }, picked: picked,
                    enabled: index >= 0 && state?.enabled == true, recommended: ChoiceFallback.marked(recommended, serverLevel: store.serverLevel(actionTarget, updates: updates)),
                    closed: closed, askAgain: canAskAgain ? actionTarget.flatMap { target -> (() -> Void)? in store.askedChoiceAgain(message, target: target, key: key) ? nil : { store.askChoiceAgain(target: target, source: message, key: key, question: ChoiceLifecycle.questions(in: message.content)[key] ?? prompt) } } : nil) { answer in
            guard let actionTarget else { return }
            store.performCardAction(target: actionTarget, sourceID: message.id, index: index,
                                    expected: block, choice: answer, shownContent: shownContent)
        }
    }
}

private struct MarkdownMultiChoicesCard: View {
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget?
    let index: Int
    let block: ChatBlock
    let prompt: String
    let promptRun: TranscriptText.Run?
    let options: [String]
    let shownContent: String

    var body: some View {
        StoreAware { relay in
            MarkdownMultiChoicesCardBody(store: relay.store, message: message, actionTarget: actionTarget, index: index,
                                         block: block, prompt: prompt, promptRun: promptRun, options: options, shownContent: shownContent)
        }
    }
}

private struct MarkdownMultiChoicesCardBody: View {
    let store: AppStore
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget?
    let index: Int
    let block: ChatBlock
    let prompt: String
    let promptRun: TranscriptText.Run?
    let options: [String]
    let shownContent: String

    var body: some View {
        let key = "picked.\(index)"
        let state = index >= 0 ? actionTarget.map { store.choiceState(message, target: $0, key: key, binary: false) } : nil
        MultipleChoiceCard(prompt: prompt, promptRun: promptRun, options: options, picked: message.metadata[key],
                           enabled: state?.enabled == true,
                           closed: state?.closed) { answer in
            guard let actionTarget else { return }
            store.performCardAction(target: actionTarget, sourceID: message.id, index: index, expected: block, choice: answer, shownContent: shownContent)
        }
    }
}

private struct MarkdownPageDraftCard: View {
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget?
    let index: Int
    let block: ChatBlock
    let draft: PageDraft
    let title: TranscriptText.Run?
    let prose: [TranscriptText.Prose]
    let shownContent: String

    var body: some View {
        StoreAware { relay in
            MarkdownPageDraftCardBody(store: relay.store, message: message, actionTarget: actionTarget, index: index,
                                      block: block, draft: draft, title: title, prose: prose, shownContent: shownContent)
        }
    }
}

private struct MarkdownPageDraftCardBody: View {
    let store: AppStore
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget?
    let index: Int
    let block: ChatBlock
    let draft: PageDraft
    let title: TranscriptText.Run?
    let prose: [TranscriptText.Prose]
    let shownContent: String

    var body: some View {
        let key = "pageReview.\(index)"
        let status = actionTarget.map { store.choiceStatus(message, target: $0, key: key, binary: false) }
        PageDraftCard(draft: draft, title: title, prose: prose, canShorten: message.metadata[SampleWalkthrough.draftMarker] != "short", picked: status?.picked ?? message.metadata[key],
                      enabled: index >= 0 && !message.isStreaming && status?.enabled == true) { decision in
            guard let actionTarget else { return }
            store.performCardAction(target: actionTarget, sourceID: message.id, index: index,
                                    expected: block, pageDecision: decision, shownContent: shownContent)
        }
    }
}

struct ProseBlock: View {
    let text: String
    var rendered: [TranscriptText.Prose]? = nil
    var parsedLinks: TranscriptText.Links?
    var replyID: UUID?
    var helperMedia: HelperReplyMedia?
    var published: HerdrReplyResults?
    var localMedia = false
    /// Where a remote bot's server sends files this reply only linked to (from that bot's own folder).
    var linkedFiles: LinkedBotFiles? = nil
    /// Base directories (bot workspace, project, library) used to resolve relative markdown file/media links.
    var baseDirectories: [URL] = []
    /// Optional handler for library-relative markdown links (returns true when handled).
    var onLibraryLink: ((URL) -> Bool)? = nil
    var attachmentsShownInMessage = false
    var replyMedia: (() -> [ReplyMediaLink])? = nil
    @Environment(\.appStoreRef) private var storeRef
    @State private var selectedMedia: ReplyMediaLink?
    /// A linked path on a remote bot's machine this Mac cannot open: the name, and the server's reason when it refused.
    @State private var serverOnlyFile: (name: String, reason: String?)?
    /// A linked file the bot's server sent, shown in the publication sheet.
    @State private var linkedFile: LinkedFilePreview?
    /// The linked file being fetched, shown under the reply until it opens or fails; a click on another link replaces it.
    @State private var openingLinked: LinkedBotFile?
    @State private var openingTask: Task<Void, Never>?
    private func publishedFile(_ link: ReplyMediaLink) -> HerdrPublishedResult? { published?.publication(forLink: link.url) }
    private var blocks: [TranscriptText.Prose] {
        if let rendered { return rendered }
        var projection = TranscriptText()
        return projection.prose(text)
    }
    var body: some View {
        let prose = blocks
        let links = parsedLinks ?? TranscriptText.Links(text, prose: prose)
        let media: [ReplyMediaLink] = {
            guard replyID != nil else { return [] }
            guard !baseDirectories.isEmpty else { return links.media }
            var seen = Set<URL>()
            return (links.media + ReplyMediaLink.links(in: prose, relativeTo: baseDirectories, checkExistence: localMedia))
                .filter { seen.insert($0.url).inserted }
        }()
        let mediaID = media.isEmpty ? nil : (helperMedia?.replyID ?? replyID)
        VStack(alignment: .leading, spacing: 9) {
            MarkdownBlockContent(blocks: prose)
                .previewReplyLinks { url in
                    if let onLibraryLink, onLibraryLink(url) { return true }
                    guard let replyID else {
                        if ReplyMediaLink.isFragmentOnly(url) { return true }
                        guard !ExternalLink.canOpenURL(url) else { return false }
                        let raw = url.path(percentEncoded: false)
                        let name = (raw as NSString).lastPathComponent
                        let display = name.isEmpty || name == "/" ? url.absoluteString : name
                        if ReplyMediaLink.isEscapingRelativePath(url) {
                            serverOnlyFile = (display, "This link points outside the workspace folder, so SwarmHub will not open it.")
                        } else {
                            serverOnlyFile = (display, "SwarmHub cannot open this relative file link here.")
                        }
                        return true
                    }
                    // A path the reply published opens that publication, whatever its type, not a path on this Mac.
                    switch ReplyLinkAction.resolve(url, published: published, media: media.map(\.url), localMedia: localMedia,
                                                   linkedFiles: linkedFiles, baseDirectories: baseDirectories, checkExistence: localMedia) {
                    case .publication(let local):
                        let link = media.first { $0.url == local } ?? ReplyMediaLink(url: local, title: local.lastPathComponent)
                        return openAttachmentOrConsume(link, originalURL: url, replyID: replyID)
                    case .media(let file):
                        if localMedia {
                            let link = media.first(where: { $0.url == file }) ?? ReplyMediaLink(url: file, title: file.lastPathComponent)
                            return openAttachmentOrConsume(link, originalURL: url, replyID: replyID)
                        } else if let linked = linkedFiles?.file(forLink: url) ?? linkedFiles?.file(forLink: file) {
                            openLinked(linked)
                        } else {
                            serverOnlyFile = (file.lastPathComponent, nil)
                        }
                    case .localFile(let file):
                        return openAttachmentOrConsume(ReplyMediaLink(url: file, title: file.lastPathComponent), originalURL: url, replyID: replyID)
                    case .linked(let file):
                        openLinked(file)
                    case .serverOnly(let name):
                        serverOnlyFile = (name, nil)
                    case .refused(let name, let reason):
                        serverOnlyFile = (name, reason)
                    case .ignored:
                        return true
                    case .none:
                        if localMedia, let file = ReplyMediaLink.localFileURL(url) {
                            return openAttachmentOrConsume(ReplyMediaLink(url: file, title: file.lastPathComponent), originalURL: url, replyID: replyID)
                        }
                        if !ExternalLink.canOpenURL(url) {
                            let raw = url.path(percentEncoded: false)
                            let name = (raw as NSString).lastPathComponent
                            let display = name.isEmpty || name == "/" ? url.absoluteString : name
                            serverOnlyFile = (display, "SwarmHub cannot open this link.")
                            return true
                        }
                        return false
                    }
                    return true
                }
            if let replyID = mediaID, !attachmentsShownInMessage || !localMedia {
                let previews = media.filter { publishedFile($0) == nil }
                if !previews.isEmpty {
                    if localMedia {
                        StoreAware { relay in
                            ChatReplyAttachmentCards(store: relay.store, attachments: previews.map {
                                ReplyAttachment($0.url, messageID: replyID, extraRoots: baseDirectories)
                            })
                        }
                    } else {
                        ForEach(previews) { link in
                            if LinkedVideo.supports(link.url.lastPathComponent),
                               let linked = linkedFiles?.file(forLink: link.url) {
                                Button { openLinked(linked) } label: { Label(link.title, systemImage: "play.rectangle") }
                                    .buttonStyle(.link)
                            } else {
                                Label(link.title + " · Ask the bot to publish this file from its workspace.", systemImage: "paperclip")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }
            if let openingLinked {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text(openingLinked.openingLabel).font(.caption).foregroundStyle(.secondary)
                }
                .accessibilityElement(children: .combine)
            }
            let urls = links.bare
            if !urls.isEmpty { LinkPillRow(urls: urls) }
            ForEach(links.all, id: \.self) { link in
                if let url = URL(string: link), ["https", "http"].contains(url.scheme?.lowercased() ?? "") {
                    switch ChatMediaKind(filename: url.lastPathComponent) {
                    case .image: InlineImage(alt: url.lastPathComponent, url: link)
                    case .video: ChatLinkedVideo(url: url, title: url.lastPathComponent)
                    case nil: EmptyView()
                    }
                }
            }
        }
        .alert(serverOnlyFile?.reason == nil ? "\(serverOnlyFile?.name ?? "This file") is on the bot’s machine" : "SwarmHub could not open \(serverOnlyFile?.name ?? "this file")",
               isPresented: Binding { serverOnlyFile != nil } set: { if !$0 { serverOnlyFile = nil } }) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(serverOnlyFile?.reason ?? "This reply did not publish it to SwarmHub, so this Mac cannot open it. Ask the bot to publish the file.")
        }
        .sheet(item: $linkedFile) { shown in
            HerdrResultSheet(linked: shown.file, preview: shown.local, video: shown.video)
        }
        .sheet(item: $selectedMedia) { link in
            if let replyID, let file = attachment(for: link, replyID: replyID) {
                switch file.kind {
                case .image:
                    let images = album(replyID: replyID, localLinks: replyMedia?() ?? media)
                    StoreAware { relay in
                        if let index = images.firstIndex(where: { $0.id == file.id }) {
                            ChatAttachmentLightbox(store: relay.store, images: images, index: index)
                        } else {
                            ChatAttachmentLightbox(store: relay.store, images: [file], index: 0)
                        }
                    }
                case .video:
                    ImagePreviewSheet(title: file.filename) {
                        StoreAware { relay in ChatVideoAttachmentCard(store: relay.store, attachment: file) }
                    }
                case nil:
                    if case .published(let server, _) = file.id, let item = file.publication {
                        HerdrResultSheet(messageID: file.messageID, serverID: server, item: item, preview: nil)
                    } else {
                        UnavailableReplyAttachmentSheet()
                    }
                }
            } else {
                UnavailableReplyAttachmentSheet()
            }
        }
    }

    private func openAttachmentOrConsume(_ link: ReplyMediaLink, originalURL url: URL, replyID: UUID) -> Bool {
        if openAttachment(link, replyID: replyID) { return true }
        guard !ExternalLink.canOpenURL(url) else { return false }
        let name = link.url.lastPathComponent
        let display = name.isEmpty || name == "/" ? url.absoluteString : name
        serverOnlyFile = (display, "SwarmHub could not open this file link.")
        return true
    }

    private func openAttachment(_ link: ReplyMediaLink, replyID: UUID) -> Bool {
        guard let file = attachment(for: link, replyID: replyID) else { return false }
        if file.kind != nil || file.publication != nil {
            selectedMedia = link
        } else if case .local = file.id {
            guard let store = storeRef?.store else { return false }
            Task {
                do { try await file.revealInFinder(in: store) }
                catch { serverOnlyFile = (file.filename, error.localizedDescription) }
            }
        } else {
            return false
        }
        return true
    }

    private func attachment(for link: ReplyMediaLink, replyID: UUID) -> ReplyAttachment? {
        if let published, let item = publishedFile(link) {
            return ReplyAttachment(item, messageID: helperMedia?.publicationID ?? replyID, serverID: published.serverID)
        }
        guard localMedia else { return nil }
        return ReplyAttachment(link.url, messageID: helperMedia?.replyID ?? replyID, extraRoots: baseDirectories)
    }

    private func album(replyID: UUID, localLinks: [ReplyMediaLink]) -> [ReplyAttachment] {
        let publications = published.map { results in
            results.items.filter { $0.kind == .file }.map {
                ReplyAttachment($0, messageID: helperMedia?.publicationID ?? replyID, serverID: results.serverID)
            }
        } ?? []
        let local = localLinks.filter { publishedFile($0) == nil }.compactMap { attachment(for: $0, replyID: replyID) }
        return ChatAttachmentGroups(publications + local).images
    }
}

extension ChatMessage {
    var replyAttachmentLinks: [ReplyMediaLink] {
        var seen = Set<URL>()
        return replyLayout.text.parts.flatMap { part in
            part.flatMap { $0.links?.media ?? [] }
        }.filter { seen.insert($0.id).inserted }
    }
}

/// A linked file fetched from the bot's server, ready for the publication sheet.
private struct LinkedFilePreview: Identifiable {
    let file: LinkedBotFile
    var local: PublishedLocalFile?
    var video: LinkedVideo?
    var id: String { file.id }
}

extension ProseBlock {
    /// Fetches first, so a refusal shows as the alert with the server's reason instead of an empty sheet.
    fileprivate func openLinked(_ file: LinkedBotFile) {
        // The same file again: it is already on its way, and the line under the reply says so.
        guard openingLinked != file else { return }
        openingTask?.cancel()
        openingLinked = file
        openingTask = Task { @MainActor in
            do {
                guard let store = storeRef?.store else { return }
                if LinkedVideo.supports(file.name) {
                    let video = try await store.linkedVideo(file)
                    try Task.checkCancellation()
                    linkedFile = LinkedFilePreview(file: file, video: video)
                } else {
                    let data = try await store.linkedBotFile(file)
                    try Task.checkCancellation()
                    linkedFile = LinkedFilePreview(file: file, local: try PublishedLocalFile(data: data, title: file.name))
                }
            } catch {
                if Task.isCancelled { return }
                serverOnlyFile = (file.name, error.localizedDescription)
            }
            if openingLinked == file { openingLinked = nil; openingTask = nil }
        }
    }
}

/// User Markdown shares the same text coordinates, without activating assistant cards.
struct UserMessageText: View {
    @Environment(\.transcriptRow) private var row
    @Environment(\.transcriptSelection) private var selection
    let projection: TranscriptText
    var body: some View {
        let _ = selection?.rendered(row, text: projection.string)
        let blocks = projection.parts[0]
        VStack(alignment: .leading, spacing: 9) {
            ForEach(blocks.indices, id: \.self) { index in
                let block = blocks[index]
                if let run = block.run {
                    TranscriptRunView(run: run, style: .code).font(.system(.callout, design: .monospaced))
                } else {
                    MarkdownBlockContent(blocks: block.prose)
                }
            }
        }
    }
}

private struct MarkdownBlockContent: View {
    let blocks: [TranscriptText.Prose]

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            ForEach(blocks.indices, id: \.self) { index in
                blockView(blocks[index])
            }
        }
    }

    @ViewBuilder private func blockView(_ block: TranscriptText.Prose) -> some View {
        switch block {
        case .paragraph(let text):
            markdownText(text).font(.body)
        case .heading(let level, let text):
            markdownText(text, style: .heading(level)).font(headingFont(level)).accessibilityAddTraits(.isHeader)
        case .quote(let children):
            if !children.isEmpty {
                MarkdownBlockContent(blocks: children)
                    .padding(.vertical, 7)
                    .padding(.horizontal, 12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 5))
                    .overlay(alignment: .leading) {
                        RoundedRectangle(cornerRadius: 1.5).fill(.tint).opacity(0.7).frame(width: 3)
                    }
                    .padding(.leading, 4)
            }
        case .rule:
            Divider().padding(.vertical, 3)
        case .list(let items):
            list(items)
        case .table(let rows):
            table(rows)
        }
    }

    private func headingFont(_ level: Int) -> Font {
        switch level {
        case 1: .title2.weight(.semibold)
        case 2: .title3.weight(.semibold)
        case 3: .headline
        default: .subheadline.weight(.semibold)
        }
    }

    private func list(_ items: [(depth: Int, marker: TranscriptText.Run, text: TranscriptText.Run)]) -> some View {
        let widths = Dictionary(grouping: items, by: \.depth).mapValues { items in
            items.map { String($0.marker.value.characters) }.max { $0.count < $1.count } ?? ""
        }
        return VStack(alignment: .leading, spacing: 5) {
            ForEach(items.indices, id: \.self) { index in
                let item = items[index]
                HStack(alignment: .top, spacing: 8) {
                    ZStack(alignment: .trailing) {
                        Text(widths[item.depth] ?? "").hidden().accessibilityHidden(true)
                        TranscriptRunView(run: item.marker, style: .marker)
                            .accessibilityHidden(item.marker.value.characters.first?.isNumber != true)
                    }.font(.body.monospacedDigit()).foregroundStyle(.tint).fixedSize()
                    markdownText(item.text).font(.body)
                }
                .padding(.leading, CGFloat(min(item.depth, 6)) * 16)
            }
        }
    }

    private func table(_ rows: [[TranscriptText.Run]]) -> some View {
        let border = RoundedRectangle(cornerRadius: 5)
        return ScrollView(.horizontal) {
            Grid(alignment: .topLeading, horizontalSpacing: 0, verticalSpacing: 0) {
                ForEach(rows.indices, id: \.self) { index in
                    tableRow(rows[index], isHeader: index == 0, hasNextRow: index < rows.count - 1)
                }
            }
            .fixedSize()
            .clipShape(border)
            .overlay { border.strokeBorder(AppColor.separator, lineWidth: 1).allowsHitTesting(false) }
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private func tableRow(_ cells: [TranscriptText.Run], isHeader: Bool, hasNextRow: Bool) -> some View {
        GridRow {
            ForEach(cells.indices, id: \.self) { index in
                MarkdownTableCellLayout {
                    markdownText(cells[index], style: isHeader ? .bold : .body).font(isHeader ? .body.bold() : .body)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(isHeader ? AppColor.raised : Color.clear)
                .overlay(alignment: .trailing) {
                    if index < cells.count - 1 { AppColor.separator.frame(width: 1).allowsHitTesting(false) }
                }
                .overlay(alignment: .bottom) {
                    if hasNextRow { AppColor.separator.frame(height: 1).allowsHitTesting(false) }
                }
                .accessibilityAddTraits(isHeader ? .isHeader : [])
            }
        }
    }

    private func markdownText(_ run: TranscriptText.Run, style: TranscriptFont = .body) -> some View {
        TranscriptRunView(run: run, style: style)
            .lineSpacing(4)
            .fixedSize(horizontal: false, vertical: true)
    }
}

/// Give wrapped text its final width during the grid's ideal-size pass so it reports the full row height.
private struct MarkdownTableCellLayout: Layout {
    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maximumWidth: CGFloat = 240
        let width = min(proposal.width ?? maximumWidth, maximumWidth)
        return subviews.first?.sizeThatFits(ProposedViewSize(width: width, height: nil)) ?? .zero
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews.first?.place(at: bounds.origin, anchor: .topLeading, proposal: ProposedViewSize(bounds.size))
    }
}

struct CodeBlock: View {
    let code: String
    let run: TranscriptText.Run
    @Environment(\.accessibilityVoiceOverEnabled) private var voiceOver
    @Environment(\.showTranscriptActions) private var showActions
    @State private var hovering = false
    @FocusState private var focused: Bool
    private var feedback = CopyFeedback()

    init(code: String, run: TranscriptText.Run) {
        self.code = code
        self.run = run
    }

    var body: some View {
        let revealed = hovering || focused || voiceOver || showActions
        VStack(alignment: .trailing, spacing: 0) {
            CopyButton(text: code, subject: "code", iconOnly: false)
                .buttonStyle(.plain).font(.callout.weight(.medium)).foregroundStyle(AppColor.mark)
                .frame(height: 24).padding(.horizontal, 12)
                .focused($focused)
                .opacity(revealed ? 1 : 0)
                .allowsHitTesting(revealed)
            ScrollView(.horizontal) {
                TranscriptRunView(run: run, style: .code)
                    .padding(.horizontal, 12).padding(.bottom, 12)
            }
        }
        .background(AppColor.adaptive(light: 0xF3F5F8, dark: 0x1C1E23), in: RoundedRectangle(cornerRadius: 10))
        .onHover { hovering = $0 }
        .contextMenu { Button("Copy code", action: copy) }
        .accessibilityAction(named: Text("Copy code"), copy)
    }

    private func copy() { feedback.copy(code, announcement: "Copied code") }
}

struct LinkPillRow: View {
    let urls: [String]
    var body: some View {
        HStack(spacing: 6) {
            ForEach(urls, id: \.self) { url in
                Button { if let target = URL(string: url) { ExternalLink.open(target) } } label: { Label(ChatCardParser.pillLabel(url), systemImage: "link").font(.caption).lineLimit(1) }
                    .buttonStyle(.bordered).help(url)
            }
        }
    }
}

struct MultipleChoiceCard: View {
    @Environment(\.chatChoiceKeys) private var keys
    @State private var selection = ChatMultipleChoiceSelection()
    let prompt: String
    var promptRun: TranscriptText.Run? = nil
    let options: [String]
    let picked: String?
    let enabled: Bool
    var closed: ChoiceClosure? = nil
    let answer: (ChatChoiceAnswer) -> Void
    @State private var other = ""

    private var keyboardEnabled: Bool { keys != nil && enabled && picked == nil }
    private var canSend: Bool { !selection.selected.isEmpty || !other.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            if let promptRun {
                TranscriptRunView(run: promptRun, style: .bold).font(.callout.weight(.semibold))
            } else if !prompt.isEmpty { Text(prompt).font(.callout.weight(.semibold)) }
            if let picked {
                Label(picked, systemImage: "checkmark")
            } else {
                ForEach(Array(options.enumerated()), id: \.offset) { index, option in
                    HStack {
                        if keyboardEnabled && (index < 9 || selection.cursor.index == index) {
                            ChatChoiceKeycap(index: index, highlighted: selection.cursor.index == index, navigationLabel: "␣")
                        }
                        Toggle(option, isOn: Binding(get: { selection.selected.contains(option) }, set: { _ in
                            selection.toggle(option)
                        })).toggleStyle(.checkbox)
                    }
                }
                TextField("Add your own answer (optional)", text: $other)
                Button("Send") { send(selection.selected) }
                    .buttonStyle(.appleProminent)
                    .controlSize(.small)
                    .disabled(!canSend)
                if let closed { ClosedChoiceReason(closure: closed) }
            }
        }.disabled(!enabled && picked == nil).opacity(closed != nil && picked == nil ? 0.55 : 1).appleCard(padding: 12)
            .chatChoiceKeys(keys, count: keyboardEnabled ? options.count : 0) { key in
                selection.handle(key, options: options, other: other, submit: send)
            }
            .onChange(of: options) { selection.cursor.index = nil }
    }

    private func send(_ selected: Set<String>) { answer(.multiple(selected, other: other)) }
}

struct ChoicesCard: View {
    @Environment(\.chatChoiceKeys) private var keys
    @State private var cursor = ChatChoiceCursor()
    let prompt: String
    var promptRun: TranscriptText.Run? = nil
    let options: [ChatChoiceOption]
    let picked: String?
    let enabled: Bool
    /// The option the bot recommends (`recommended:` in the fence): marked on its button.
    var recommended: String? = nil
    /// Why the card no longer waits for the person (`ChoiceLifecycle`): shown greyed out, its buttons inert, with the
    /// reason in small text; an out-of-date one offers to ask its question again.
    var closed: ChoiceClosure? = nil
    var askAgain: (() -> Void)? = nil
    let answer: (ChatChoiceAnswer) -> Void
    @State private var writingOther = false
    @State private var other = ""
    @FocusState private var otherFocused: Bool

    /// Greyed out: closed for a reason other than the person's own click here.
    private var keyboardEnabled: Bool { keys != nil && enabled && picked == nil }
    private var hasExtraOther: Bool { enabled && !options.contains(where: isOther) }
    private var choiceCount: Int { options.count + (hasExtraOther ? 1 : 0) }

    private var greyed: Bool { closed != nil && picked == nil }

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            VStack(alignment: .leading, spacing: 9) { card }.opacity(greyed ? 0.55 : 1)
            if greyed, let closed {
                HStack(spacing: 8) {
                    ClosedChoiceReason(closure: closed)
                    if closed.asksAgain, let askAgain {
                        Button("Ask again", action: askAgain).buttonStyle(.link).font(.caption)
                            .accessibilityHint("Asks the bot whether this question is still relevant")
                    }
                }
            }
        }.padding(12).frame(maxWidth: 500, alignment: .leading).background(AppColor.card, in: RoundedRectangle(cornerRadius: 11)).overlay(RoundedRectangle(cornerRadius: 11).stroke(AppColor.separator, lineWidth: 0.5))
            .chatChoiceKeys(keys, count: keyboardEnabled ? choiceCount : 0, handle: handleKey)
    }

    @ViewBuilder private var card: some View {
            if let promptRun {
                TranscriptRunView(run: promptRun, style: .bold).font(.callout.weight(.semibold))
            } else if !prompt.isEmpty { Text(prompt).font(.callout.weight(.semibold)) }
            ForEach(Array(options.enumerated()), id: \.offset) { index, option in
                optionButton(option.label, index: index, selected: picked == option.reply, recommended: option.reply == recommended) {
                    choose(index)
                }
            }
            if let picked, !options.contains(where: { $0.reply == picked }) {
                Label(picked, systemImage: "checkmark")
            }
            if hasExtraOther { optionButton("Other", index: options.count, action: openOther) }
            if enabled && writingOther {
                HStack {
                    TextField("Write your reply", text: $other)
                        .focused($otherFocused).onSubmit(sendOther)
                    Button("Send", action: sendOther)
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(other.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
    }

    private func optionButton(_ title: String, index: Int, selected: Bool = false, recommended: Bool = false, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack {
                if keyboardEnabled && (index < 9 || cursor.index == index) {
                    ChatChoiceKeycap(index: index, highlighted: cursor.index == index)
                }
                Text(title).multilineTextAlignment(.leading)
                Spacer()
                if recommended {
                    Label("Recommended", systemImage: "star.fill").font(.caption).foregroundStyle(.secondary).accessibilityHidden(true)
                }
                if selected { Image(systemName: "checkmark").font(.system(size: 12, weight: .bold)).accessibilityHidden(true) }
            }
        }.buttonStyle(ChoiceOptionStyle(picked: selected, answered: picked != nil))
            .accessibilityLabel(Self.accessibilityLabel(title, recommended: recommended ? title : nil))
            .accessibilityAddTraits(selected ? .isSelected : []).disabled(!enabled)
    }

    /// What VoiceOver reads for an option: the recommended one says so.
    static func accessibilityLabel(_ option: String, recommended: String?) -> String {
        option == recommended ? "\(option), recommended" : option
    }

    private func choose(_ index: Int) {
        cursor.index = nil
        if options.indices.contains(index), !isOther(options[index]) {
            answer(.option(options[index].reply))
        } else {
            openOther()
        }
    }

    private func handleKey(_ key: ChatChoiceKey) -> Bool {
        switch key {
        case .option(let index): choose(index)
        case .toggleHighlighted: return false
        case .move(let step): cursor.move(step, count: choiceCount)
        case .submit:
            guard let index = cursor.index else { return false }
            choose(index)
        case .clear: return cursor.clear()
        }
        return true
    }

    private func isOther(_ option: ChatChoiceOption) -> Bool { option.label.caseInsensitiveCompare("Other") == .orderedSame }
    private func openOther() { writingOther = true; otherFocused = true }
    private func sendOther() { answer(.other(other)) }
}

/// The small line under a closed choice card: why it no longer waits for the person.
struct ClosedChoiceReason: View {
    let closure: ChoiceClosure

    var body: some View {
        Group {
            if case .outOfDate = closure {
                // Only `.outOfDate` depends on current time; align all out-of-date cards to one shared minute boundary.
                TimelineView(.periodic(from: Date(timeIntervalSinceReferenceDate: 0), by: 60)) { context in
                    label(now: context.date)
                }
            } else {
                label(now: .now)
            }
        }.accessibilityIdentifier("choice.closed")
    }

    private func label(now: Date) -> some View {
        Label(closure.reason(now: now), systemImage: "clock.badge.xmark")
            .font(.caption).foregroundStyle(.secondary)
    }
}

/// Inline review and editing for a draft sent back to its author.
struct PageDraftCard: View {
    let draft: PageDraft
    let title: TranscriptText.Run?
    let prose: [TranscriptText.Prose]
    let canShorten: Bool
    let picked: String?
    let enabled: Bool
    let decide: (PageDraft.Decision) -> Void

    @AppStorage("accent") private var accent = AppTheme.defaultAccent

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    if let title {
                        TranscriptRunView(run: title, style: .heading(3)).font(.headline).accessibilityAddTraits(.isHeader)
                    }
                    Spacer(minLength: 4)
                    Text("Draft · Page").font(.caption.monospaced()).foregroundStyle(.secondary).fixedSize()
                }
                ProseBlock(text: draft.markdown, rendered: prose)
            }
            .padding(12).frame(maxWidth: .infinity, alignment: .leading)
            .background(AppColor.card, in: RoundedRectangle(cornerRadius: 8))
            .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(AppColor.separator) }

            Group {
                if let picked {
                    let approved = picked == PageDraft.Decision.approve.rawValue || picked == PageDraft.Decision.approve.reply
                    Label(approved ? "Draft approved" : "Shorter draft requested", systemImage: approved ? "checkmark.circle" : "arrow.uturn.backward")
                        .font(.callout)
                } else {
                    ViewThatFits(in: .horizontal) {
                        HStack { prompt; Spacer(minLength: 8); actions }
                        VStack(alignment: .leading, spacing: 8) { prompt; actions }
                    }
                }
            }
            .padding(12).frame(maxWidth: .infinity, alignment: .leading)
            .background(AppColor.raised)
            .overlay(alignment: .leading) { Rectangle().fill(AppTheme.accentColor(for: accent)).frame(width: 3) }
            .clipShape(RoundedRectangle(cornerRadius: 8))
            .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(AppColor.separator) }
        }.frame(maxWidth: 500, alignment: .leading)
    }

    private var prompt: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text("Approve this draft?").font(.callout.weight(.semibold))
            Text("Sends your wording decision to the author.").font(.caption).foregroundStyle(.secondary)
        }.fixedSize(horizontal: false, vertical: true)
    }

    private var actions: some View {
        HStack(spacing: 8) {
            if canShorten {
                Button("Make shorter") { decide(.shorten) }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .help("Ask the author to shorten “\(draft.title)”.")
            }
            Button("Approve") { decide(.approve) }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .help("Approve the wording of “\(draft.title)”.")
        }
        .fixedSize().disabled(!enabled)
    }
}

struct DraftCardSendControl: Equatable {
    let canEdit: Bool
    let canSend: Bool
    let buttonTitle: String

    let status: String?
    var closure: ChoiceClosure? = nil

    @MainActor static func resolve(store: AppStore, message: ChatMessage, target: ConversationActionTarget?, index: Int, email: Bool = false, inbound: Bool = false) -> Self {
        if inbound {
            return Self(canEdit: false, canSend: false, buttonTitle: "Send", status: nil)
        }
        let key = "draftSent.\(index)"
        let destination = target.flatMap(store.actionConversation)
        if let sent = message.metadata[key] {
            let queued = store.turns.nextMessages.contains {
                $0.conversation.id == target?.conversationID && $0.bubble.replyToID == message.id && $0.bubble.metadata[ChoiceReply.cardKey] == key
            }
            let title = queued ? "Queued" : "Sent"
            let detail = sent == "edited" ? "edited draft" : "“Send it”"
            let simulation = queued || sent == "edited" ? nil : message.metadata["draftSimulation.\(index)"]
            return Self(canEdit: false, canSend: false, buttonTitle: title, status: simulation ?? "\(title) \(detail)")
        }
        if let closure = ChoiceLifecycle.draftClosure(for: message, key: key) {
            let title = switch closure {
            case .withdrawn: "Cancelled"
            case .answered: "Sent"
            case .outOfDate: "Out of date"
            default: "Closed"
            }
            let status = closure == .answered ? "Sent" : closure.reason(now: store.now())
            return Self(canEdit: false, canSend: false, buttonTitle: title, status: status, closure: closure)
        }
        if email {
            return Self(canEdit: false, canSend: false, buttonTitle: "Send",
                        status: "Preview only — signed workspace approval required")
        }
        let enabled = destination.map { store.canSendDraft(message, at: index, bot: $0.0, in: $0.1) } ?? false
        return Self(canEdit: enabled, canSend: enabled, buttonTitle: "Send", status: nil)
    }
}

struct DraftCardView: View {
    let message: ChatMessage
    let target: ConversationActionTarget?
    let index: Int
    let draft: DraftCard
    let shownContent: String

    var body: some View {
        StoreAware { relay in
            let card = DraftCardViewBody(
                store: relay.store, message: message, target: target, index: index, draft: draft, shownContent: shownContent
            )
            if ChannelBrand.detect(channel: draft.channel, from: draft.from, isEmail: false) == .github,
               let github = try? relay.store.herdrClient().github {
                let bot = target.flatMap(relay.store.actionConversation)?.0
                GitHubChatDraftCard(
                    backend: github,
                    text: GitHubDraftCardText(botName: bot?.name, from: draft.from, to: draft.to, body: draft.body)
                ) { card }
            } else {
                card
            }
        }
    }
}

/// A draft for GitHub in a chat. The server's own draft replaces it, because only that one can be approved:
/// it says where the text goes and carries the digest. Until it is found, the bot's text stays visible.
private struct GitHubChatDraftCard<Fallback: View>: View {
    let text: GitHubDraftCardText
    let fallback: Fallback
    @State private var drafts: GitHubDraftStore
    @State private var matchedID: String?

    init(backend: any GitHubIntegrationsBackend, text: GitHubDraftCardText, @ViewBuilder fallback: () -> Fallback) {
        self.text = text
        self.fallback = fallback()
        _drafts = State(initialValue: GitHubDraftStore(backend: backend))
    }

    private var matched: GitHubDraft? { drafts.drafts.first { $0.id == matchedID } }
    private var isFinished: Bool { matched?.status.isFinal == true }

    var body: some View {
        Group {
            if let draft = matched {
                GitHubDraftCard(draft: draft, store: drafts)
            } else {
                fallback
            }
        }
        // Started again when the draft is finished, which ends the wait at once: nothing changes it after that.
        .task(id: isFinished) {
            while !isFinished, !Task.isCancelled {
                await drafts.load()
                // The text changes when the person edits it, so the first match is kept.
                if matchedID == nil { matchedID = text.match(in: drafts.drafts)?.id }
                if isFinished { return }
                try? await Task.sleep(for: .seconds(20))
            }
        }
    }
}

private struct DraftCardViewBody: View {
    let store: AppStore
    @Environment(\.colorScheme) private var colorScheme
    @ObservedObject var message: ChatMessage
    let target: ConversationActionTarget?
    let index: Int
    let draft: DraftCard
    let shownContent: String
    @State private var edits: DraftCard
    private var current: DraftCard {
        DraftCard.receipt(for: message, index: index, in: target.flatMap(store.actionConversation)?.1) ?? edits
    }
    @State private var isEditing = false

    init(store: AppStore, message: ChatMessage, target: ConversationActionTarget?, index: Int, draft: DraftCard, shownContent: String) {
        self.store = store
        self.message = message
        self.target = target
        self.index = index
        self.draft = draft
        self.shownContent = shownContent
        _edits = State(initialValue: draft)
    }

    private func channelTitle(_ current: DraftCard, brand: ChannelBrand) -> String {
        if let channel = current.channel?.trimmingCharacters(in: .whitespacesAndNewlines), !channel.isEmpty {
            if brand == .gmail && channel.caseInsensitiveCompare("Email") == .orderedSame {
                return "Gmail"
            }
            return channel
        }
        return brand.displayName
    }

    private func directionSubtitle(_ current: DraftCard, brand: ChannelBrand) -> String {
        if current.isInbound { return "Inbound message" }
        if current.isEmail { return "Email preview" }
        return brand.isKnownIntegration ? "Outbound \(brand.displayName) draft" : "Outbound draft"
    }

    private func channelDetail(_ current: DraftCard, brand: ChannelBrand) -> String? {
        guard let channel = current.channel, current.isEmail,
              channel.caseInsensitiveCompare("Email") != .orderedSame,
              channel.caseInsensitiveCompare(brand.displayName) != .orderedSame else { return nil }
        return channel
    }

    var body: some View {
        let current = self.current
        let brand = ChannelBrand.detect(channel: current.channel, from: current.from, isEmail: current.isEmail)
        let isInbound = draft.isInbound || current.isInbound
        let isEmailPreview = draft.isEmail || current.isEmail
        let sendControl = DraftCardSendControl.resolve(store: store, message: message, target: target, index: index,
                                                       email: isEmailPreview, inbound: isInbound)
        let channelDetail = channelDetail(current, brand: brand)
        let editing = isEditing && sendControl.canEdit
        let dimmedClosed = sendControl.closure != nil && sendControl.closure != .answered
        let showMetadata = editing || current.isEmail || current.from != nil || current.to != nil
            || current.subject != nil || channelDetail != nil || brand.isKnownIntegration

        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 10) {
                    ChannelBadge(brand: brand, size: 24)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(verbatim: channelTitle(current, brand: brand))
                            .font(.callout.weight(.semibold))
                            .foregroundStyle(brand.isKnownIntegration ? brand.accentColor : .primary)
                        Text(directionSubtitle(current, brand: brand))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    if sendControl.canEdit {
                        if current != draft {
                            Button("Reset") { edits = draft }.buttonStyle(.link)
                        }
                        Button(isEditing ? "Done editing" : "Edit") { isEditing.toggle() }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                    } else if sendControl.closure != nil {
                        Text(sendControl.buttonTitle)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 8)
                            .padding(.vertical, 3)
                            .background(AppColor.raised, in: Capsule())
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .background(brand.headerTint(for: colorScheme))

                if showMetadata {
                    Divider()
                    VStack(alignment: .leading, spacing: 6) {
                        if current.isEmail {
                            LabeledContent("From") { Text(current.from.map { "Requested: \($0)" } ?? "Awaiting verification") }
                        } else if editing {
                            LabeledContent("From") { TextField("Sender / account", text: field(\.from)).labelsHidden() }
                        } else if let from = current.from {
                            LabeledContent("From") { Text(from).fontWeight(.medium) }
                        } else if brand.isKnownIntegration {
                            LabeledContent("From") {
                                Text("\(channelTitle(current, brand: brand)) (default account)")
                                    .foregroundStyle(.secondary)
                            }
                        }
                        if let channelDetail { LabeledContent("Channel") { Text(channelDetail) } }
                        if editing {
                            LabeledContent("To") { TextField("To", text: field(\.to)).labelsHidden() }
                            if current.isEmail {
                                LabeledContent("Subject") { TextField("Subject", text: field(\.subject)).labelsHidden() }
                            }
                        } else {
                            if let to = current.to { LabeledContent("To") { Text(to).fontWeight(.medium) } }
                            if let subject = current.subject { LabeledContent("Subject") { Text(subject).fontWeight(.medium) } }
                        }
                    }.font(.caption).padding(12)
                }
                Divider()
                if editing {
                    TextEditor(text: $edits.body)
                        .accessibilityLabel("Body")
                        .font(.callout)
                        .scrollContentBackground(.hidden)
                        .padding(6)
                        .frame(height: 140)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 6))
                        .padding(12)
                } else {
                    Text(verbatim: current.body).font(.callout).lineSpacing(2).textSelection(.enabled).fixedSize(horizontal: false, vertical: true).padding(12)
                }
            }
            .opacity(dimmedClosed ? 0.65 : 1)
            Divider()
            HStack {
                if let status = sendControl.status {
                    if let closure = sendControl.closure {
                        Label(status, systemImage: closure == .answered ? "checkmark.circle" : "clock.badge.xmark")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else {
                        Text(status).font(.caption).foregroundStyle(.secondary)
                    }
                }
                Spacer()
                CopyButton(text: current.copyText, subject: "draft", iconOnly: false)
                if !isInbound && !isEmailPreview && sendControl.closure == nil {
                    if sendControl.canSend && brand.isKnownIntegration {
                        Button(sendControl.buttonTitle, action: send)
                            .buttonStyle(BrandedSendButtonStyle(background: brand.buttonBackground))
                            .disabled(!sendControl.canSend)
                    } else {
                        Button(sendControl.buttonTitle, action: send)
                            .buttonStyle(NeutralPrimaryButtonStyle())
                            .disabled(!sendControl.canSend)
                    }
                }
            }.padding(10)
        }
        .frame(maxWidth: 500, alignment: .leading)
        .background(AppColor.card)
        .overlay(alignment: .leading) {
            if brand.isKnownIntegration {
                Rectangle()
                    .fill(brand.accentColor)
                    .frame(width: 3.5)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 11, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .stroke(brand.borderColor(for: colorScheme), lineWidth: brand.isKnownIntegration ? 1 : 0.5)
        )
    }

    private func field(_ keyPath: WritableKeyPath<DraftCard, String?>) -> Binding<String> {
        Binding(
            get: { current[keyPath: keyPath] ?? "" },
            set: { edits[keyPath: keyPath] = $0.isEmpty && draft[keyPath: keyPath] == nil ? nil : $0 }
        )
    }

    private func send() {
        guard let target else { return }
        if store.performCardAction(target: target, sourceID: message.id, index: index, expected: .draft(draft),
                                   editedDraft: current == draft ? nil : current, shownContent: shownContent) {
            isEditing = false
        }
    }
}

private struct BrandedSendButtonStyle: ButtonStyle {
    let background: Color
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.callout.weight(.semibold))
            .foregroundStyle(.white)
            .padding(.horizontal, 12)
            .padding(.vertical, 5)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(background.opacity(configuration.isPressed ? 0.8 : (isEnabled ? 1 : 0.45)))
            )
    }
}

private struct InlineImage: View {
    let alt: String; let url: String; @State private var previewing = false
    var body: some View {
        Button { previewing = true } label: { RemoteOrDataImage(url: url, maxWidth: 360, maxHeight: 280) }.buttonStyle(.plain).help(alt.isEmpty ? "Image" : alt)
            .sheet(isPresented: $previewing) { ImagePreviewSheet(title: alt.isEmpty ? "Image" : alt) { RemoteOrDataImage(url: url, maxWidth: 1000, maxHeight: 760, fullResolution: true) } }
    }
}

/// http(s) images are cached on disk via the dedicated media URLSession and downsampled off the main thread;
/// `data:image/...` URLs are decoded locally.
struct RemoteOrDataImage: View {
    let url: String; let maxWidth: CGFloat; let maxHeight: CGFloat
    var fullResolution = false
    var body: some View {
        Group {
            if url.lowercased().hasPrefix("data:") {
                PreparedImage(source: .embedded(url), bounds: CGSize(width: maxWidth, height: maxHeight), fullResolution: fullResolution)
            } else {
                RemoteCachedImage(urlString: url, bounds: CGSize(width: maxWidth, height: maxHeight), fullResolution: fullResolution)
            }
        }.frame(maxWidth: maxWidth, maxHeight: maxHeight).clipShape(RoundedRectangle(cornerRadius: 10))
    }
}

private struct RemoteCachedImage: View {
    let urlString: String
    let bounds: CGSize
    let fullResolution: Bool
    @State private var cachedURL: URL?
    @State private var loadedURLString: String?
    @State private var failed = false

    var body: some View {
        ChatMediaSurface(bounds: bounds) {
            if let cachedURL, loadedURLString == urlString {
                PreparedImage(source: .file(cachedURL), bounds: bounds, fullResolution: fullResolution)
            } else if bounds.height < 80 {
                if failed { Image(systemName: "photo").foregroundStyle(.secondary) }
                else { ProgressView().controlSize(.small) }
            } else {
                ChatMediaStatus(kind: .image, error: failed ? "Image preview unavailable" : nil)
            }
        }
        .task(id: urlString) {
            guard loadedURLString != urlString else { return }
            failed = false
            guard let parsed = URL(string: urlString),
                  ["http", "https"].contains(parsed.scheme?.lowercased() ?? "") else {
                failed = true
                return
            }
            do {
                let local = try await PublishedMediaCache.shared.remoteImageURL(for: parsed)
                guard !Task.isCancelled else { return }
                cachedURL = local
                loadedURLString = urlString
            } catch {
                if !Task.isCancelled { failed = true }
            }
        }
    }
}

/// One option of a question a bot asks in its reply. The one that was picked is filled with the accent and ticked,
/// and stays at full strength when the card can no longer be answered; the others step back. (The picked one was
/// drawn a shade lighter than the rest and dimmed with them, so it could not be told which had been chosen.)
struct ChoiceOptionStyle: ButtonStyle {
    let picked: Bool
    /// One of the options was picked already.
    let answered: Bool
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        let shape = RoundedRectangle(cornerRadius: 9, style: .continuous)
        ChoiceOptionSurface(shape: shape, picked: picked, answered: answered, pressed: configuration.isPressed, enabled: isEnabled) {
            configuration.label
        }
    }
}

private struct ChoiceOptionSurface<Label: View>: View {
    let shape: RoundedRectangle
    let picked: Bool
    let answered: Bool
    let pressed: Bool
    let enabled: Bool
    @ViewBuilder let label: () -> Label
    @State private var hovered = false

    var body: some View {
        label()
            .foregroundStyle(picked ? AnyShapeStyle(AppColor.onAccent) : AnyShapeStyle(.primary))
            .padding(.horizontal, 12).padding(.vertical, 8).contentShape(Rectangle())
            .background(picked ? AnyShapeStyle(TintShapeStyle()) : AnyShapeStyle(AppColor.raised), in: shape)
            .overlay {
                if !picked {
                    shape.strokeBorder(hovered && enabled ? AppColor.outline : AppColor.outline.opacity(0.65), lineWidth: 1)
                }
            }
            .overlay {
                if pressed {
                    shape.fill(Color.primary.opacity(0.10))
                } else if hovered && enabled && !picked {
                    shape.fill(Color.primary.opacity(0.045))
                }
            }
            .opacity(picked ? 1 : answered ? 0.5 : enabled ? 1 : 0.7)
            .onHover { hovered = $0 }
    }
}

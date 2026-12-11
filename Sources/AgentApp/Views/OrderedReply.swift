import SwiftUI

struct RenderedReply {
    let inferredChoices: [ChatChoiceOption]?
    let segments: [ReplySegment]?
    let indexes: [[Int]]
    let text: TranscriptText
    /// For each part of `text`, the swarmhub lines of its text (`SwarmhubSummary`), read once per render.
    let summaries: [[SwarmhubSummary.Line]]

    /// `streaming`: the cache of a reply that is still streaming. Its render reuses what earlier renders already
    /// rendered and renders only the text that changed, so a long reply costs about its new text per render, and it
    /// infers no choices: a reply still being written is not yet asking anything. The render once streaming ends
    /// is a full one.
    init(content: String, activity: ToolActivity?, streaming cache: ReplyRenderCache? = nil) {
        inferredChoices = cache == nil ? ChatChoiceInference.options(in: content) : nil
        segments = ReplyLayout.segments(content: content, activity: activity)
        indexes = segments.map { ReplyLayout.blockIndexes($0, content: content) } ?? []
        text = TranscriptText(reply: content, segments: segments, includeLinks: true, cache: cache)
        summaries = (segments ?? [.text(content)]).map { segment in
            guard case .text(let source) = segment else { return [] }
            guard let cache else { return SwarmhubSummary.lines(in: source) }
            return SwarmhubSummary.lines(in: source, summary: cache.summary)
        }
        cache?.finishRender()
    }
}

extension ChatMessage {
    var userText: TranscriptText {
        if let cachedUserText { return cachedUserText }
        let text = TranscriptText(user: content)
        cachedUserText = text
        return text
    }

    /// Rendered once per change of the text, the steps or the streaming state. While the reply streams, each render
    /// builds on the last (`ReplyRenderCache`); once it ends, the cache goes and the reply is rendered in full.
    var replyLayout: RenderedReply {
        if let renderedReply { return renderedReply }
        if !isStreaming { renderCache = nil }
        else if renderCache == nil { renderCache = ReplyRenderCache() }
        let reply = RenderedReply(content: content, activity: activity, streaming: renderCache)
        renderedReply = reply
        return reply
    }
}

/// P43: an assistant reply drawn in the order it happened — text, the steps it ran, the text after them. A reply without
/// ordered steps (no steps, or saved before P43) is its text with one Steps row below, as before.
struct OrderedReply: View {
    @Environment(\.transcriptSelection) private var selection
    @ObservedObject var message: ChatMessage
    var actionTarget: ConversationActionTarget?
    var stepsExpanded = false
    /// P41: renders open the bot-msg replies too.

    var body: some View {
        let layout = message.replyLayout
        let segments = layout.segments, projection = layout.text
        let placeholder = message.liveQuickAckPlaceholder
        let _ = selection?.rendered(.message(message.id), text: projection.string)
        if let placeholder {
            Text(placeholder)
                .font(.body)
                .foregroundStyle(.secondary)
                .lineSpacing(3)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("reply.quickAckPlaceholder")
        }
        if let segments {
            let indexes = layout.indexes
            ForEach(Array(segments.enumerated()), id: \.offset) { position, segment in
                switch segment {
                case .text(let text): MarkdownContent(message: message, actionTarget: actionTarget, text: text, indexes: indexes[position], renderedBlocks: projection.parts[position], summaryLines: layout.summaries[position], attachmentsShownInMessage: true)
                case .steps(let range): ActivityRow(message: message, expanded: stepsExpanded, range: range, live: position == segments.count - 1)
                }
            }
            if let reviewer = message.commandReview { CommandReviewNote(reviewer: reviewer, sampleAssessment: true) }
            // Text arrived after the last steps: the live line moves below it.
            if case .text? = segments.last, message.isStreaming { ActivityRow(message: message, headerOnly: true) }
        } else {
            if placeholder == nil {
                MarkdownContent(message: message, actionTarget: actionTarget, renderedBlocks: projection.parts[0], summaryLines: layout.summaries[0], attachmentsShownInMessage: true)
            }
            if let reviewer = message.commandReview { CommandReviewNote(reviewer: reviewer, sampleAssessment: true) }
            // P29: one row while streaming and after, so an open row stays open when the turn ends.
            ActivityRow(message: message, expanded: stepsExpanded)
        }
        let shownContent = message.content
        if let actionTarget,
           let options = layout.inferredChoices {
            InferredChoicesCardRow(message: message, actionTarget: actionTarget, options: options, shownContent: shownContent)
        }
    }
}

private struct InferredChoicesCardRow: View {
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget
    let options: [ChatChoiceOption]
    let shownContent: String

    var body: some View {
        StoreAware { relay in
            InferredChoicesCardRowBody(store: relay.store, message: message, actionTarget: actionTarget, options: options, shownContent: shownContent)
        }
    }
}

private struct InferredChoicesCardRowBody: View {
    let store: AppStore
    @ObservedObject var message: ChatMessage
    let actionTarget: ConversationActionTarget
    let options: [ChatChoiceOption]
    let shownContent: String

    var body: some View {
        let status = store.choiceStatus(message, target: actionTarget, key: ChatChoiceInference.answerKey,
                                        binary: ChoiceReply.isYesNo(options.map(\.label)))
        if status.enabled || status.picked != nil {
            ChoicesCard(prompt: "", options: options, picked: status.picked, enabled: status.enabled) { answer in
                store.answerInferredChoice(target: actionTarget, source: message, shownContent: shownContent, answer: answer)
            }
        }
    }
}

import SwiftUI

struct RenderedReply {
    let inferredChoices: [ChatChoiceOption]?
    let segments: [ReplySegment]?
    let indexes: [[Int]]
    let text: TranscriptText

    init(_ message: ChatMessage) {
        inferredChoices = ChatChoiceInference.options(in: message.content)
        segments = ReplyLayout.segments(content: message.content, activity: message.activity)
        indexes = segments.map { ReplyLayout.blockIndexes($0, content: message.content) } ?? []
        text = TranscriptText(reply: message.content, segments: segments, includeLinks: true)
    }
}

extension ChatMessage {
    var userText: TranscriptText {
        if let cachedUserText { return cachedUserText }
        let text = TranscriptText(user: content)
        cachedUserText = text
        return text
    }

    var replyLayout: RenderedReply {
        if let renderedReply { return renderedReply }
        let reply = RenderedReply(self)
        renderedReply = reply
        return reply
    }
}

/// P43: an assistant reply drawn in the order it happened — text, the steps it ran, the text after them. A reply without
/// ordered steps (no steps, or saved before P43) is its text with one Steps row below, as before.
struct OrderedReply: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.transcriptSelection) private var selection
    @ObservedObject var message: ChatMessage
    var actionTarget: ConversationActionTarget?
    var stepsExpanded = false
    /// P41: renders open the bot-msg replies too.

    var body: some View {
        let layout = message.replyLayout
        let segments = layout.segments, projection = layout.text
        let _ = selection?.rendered(.message(message.id), text: projection.string)
        if let segments {
            let indexes = layout.indexes
            ForEach(Array(segments.enumerated()), id: \.offset) { position, segment in
                switch segment {
                case .text(let text): MarkdownContent(message: message, actionTarget: actionTarget, text: text, indexes: indexes[position], renderedBlocks: projection.parts[position])
                case .steps(let range): ActivityRow(message: message, expanded: stepsExpanded, range: range, live: position == segments.count - 1)
                }
            }
            if let reviewer = message.commandReview { CommandReviewNote(reviewer: reviewer, sampleAssessment: true) }
            // Text arrived after the last steps: the live line moves below it.
            if case .text? = segments.last, message.isStreaming { ActivityRow(message: message, headerOnly: true) }
        } else {
            MarkdownContent(message: message, actionTarget: actionTarget, renderedBlocks: projection.parts[0])
            if let reviewer = message.commandReview { CommandReviewNote(reviewer: reviewer, sampleAssessment: true) }
            // P29: one row while streaming and after, so an open row stays open when the turn ends.
            ActivityRow(message: message, expanded: stepsExpanded)
        }
        let shownContent = message.content
        if let actionTarget,
           let options = layout.inferredChoices {
            let status = store.choiceStatus(message, target: actionTarget, key: ChatChoiceInference.answerKey,
                                            binary: ChoiceReply.isYesNo(options.map(\.label)))
            if status.enabled || status.picked != nil {
                ChoicesCard(prompt: "", options: options, picked: status.picked, enabled: status.enabled) { answer in
                    store.answerInferredChoice(target: actionTarget, source: message, shownContent: shownContent, answer: answer)
                }
            }
        }
    }
}

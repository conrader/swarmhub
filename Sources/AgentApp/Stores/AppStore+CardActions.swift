import Foundation

extension DraftCard {
    static let editedPrefix = "Send this edited draft:\n"

    var copyText: String {
        ([channel.map { "Channel: \($0)" }, from.map { "From: \($0)" }, to.map { "To: \($0)" }, subject.map { "Subject: \($0)" }]
            .compactMap { $0 } + [body]).joined(separator: "\n")
    }

    @MainActor static func receipt(for source: ChatMessage, index: Int, in conversation: (any Conversation)?) -> DraftCard? {
        let key = "draftSent.\(index)"
        guard source.metadata[key] == "edited" else { return nil }
        // Older transcripts only carry the approved fields on the linked outgoing row.
        let json = source.metadata["draftFields.\(index)"] ?? conversation?.messages.first {
            $0.role == .user && $0.replyToID == source.id && $0.metadata[ChoiceReply.cardKey] == key && $0.content.hasPrefix(editedPrefix)
        }.map { String($0.content.dropFirst(editedPrefix.count)) }
        return json.flatMap { try? JSONDecoder().decode(Self.self, from: Data($0.utf8)) }
    }

    /// Legacy card replies may already be queued on disk. They carry no signed email approval.
    @MainActor static func permitsLegacyDelivery(_ row: ChatMessage, in conversation: any Conversation) -> Bool {
        guard row.isDraftSend else { return true }
        guard let key = row.metadata[ChoiceReply.cardKey],
              let index = Int(key.dropFirst("draftSent.".count)),
              let source = conversation.messages.first(where: { $0.id == row.replyToID && $0.role == .assistant }) else {
            return false
        }
        guard ChoiceLifecycle.draftClosure(for: source, key: key) == nil else { return false }
        let blocks = ChatCardParser.parseVisibleReply(source.content)
        guard blocks.indices.contains(index), case .draft(let draft) = blocks[index], !draft.isEmail, !draft.isInbound else { return false }
        let json = row.content.hasPrefix(editedPrefix) ? String(row.content.dropFirst(editedPrefix.count))
            : row.metadata[ChoiceReply.quoteKey]
        guard let json else { return row.content == "Send it" }
        guard let decoded = try? JSONDecoder().decode(Self.self, from: Data(json.utf8)) else { return false }
        return !decoded.isEmail && !decoded.isInbound
    }

    var approvedFields: String? {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        guard let data = try? encoder.encode(self) else { return nil }
        return String(decoding: data, as: UTF8.self)
    }
}

/// Where a card's answer goes, captured when the card is rendered: a bot's chat, or a group with the member that
/// wrote the card. Changing the selection never changes it.
enum ConversationActionTarget: Hashable, Sendable {
    case bot(botID: UUID)
    case group(groupID: UUID, botID: UUID)
    var conversationID: UUID {
        switch self {
        case .bot(let botID): botID
        case .group(let groupID, _): groupID
        }
    }
}

extension AppStore {
    /// The bot and conversation a target names, or nil once the bot or group (or the bot's membership) is gone.
    func actionConversation(_ target: ConversationActionTarget) -> (Bot, any Conversation)? {
        switch target {
        case .bot(let botID):
            return bots.first { $0.id == botID }.map { ($0, $0) }
        case .group(let groupID, let botID):
            guard let group = groups.first(where: { $0.id == groupID }), group.memberIDs.contains(botID),
                  let bot = bots.first(where: { $0.id == botID }) else { return nil }
            return (bot, group)
        }
    }

    func canSendDraft(_ source: ChatMessage, at index: Int, bot: Bot, in conversation: any Conversation) -> Bool {
        let key = "draftSent.\(index)"
        return index >= 0 && source.metadata[key] == nil && ChoiceLifecycle.draftClosure(for: source, key: key) == nil &&
            source.role == .assistant &&
            !source.isStreaming && (source.turnState == nil || source.turnState == .finished) &&
            storeRestoreOffer == nil && !bot.isReadOnlyArchive &&
            (!(conversation is GroupChat) || source.authorID == bot.id) && conversation.messages.contains { $0 === source }
    }

    /// Where `row` last sits in the chat (`lastIndex`), from an index kept until the chat's rows change.
    func rowPosition(of row: ChatMessage, in conversation: any Conversation) -> Int? {
        let revision: Int
        switch conversation {
        case let bot as Bot: revision = bot.historyRevision
        case let group as GroupChat: revision = group.historyRevision
        default: return conversation.messages.lastIndex(where: { $0 === row })
        }
        let id = ObjectIdentifier(conversation)
        if let kept = lookupCaches.rowPositions[id], kept.chat === conversation, kept.revision == revision {
            return kept.positions[ObjectIdentifier(row)]
        }
        lookupCaches.rowPositionBuilds += 1
        var positions: [ObjectIdentifier: Int] = [:]
        positions.reserveCapacity(conversation.messages.count)
        for (index, message) in conversation.messages.enumerated() { positions[ObjectIdentifier(message)] = index }
        // A few chats at a time: the ones on screen.
        if lookupCaches.rowPositions.count >= 8 { lookupCaches.rowPositions.removeAll() }
        lookupCaches.rowPositions[id] = (conversation, revision, positions)
        return positions[ObjectIdentifier(row)]
    }

    /// Ordinary questions remain answerable in history. A reply linked to a message
    /// with several cards needs a block key to identify which one it answered.
    func choiceStatus(_ source: ChatMessage, target: ConversationActionTarget, key: String,
                      binary: Bool) -> (picked: String?, enabled: Bool) {
        let state = choiceState(source, target: target, key: key, binary: binary)
        return (state.picked, state.enabled)
    }

    /// Combined choice status and closure in one lookup so views don't compute closure twice per card.
    func choiceState(_ source: ChatMessage, target: ConversationActionTarget, key: String,
                     binary: Bool) -> (picked: String?, enabled: Bool, closed: ChoiceClosure?) {
        let picked = source.metadata[key]
        if picked != nil { return (picked, false, .answered) }
        guard let (bot, conversation) = actionConversation(target),
              storeRestoreOffer == nil, !bot.isReadOnlyArchive, source.role == .assistant,
              (!source.isStreaming && (source.turnState == nil || source.turnState == .finished)) || runningTurns.values.contains(where: { $0.conversation === conversation && $0.botID == bot.id && $0.assistant === source && !$0.stopping && source.isStreaming }),
              !(conversation is GroupChat) || source.authorID == bot.id,
              let index = rowPosition(of: source, in: conversation) else { return (picked, false, nil) }

        let later = conversation.messages.suffix(from: index + 1)

        for reply in later where reply.role == .user && reply.replyToID == source.id {
            if let answeredKey = reply.metadata[ChoiceReply.cardKey] {
                if answeredKey == key { return (reply.content, false, ChoiceLifecycle.closure(source, key: key, messages: conversation.messages, position: index, now: now())) }
            } else if binary, !reply.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                // Older stores and composer replies link to the row, not a particular block.
                let cards = ChatCardParser.parseVisibleReply(source.content).filter {
                    switch $0 {
                    case .choices, .multiChoices, .draft, .pageDraft: true
                    default: false
                    }
                }
                if cards.count <= 1 { return (reply.content, false, ChoiceLifecycle.closure(source, key: key, messages: conversation.messages, position: index, now: now())) }
            }
        }
        // A choice that no longer holds (answered elsewhere, replaced, out of date, withdrawn) takes no answer.
        if key.hasPrefix("picked."),
           let closed = ChoiceLifecycle.closure(source, key: key, messages: conversation.messages, position: index, now: now()) {
            return (nil, false, closed)
        }
        return (nil, true, nil)
    }

    /// A card action uses the target captured by its view, independent of the current chat selection.
    @discardableResult func performCardAction(target: ConversationActionTarget, sourceID: UUID, index: Int, expected: ChatBlock,
                                              choice: ChatChoiceAnswer? = nil, pageDecision: PageDraft.Decision? = nil, editedDraft: DraftCard? = nil, shownContent: String? = nil) -> Bool {
        guard let (bot, conversation) = actionConversation(target),
              let source = conversation.messages.first(where: { $0.id == sourceID }),
              source.role == .assistant else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "card_action",
                source: "performCardAction",
                reason: "missing_conversation_or_source",
                details: ["source_id": sourceID.uuidString]
            )
            return false
        }
        if case .group = target, source.authorID != bot.id {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "card_action",
                source: "performCardAction",
                reason: "group_author_mismatch",
                botID: bot.id,
                botName: bot.name
            )
            return false
        }
        let blocks = ChatCardParser.parseVisibleReply(source.content)
        var index = index
        if !(shownContent == nil || shownContent == source.content) || !blocks.indices.contains(index) || blocks[index] != expected {
            // A draft or page that changed since it was reviewed is never sent: the person reviews the new version.
            let prompt: String? = switch expected { case .choices(let prompt, _, _, _): prompt; case .multiChoices(let prompt, _): prompt; default: nil }
            guard let prompt else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "card_action",
                    source: "performCardAction",
                    reason: "card_changed_non_choice",
                    botID: bot.id,
                    botName: bot.name
                )
                presentError("This card changed. Review the current version before answering it.", reason: .card, bot: bot); return false
            }
            // The reply changed since the choice was drawn. The same card, once in it, is answered where it is now,
            // but only when it asks its own question and the prose that leads into it is the same: a marker card is
            // only what the prose before it says ("Delete …?" must never answer "Keep …?"). Otherwise the chat says
            // the question was replaced, instead of an alert.
            func leadIn(_ list: [ChatBlock], before place: Int) -> String? {
                guard place > 0, case .markdown(let prose)? = list[..<place].last else { return nil }
                return prose.trimmingCharacters(in: .whitespacesAndNewlines)
            }
            let shown = shownContent.map(ChatCardParser.parseVisibleReply) ?? []
            let shownLeadIn = shown.indices.contains(index) && shown[index] == expected ? leadIn(shown, before: index) : nil
            let matches = blocks.indices.filter { blocks[$0] == expected }
            guard !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, let shownLeadIn, matches.count == 1,
                  leadIn(blocks, before: matches[0]) == shownLeadIn else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "card_action",
                    source: "performCardAction",
                    reason: "choice_replaced",
                    botID: bot.id,
                    botName: bot.name
                )
                addWarning(CardAnswerCopy.replaced, in: conversation, after: source)
                save()
                return false
            }
            index = matches[0]
        }
        var question: String?
        let key: String, text: String, value: String
        switch expected {
        case .choices(let prompt, let options, _, _):
            let binary = ChoiceReply.isYesNo(options)
            guard choiceStatus(source, target: target, key: "picked.\(index)", binary: binary).enabled,
                  let reply = choice?.text(options: options) else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "choice_card",
                    source: "performCardAction",
                    reason: "choice_not_enabled_or_empty",
                    botID: bot.id,
                    botName: bot.name
                )
                return false
            }
            do {
                // A marker-style card puts its question in the prose before the options.
                if !prompt.isEmpty { question = prompt }
                else if case .markdown(let prose)? = blocks[..<index].last { question = prose }
                else { question = "Choice \(index + 1) (\(options.joined(separator: " / ")))" }
            }
            key = "picked.\(index)"; text = reply; value = reply
        case .multiChoices(let prompt, let options):
            question = prompt.isEmpty ? SwarmhubBlock.visibleText(source.content) : prompt
            guard choiceStatus(source, target: target, key: "picked.\(index)", binary: false).enabled,
                  let reply = choice?.multipleText(options: options) else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "multi_choice_card",
                    source: "performCardAction",
                    reason: "choice_not_enabled_or_empty",
                    botID: bot.id,
                    botName: bot.name
                )
                return false
            }
            key = "picked.\(index)"; text = reply; value = reply
        case .pageDraft(let draft):
            key = "pageReview.\(index)"
            guard let pageDecision, !source.isStreaming,
                  choiceStatus(source, target: target, key: key, binary: false).enabled,
                  let json = try? JSONEncoder().encode(draft) else { return false }
            if conversation === bot, bot.sampleRole == .patch, bot.sampleProfile != nil,
               source.metadata[SampleWalkthrough.draftMarker] != nil {
                guard pageDecision == .approve || source.metadata[SampleWalkthrough.draftMarker] != "short" else { return false }
                source.metadata[key] = pageDecision.rawValue
                bot.messages.append(ChatMessage(role: .user, content: pageDecision.reply, replyToID: source.id))
                let reply = pageDecision == .approve ? ChatMessage(role: .assistant, content: "Release notes approved in this sample.") : SampleWalkthrough.draft(short: true)
                bot.messages.append(reply)
                chatScroll.personSent(bot.id)
                save()
                return true
            }
            question = String(decoding: json, as: UTF8.self)
            text = pageDecision.reply
            value = pageDecision.rawValue
        case .draft(let original):
            guard !original.isInbound, editedDraft?.isInbound != true else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "draft_card",
                    source: "performCardAction",
                    reason: "inbound_draft",
                    botID: bot.id,
                    botName: bot.name
                )
                return false
            }
            guard canSendDraft(source, at: index, bot: bot, in: conversation) else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "draft_card",
                    source: "performCardAction",
                    reason: "draft_not_sendable",
                    botID: bot.id,
                    botName: bot.name
                )
                return false
            }
            guard !original.isEmail, editedDraft?.isEmail != true else {
                UIClickDiagnostics.shared.recordActionDropped(
                    action: "draft_card",
                    source: "performCardAction",
                    reason: "email_requires_verified_approval",
                    botID: bot.id,
                    botName: bot.name
                )
                presentError("Email requires a verified sender and signed approval in the workspace.", reason: .card, bot: bot)
                return false
            }
            key = "draftSent.\(index)"
            let hasOtherDraft = blocks.enumerated().contains { offset, block in
                if case .draft = block { return offset != index }
                return false
            }
            let needsQuote = conversation.messages.last !== source || hasOtherDraft || !isIdle(conversation) ||
                hasWaitingTurn(in: conversation) || turnCapacityProblem(for: [bot]) != nil
            if let editedDraft, editedDraft != original {
                guard let fields = editedDraft.approvedFields else { return false }
                source.metadata["draftFields.\(index)"] = fields
                text = DraftCard.editedPrefix + fields
                value = "edited"
                if needsQuote {
                    guard let originalFields = original.approvedFields else { return false }
                    question = originalFields
                }
            } else {
                text = "Send it"
                value = "1"
                if needsQuote {
                    // “Send it” needs the entire selected draft when it could refer to another.
                    guard let fields = original.approvedFields else { return false }
                    question = fields
                }
            }
        default: return false
        }
        let accepted = sendCardReply(text, bot: bot, in: conversation, source: source, key: key, value: value, question: question)
        if !accepted && value == "edited" { source.metadata["draftFields.\(index)"] = nil }
        return accepted
    }

    @discardableResult func answerInferredChoice(target: ConversationActionTarget, source: ChatMessage, shownContent: String, answer: ChatChoiceAnswer) -> Bool {
        guard source.content == shownContent, let options = ChatChoiceInference.options(in: shownContent),
              let (bot, conversation) = actionConversation(target),
              let reply = answer.text(options: options.map(\.reply)) else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "inferred_choice_card",
                source: "answerInferredChoice",
                reason: "content_changed_or_missing_target"
            )
            return false
        }
        let binary = ChoiceReply.isYesNo(options.map(\.label))
        let key = ChatChoiceInference.answerKey
        guard choiceStatus(source, target: target, key: key, binary: binary).enabled else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "inferred_choice_card",
                source: "answerInferredChoice",
                reason: "choice_not_enabled",
                botID: bot.id,
                botName: bot.name
            )
            return false
        }
        return sendCardReply(reply, bot: bot, in: conversation, source: source, key: key, value: reply,
                             question: SwarmhubBlock.visibleText(shownContent))
    }

    private func sendCardReply(_ text: String, bot: Bot, in conversation: any Conversation, source: ChatMessage,
                               key: String, value: String, question: String?) -> Bool {
        guard source.metadata[key] == nil else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "card_reply",
                source: "sendCardReply",
                reason: "already_answered",
                botID: bot.id,
                botName: bot.name,
                details: ["card_key": key]
            )
            return false
        }
        let draftSend = key.hasPrefix("draftSent.")
        var metadata = [ChoiceReply.cardKey: key]
        if let question, !draftSend, !key.hasPrefix("pageReview.") {
            let excerpt = question.trimmingCharacters(in: .whitespacesAndNewlines)
            let quote = excerpt.count > 1200 ? "…" + String(excerpt.suffix(1200)) : excerpt
            metadata[ChoiceReply.quoteKey] = "\(bot.name): \(quote)"
        } else if let question {
            metadata[ChoiceReply.quoteKey] = question
        }
        // The accepted turn saves the transcript before send returns. Persist the draft marker with it.
        if draftSend { source.metadata[key] = value }
        let accepted = if let group = conversation as? GroupChat {
            send(text: text, to: group, recipientIDs: [bot.id], sourceMessageID: source.id, queueChoice: true, metadata: metadata)
        } else {
            send(text: text, bot: bot, conversation: conversation, replyToID: source.id, waitWhenFull: true, metadata: metadata)
        }
        if !accepted && draftSend { source.metadata[key] = nil }
        if accepted && !draftSend { source.metadata[key] = value; save() }
        // The person answered: the chat goes to the newest as their answer lands and the card collapses above it.
        if accepted {
            chatScroll.personSent(conversation.id)
            UIClickDiagnostics.shared.recordUIAction(
                action: "card_reply",
                source: "sendCardReply",
                botID: bot.id,
                botName: bot.name,
                target: key
            )
        } else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "card_reply",
                source: "sendCardReply",
                reason: "store_send_rejected",
                botID: bot.id,
                botName: bot.name,
                details: ["card_key": key]
            )
        }
        return accepted
    }
}

/// What the chat says when a card's answer cannot go where the card was.
enum CardAnswerCopy {
    static let replaced = "This question was replaced. Answer the current version of it."
}

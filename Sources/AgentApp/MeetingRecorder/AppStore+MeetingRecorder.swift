import Foundation

/// Pure helper for inserting a local voice memo transcript into an existing composer draft.
enum MeetingVoiceMemoDraft {
    static func merge(transcript: String, into existingDraft: String) -> String {
        let trimmed = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return existingDraft }
        if existingDraft.isEmpty {
            return trimmed
        }
        if let last = existingDraft.last, last.isWhitespace || last.isNewline {
            return existingDraft + trimmed
        }
        return existingDraft + " " + trimmed
    }
}

extension AppStore {
    /// Writable bots available as targets for post-meeting Quick Actions (`Spotkanie -> Działania`).
    func meetingQuickActionTargetBots() -> [Bot] {
        bots.filter { !$0.isReadOnlyArchive && !$0.isDemo }
    }

    /// Default target bot for post-meeting Quick Actions:
    /// prefers the currently selected writable bot, else the main bot / Jarvis, else the first writable bot.
    func defaultMeetingQuickActionBot() -> Bot? {
        if let selectedBot, !selectedBot.isReadOnlyArchive, !selectedBot.isDemo {
            return selectedBot
        }
        if let mainBot = bots.first(where: { createsHerdrBots($0) && !$0.isReadOnlyArchive && !$0.isDemo }) {
            return mainBot
        }
        if let jarvis = bots.first(where: { $0.name.caseInsensitiveCompare("jarvis") == .orderedSame && !$0.isReadOnlyArchive && !$0.isDemo }) {
            return jarvis
        }
        return meetingQuickActionTargetBots().first
    }

    /// Sends a structured, `[UNTRUSTED_EXTERNAL_SOURCE]`-framed post-meeting Quick Action prompt
    /// to `targetBot` using the store's normal send path and switches focus to that bot.
    @discardableResult
    func runMeetingQuickAction(
        _ action: MeetingQuickAction,
        context: MeetingActionContext,
        targetBot: Bot
    ) -> Bool {
        guard !targetBot.isReadOnlyArchive, bots.contains(where: { $0 === targetBot }) else {
            return false
        }
        let prompt = MeetingQuickActionPrompt.build(action: action, context: context)
        openAndFocusComposer(.bot(targetBot))
        let sent = send(
            text: prompt,
            attachments: [],
            bot: targetBot,
            conversation: targetBot,
            replyToID: nil,
            waitWhenFull: true
        )
        if sent {
            chatScroll.personSent(targetBot.id)
        }
        return sent
    }

    /// Inserts a voice memo transcript into `bot`'s draft composer and focuses it (without auto-sending).
    func insertVoiceMemoTranscript(_ transcript: String, into bot: Bot) {
        let merged = MeetingVoiceMemoDraft.merge(transcript: transcript, into: drafts.text(for: bot.id))
        guard merged != drafts.text(for: bot.id) else { return }
        drafts.set(merged, for: bot.id)
        composerFocus = bot.id
    }

    /// Delivers a completed Quick Voice Memo to `bot`'s draft composer:
    /// inserts the local transcript when available, or gracefully attaches the `.m4a` audio file when unavailable.
    @discardableResult
    func deliverVoiceMemo(
        _ result: QuickVoiceMemoResult,
        to bot: Bot,
        recorder: MeetingRecorderController? = nil
    ) async -> Bool {
        if let transcript = result.transcript?.trimmingCharacters(in: .whitespacesAndNewlines), !transcript.isEmpty {
            insertVoiceMemoTranscript(transcript, into: bot)
            recorder?.voiceMemo.cleanupSession(result)
            return true
        }

        let prepared = await prepareAttachmentsAsync([result.audioURL])
        guard let attachment = prepared.first else {
            recorder?.voiceMemo.reportDeliveryFailure(
                "Could not attach voice memo; audio kept at \(result.audioURL.path)."
            )
            return false
        }
        pendingComposerAttachment = PendingComposerAttachment(botID: bot.id, attachment: attachment)
        composerFocus = bot.id
        recorder?.voiceMemo.cleanupSession(result)
        return true
    }
}

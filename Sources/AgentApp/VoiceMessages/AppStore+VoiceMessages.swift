import Foundation

extension AppStore {
    func makeVoiceMessageController() -> VoiceMessageController {
        let dir = fileURL.deletingLastPathComponent().appending(path: "voice-messages", directoryHint: .isDirectory)
        let transcriber = HerdrVoiceTranscriptionClient { [weak self] target in
            try await MainActor.run {
                guard let self else { throw VoiceTranscriptionError.serverUnreachable }
                guard let server = self.voiceMessageServer(for: target) else {
                    throw VoiceTranscriptionError.serverUnreachable
                }
                return try self.herdrClient(for: server)
            }
        }
        return VoiceMessageController(
            recorder: LiveVoiceMessageRecorder(),
            transcriber: transcriber,
            recordingsDirectory: dir,
            isMeetingRecordingActive: { [weak self] in
                self?.meetingRecorder.isMeetingRecordingActive ?? false
            },
            reserveCapture: { [weak self] in
                self?.meetingRecorder.reserveVoiceMessageCapture() ?? true
            },
            releaseCapture: { [weak self] in
                self?.meetingRecorder.releaseVoiceMessageCapture()
            },
            deliverTranscript: { [weak self] text, target in
                self?.sendVoiceTranscript(text, to: target) ?? false
            },
            now: { [weak self] in
                self?.now() ?? Date()
            }
        )
    }

    /// Resolves the workspace server that handles `POST /api/voice/transcribe` for `target`.
    func voiceMessageServer(for target: VoiceMessageTarget) -> HerdrServer? {
        switch target {
        case .bot(let botID):
            if let bot = bots.first(where: { $0.id == botID }), bot.backend == .herdr {
                return herdrServer(for: bot)
            }
            return herdrServers.first
        case .group(let groupID):
            if let group = groups.first(where: { $0.id == groupID }),
               let member = members(of: group).first(where: { $0.backend == .herdr }) {
                return herdrServer(for: member)
            }
            return herdrServers.first
        }
    }

    /// Display name of the chat where voice recording started.
    func voiceMessageTargetName(for target: VoiceMessageTarget) -> String? {
        switch target {
        case .bot(let botID):
            bots.first(where: { $0.id == botID })?.name
        case .group(let groupID):
            groups.first(where: { $0.id == groupID })?.name
        }
    }

    /// The currently open writable chat destination for starting a voice message via shortcut.
    /// None while a place (`WorkspacePlace`) covers the chat: nobody would see for whom the microphone runs.
    func currentVoiceMessageTarget() -> VoiceMessageTarget? {
        guard storeRestoreOffer == nil, place == nil else { return nil }
        if let group = selectedGroup {
            return .group(group.id)
        }
        if let bot = selectedBot, !bot.isReadOnlyArchive {
            return .bot(bot.id)
        }
        return nil
    }

    /// Submits a transcribed voice message through the same send path as a typed message,
    /// targeting the chat where recording started (even if the user switched chats) while
    /// preserving any draft already typed in that chat and keeping the 5-second hold & Cancel intact.
    @discardableResult
    func sendVoiceTranscript(_ text: String, to target: VoiceMessageTarget) -> Bool {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard storeRestoreOffer == nil, !trimmed.isEmpty else { return false }

        switch target {
        case .bot(let botID):
            guard let bot = bots.first(where: { $0.id == botID }), !bot.isReadOnlyArchive else { return false }
            if bot.backend == .herdr, !validateHerdrDraft(trimmed, attachments: [], bot: bot) {
                return false
            }
            let steerSession = !isStreaming(in: bot) && usesWorkspaceQueue(bot) && !herdrWaits(bot).waits
                ? herdrPresence(for: bot)?.steerableSession
                : nil

            if let steerSession {
                guard usesWorkspaceQueue(bot) else { return false }
                flushBurst(for: bot, settle: true)
                let user = ChatMessage(role: .user, content: trimmed, createdAt: now(), replyToID: nil, attachments: [])
                guard sendWorkspaceSteer(user, bot: bot, session: steerSession) else { return false }
            } else if burstEligible(bot, replyToID: nil) {
                guard holdForBurst(text: trimmed, attachments: [], bot: bot, replyToID: nil) else { return false }
            } else {
                flushBurst(for: bot, settle: true)
                guard send(text: trimmed, attachments: [], bot: bot, conversation: bot, replyToID: nil, waitWhenFull: true) else {
                    return false
                }
                if burstQuiet == .zero, bot.backend == .herdr, bot.sampleProfile == nil,
                   let row = bot.messages.last(where: { $0.role == .user }) {
                    didFlushBurst(row, rows: 1, bot: bot, outcome: dispatchedOutcome(of: row))
                }
            }
            chatScroll.personSent(bot.id)
            return true

        case .group(let groupID):
            guard let group = groups.first(where: { $0.id == groupID }) else { return false }
            let sent = send(text: trimmed, attachments: [], to: group, usesComposerReply: false)
            if sent {
                chatScroll.personSent(group.id)
            }
            return sent
        }
    }

    func toggleVoiceMessageFromShortcut() async {
        if voiceMessage.isRecording {
            await voiceMessage.sendRecording()
        } else if voiceMessage.hasPendingRecording {
            voiceMessage.requireResolutionOfPendingRecording()
        } else if !voiceMessage.isBusy, let target = currentVoiceMessageTarget() {
            await voiceMessage.startRecording(for: target)
        }
    }
}

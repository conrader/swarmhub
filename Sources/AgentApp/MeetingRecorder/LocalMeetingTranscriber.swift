@preconcurrency import AVFoundation
import CoreMedia
import Foundation
import Speech

/// On-device `$0` local meeting transcription interface (injectable in tests). `userName` labels the left channel.
protocol MeetingTranscribing: Sendable {
    func transcribeLocal(
        leftChannelURL: URL?,
        rightChannelURL: URL?,
        mode: MeetingCaptureMode,
        locale: Locale,
        userName: String
    ) async -> MeetingClientTranscript?
}

/// On-device Apple `SpeechAnalyzer` (macOS 26+) preserving free 2-channel L=the user's name / R=`Other`
/// speaker split for 1:1 calls. Falls back gracefully to `nil` on macOS < 26 or when unavailable,
/// allowing the workspace server's `$0` local hook or archive pipeline to proceed cleanly.
struct AppleLocalMeetingTranscriber: MeetingTranscribing, Sendable {
    func transcribeLocal(
        leftChannelURL: URL?,
        rightChannelURL: URL?,
        mode: MeetingCaptureMode,
        locale: Locale = Locale.current,
        userName: String
    ) async -> MeetingClientTranscript? {
        guard #available(macOS 26.0, *) else {
            return nil
        }
        return await transcribeWithSpeechAnalyzer(
            leftChannelURL: leftChannelURL,
            rightChannelURL: rightChannelURL,
            mode: mode,
            locale: locale,
            userName: userName
        )
    }

    @available(macOS 26.0, *)
    private func transcribeWithSpeechAnalyzer(
        leftChannelURL: URL?,
        rightChannelURL: URL?,
        mode: MeetingCaptureMode,
        locale: Locale,
        userName: String
    ) async -> MeetingClientTranscript? {
        guard SpeechTranscriber.isAvailable else { return nil }
        let resolvedLocale: Locale
        if let equiv = await SpeechTranscriber.supportedLocale(equivalentTo: locale) {
            resolvedLocale = equiv
        } else if let enUS = await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: "en-US")) {
            resolvedLocale = enUS
        } else {
            return nil
        }

        var merged: [MeetingTranscriptSegment] = []
        if let leftChannelURL {
            let leftSegs = (try? await transcribeMonoFile(
                url: leftChannelURL,
                locale: resolvedLocale,
                speaker: userName,
                channel: "L"
            )) ?? []
            merged.append(contentsOf: leftSegs)
        }
        if mode == .call, let rightChannelURL {
            let rightSegs = (try? await transcribeMonoFile(
                url: rightChannelURL,
                locale: resolvedLocale,
                speaker: "Other",
                channel: "R"
            )) ?? []
            merged.append(contentsOf: rightSegs)
        }
        guard !merged.isEmpty else { return nil }
        merged.sort { lhs, rhs in
            if lhs.start != rhs.start { return lhs.start < rhs.start }
            return lhs.end < rhs.end
        }
        let engineLabel = (mode == .call && rightChannelURL != nil) ? "apple-2ch" : "apple-local"
        return MeetingClientTranscript(engine: engineLabel, segments: merged)
    }

    @available(macOS 26.0, *)
    private func transcribeMonoFile(
        url: URL,
        locale: Locale,
        speaker: String,
        channel: String
    ) async throws -> [MeetingTranscriptSegment] {
        let transcriber = SpeechTranscriber(locale: locale, preset: .transcription)
        let analyzer = SpeechAnalyzer(modules: [transcriber])
        let audioFile = try AVAudioFile(forReading: url)

        let collector = Task<[MeetingTranscriptSegment], Error> {
            var collected: [MeetingTranscriptSegment] = []
            for try await result in transcriber.results {
                guard result.isFinal else { continue }
                let text = String(result.text.characters).trimmingCharacters(in: .whitespacesAndNewlines)
                guard !text.isEmpty else { continue }
                let startSec = max(0, result.range.start.seconds.isFinite ? result.range.start.seconds : 0)
                let endSec = max(startSec, result.range.end.seconds.isFinite ? result.range.end.seconds : startSec)
                collected.append(MeetingTranscriptSegment(
                    start: startSec,
                    end: endSec,
                    speaker: speaker,
                    channel: channel,
                    text: text,
                    engine: "apple-2ch",
                    costUsd: 0.0,
                    markers: []
                ))
            }
            return collected
        }

        _ = try await analyzer.analyzeSequence(from: audioFile)
        try await analyzer.finalizeAndFinishThroughEndOfInput()
        return try await collector.value
    }
}

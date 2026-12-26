import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

@Suite struct MessageActionTimestampTests {
    private static func utcCalendar() throws -> Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(secondsFromGMT: 0))
        return calendar
    }

    private static func utcDate(year: Int, month: Int, day: Int, hour: Int, minute: Int, second: Int = 0) throws -> Date {
        let calendar = try utcCalendar()
        return try #require(calendar.date(from: DateComponents(
            calendar: calendar,
            timeZone: calendar.timeZone,
            year: year,
            month: month,
            day: day,
            hour: hour,
            minute: minute,
            second: second
        )))
    }

    @Test func formatsTodayAsTimeOnlyRespectingLocale() throws {
        let calendar = try Self.utcCalendar()
        let now = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 18, minute: 30)
        let earlierToday = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 14, minute: 5)

        let us = MessageActionTimestamp.label(
            for: earlierToday,
            relativeTo: now,
            calendar: calendar,
            locale: Locale(identifier: "en_US")
        )
        #expect(us.contains("2:05"))
        #expect(us.contains("PM"))
        #expect(!us.contains("Dec"))
        #expect(!us.contains("2026"))

        let pl = MessageActionTimestamp.label(
            for: earlierToday,
            relativeTo: now,
            calendar: calendar,
            locale: Locale(identifier: "pl_PL")
        )
        #expect(pl.contains("14:05"))
        #expect(!pl.contains("2026"))
    }

    @Test func formatsEarlierSameYearWithAbbreviatedMonthDayAndTime() throws {
        let calendar = try Self.utcCalendar()
        let now = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 18, minute: 30)
        let earlierSameYear = try Self.utcDate(year: 2026, month: 3, day: 7, hour: 9, minute: 42)

        let text = MessageActionTimestamp.label(
            for: earlierSameYear,
            relativeTo: now,
            calendar: calendar,
            locale: Locale(identifier: "en_US")
        )
        #expect(text.contains("Mar"))
        #expect(text.contains("7"))
        #expect(text.contains("9:42"))
        #expect(!text.contains("2026"))
    }

    @Test func formatsPreviousYearWithYearMonthDayAndTime() throws {
        let calendar = try Self.utcCalendar()
        let now = try Self.utcDate(year: 2026, month: 1, day: 2, hour: 9, minute: 0)
        let previousYear = try Self.utcDate(year: 2025, month: 12, day: 31, hour: 23, minute: 15)

        let text = MessageActionTimestamp.label(
            for: previousYear,
            relativeTo: now,
            calendar: calendar,
            locale: Locale(identifier: "en_US")
        )
        #expect(text.contains("2025"))
        #expect(text.contains("Dec"))
        #expect(text.contains("31"))
        #expect(text.contains("11:15"))
    }

    @Test func prefersContinuedAtOverCreatedAt() throws {
        let calendar = try Self.utcCalendar()
        let now = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 18, minute: 30)
        let created = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 10, minute: 11)
        let continued = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 11, minute: 22)

        let message = ChatMessage(role: .assistant, content: "Continued reply", createdAt: created)
        #expect(MessageActionTimestamp.shownDate(for: message) == created)
        #expect(MessageActionTimestamp.label(
            for: message,
            relativeTo: now,
            calendar: calendar,
            locale: Locale(identifier: "en_US")
        ).contains("10:11"))

        message.continuedAt = continued
        #expect(MessageActionTimestamp.shownDate(for: message) == continued)
        let updated = MessageActionTimestamp.label(
            for: message,
            relativeTo: now,
            calendar: calendar,
            locale: Locale(identifier: "en_US")
        )
        #expect(updated.contains("11:22"))
        #expect(!updated.contains("10:11"))
    }

    @Test func tooltipFormatsCompleteDateAndStandardTime() throws {
        let calendar = try Self.utcCalendar()
        let date = try Self.utcDate(year: 2026, month: 12, day: 16, hour: 14, minute: 5, second: 9)

        let tooltip = MessageActionTimestamp.tooltip(
            for: date,
            calendar: calendar,
            locale: Locale(identifier: "en_US")
        )
        #expect(tooltip.contains("December"))
        #expect(tooltip.contains("16"))
        #expect(tooltip.contains("2026"))
        #expect(tooltip.contains("2:05:09"))
    }

    @Test func placementIsLeadingForUserAndTrailingForAssistant() {
        #expect(MessageActionTimestamp.placement(mine: true) == .leading)
        #expect(MessageActionTimestamp.placement(mine: false) == .trailing)
    }
}

@Suite(.serialized) @MainActor struct MessageActionTimestampViewTests {
    private func offline() -> ServerFixture {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        return fixture
    }

    @Test func userMessageRendersTimestampOnLeadingSideOfActionButtons() async throws {
        let fixture = offline()
        let createdAt = Calendar.current.startOfDay(for: .now).addingTimeInterval(9 * 3600 + 15 * 60)
        let message = ChatMessage(role: .user, content: "Timestamp check", createdAt: createdAt)
        let view = MessageView(message: message)
            .environment(\.showTranscriptActions, true)

        try await withAccessibleBlock(view, fixture: fixture, size: .init(width: 600, height: 220)) { host in
            try await waitUntil(timeout: .seconds(8)) {
                host.layoutSubtreeIfNeeded()
                host.window?.displayIfNeeded()
                return element("message.actionTimestamp", role: .staticText, in: host) != nil
                    && element("Add reaction", role: .button, in: host) != nil
                    && element("Reply to message", role: .button, in: host) != nil
            }
            let timestamp = try #require(element("message.actionTimestamp", role: .staticText, in: host))
            let reaction = try #require(element("Add reaction", role: .button, in: host))
            let reply = try #require(element("Reply to message", role: .button, in: host))

            let tsFrame = try #require(timestamp.accessibilityFrame?())
            let reactionFrame = try #require(reaction.accessibilityFrame?())
            let replyFrame = try #require(reply.accessibilityFrame?())

            #expect(tsFrame.maxX <= reactionFrame.minX, "User action timestamp should sit on the leading side of action buttons")
            #expect(reactionFrame.maxX <= replyFrame.minX)

            let expected = MessageActionTimestamp.label(for: createdAt)
            let visible = try await mountedText(host)
            #expect(visible.contains(expected), "Rendered text: \(visible)")
            let tsValue: String? = timestamp.accessibilityValue?()
            #expect(tsValue == createdAt.formatted(date: .abbreviated, time: .shortened))
            #expect(timestamp.accessibilityHelp?() == MessageActionTimestamp.tooltip(for: createdAt))
        }
    }

    @Test func assistantMessageRendersContinuedTimestampOnTrailingSideOfActionButtons() async throws {
        let fixture = offline()
        let createdAt = Calendar.current.startOfDay(for: .now).addingTimeInterval(9 * 3600 + 15 * 60)
        let continuedAt = Calendar.current.startOfDay(for: .now).addingTimeInterval(10 * 3600 + 42 * 60)
        let message = ChatMessage(role: .assistant, content: "Here is the reply.", createdAt: createdAt)
        message.continuedAt = continuedAt
        let view = MessageView(message: message)
            .environment(\.showTranscriptActions, true)

        try await withAccessibleBlock(view, fixture: fixture, size: .init(width: 600, height: 220)) { host in
            try await waitUntil(timeout: .seconds(8)) {
                host.layoutSubtreeIfNeeded()
                host.window?.displayIfNeeded()
                return element("message.actionTimestamp", role: .staticText, in: host) != nil
                    && element("Copy reply", role: .button, in: host) != nil
            }
            let timestamp = try #require(element("message.actionTimestamp", role: .staticText, in: host))
            let copy = try #require(element("Copy reply", role: .button, in: host))

            let tsFrame = try #require(timestamp.accessibilityFrame?())
            let copyFrame = try #require(copy.accessibilityFrame?())

            #expect(tsFrame.minX >= copyFrame.maxX, "Assistant action timestamp should sit on the trailing side of action buttons")

            let expected = MessageActionTimestamp.label(for: continuedAt)
            let original = MessageActionTimestamp.label(for: createdAt)
            let visible = try await mountedText(host)
            #expect(visible.contains(expected) && !visible.contains(original), "Rendered text: \(visible)")
            let tsValue: String? = timestamp.accessibilityValue?()
            #expect(tsValue == continuedAt.formatted(date: .abbreviated, time: .shortened))
            #expect(timestamp.accessibilityHelp?() == MessageActionTimestamp.tooltip(for: continuedAt))
        }
    }

    @Test func actionTimestampRemainsHiddenWhenNotRevealedOrNotOffered() async throws {
        let fixture = offline()
        let createdAt = Calendar.current.startOfDay(for: .now).addingTimeInterval(9 * 3600 + 15 * 60)
        // A person's own bubble always shows its time next to the receipt, so this is a reply.
        let quiet = ChatMessage(role: .assistant, content: "Quiet message", createdAt: createdAt)
        let size = NSSize(width: 600, height: 220)
        _ = NSApplication.shared
        let host = NSHostingView(rootView: MessageView(message: quiet)
            .environmentObject(fixture.store)
            .defaultAppStorage(fixture.store.defaults)
            .environment(\.colorScheme, .light)
            .background(Color.white)
            .frame(width: size.width, height: size.height))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                              styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.contentView = host
        host.frame = NSRect(origin: .zero, size: size)
        defer { window.contentView = nil; window.close() }
        let visible = try await mountedText(host)
        #expect(visible.contains("Quiet message"))
        #expect(!visible.contains(MessageActionTimestamp.label(for: createdAt)), "Rendered text: \(visible)")

        let system = ChatMessage(role: .system, content: "System note", createdAt: createdAt)
        try await withAccessibleBlock(MessageView(message: system).environment(\.showTranscriptActions, true),
                                      fixture: fixture, size: .init(width: 600, height: 220)) { host in
            _ = try await mountedText(host)
            #expect(element("message.actionTimestamp", in: host) == nil)
        }

        let streaming = ChatMessage(role: .assistant, content: "Still writing…", createdAt: createdAt, isStreaming: true)
        try await withAccessibleBlock(MessageView(message: streaming).environment(\.showTranscriptActions, true),
                                      fixture: fixture, size: .init(width: 600, height: 220)) { host in
            _ = try await mountedText(host)
            #expect(element("message.actionTimestamp", in: host) == nil)
        }
    }

    @Test func groupChatHeadingTimestampRemainsIntactWithActionTimestamp() async throws {
        let fixture = offline()
        let bot = Bot(name: "Reviewer", backend: .mock)
        let createdAt = Calendar.current.startOfDay(for: .now).addingTimeInterval(11 * 3600 + 25 * 60)
        let message = ChatMessage(role: .assistant, content: "Looks good to me.", createdAt: createdAt)
        let view = MessageView(message: message, author: bot)
            .environment(\.showTranscriptActions, true)

        try await withAccessibleBlock(view, fixture: fixture, size: .init(width: 600, height: 240)) { host in
            try await waitUntil(timeout: .seconds(8)) {
                host.layoutSubtreeIfNeeded()
                host.window?.displayIfNeeded()
                return element("message.actionTimestamp", role: .staticText, in: host) != nil
            }
            let visible = try await mountedText(host)
            #expect(visible.contains("Reviewer"), "Rendered text: \(visible)")
            #expect(visible.contains(MessageActionTimestamp.label(for: createdAt)), "Rendered text: \(visible)")
        }
    }
}

import Foundation

/// Formats and positions the compact timestamp shown alongside a message's hover/focus actions.
enum MessageActionTimestamp {
    enum Placement: Equatable, Sendable {
        case leading
        case trailing
    }

    /// A reply that continued after the person's follow-ups sits below them, so it shows when it continued,
    /// not when its turn started.
    static func shownDate(for message: ChatMessage) -> Date {
        message.continuedAt ?? message.createdAt
    }

    /// User messages are trailing-aligned, so the timestamp sits on the leading side of the action buttons to keep
    /// the buttons anchored under the bubble's trailing edge. Assistant messages are leading-aligned, so the
    /// timestamp sits on the trailing side of the buttons.
    static func placement(mine: Bool) -> Placement {
        mine ? .leading : .trailing
    }

    static func formatStyle(
        for date: Date,
        relativeTo now: Date = .now,
        calendar: Calendar = .autoupdatingCurrent,
        locale: Locale = .autoupdatingCurrent
    ) -> Date.FormatStyle {
        var style: Date.FormatStyle
        if calendar.isDate(date, inSameDayAs: now) {
            style = .dateTime.hour().minute()
        } else if calendar.isDate(date, equalTo: now, toGranularity: .year) {
            style = .dateTime.month(.abbreviated).day().hour().minute()
        } else {
            style = .dateTime.year().month(.abbreviated).day().hour().minute()
        }
        style.calendar = calendar
        style.timeZone = calendar.timeZone
        style.locale = locale
        return style
    }

    static func label(
        for date: Date,
        relativeTo now: Date = .now,
        calendar: Calendar = .autoupdatingCurrent,
        locale: Locale = .autoupdatingCurrent
    ) -> String {
        date.formatted(formatStyle(for: date, relativeTo: now, calendar: calendar, locale: locale))
    }

    static func label(
        for message: ChatMessage,
        relativeTo now: Date = .now,
        calendar: Calendar = .autoupdatingCurrent,
        locale: Locale = .autoupdatingCurrent
    ) -> String {
        label(for: shownDate(for: message), relativeTo: now, calendar: calendar, locale: locale)
    }

    static func tooltip(
        for date: Date,
        calendar: Calendar = .autoupdatingCurrent,
        locale: Locale = .autoupdatingCurrent
    ) -> String {
        var style = Date.FormatStyle(date: .complete, time: .standard)
        style.calendar = calendar
        style.timeZone = calendar.timeZone
        style.locale = locale
        return date.formatted(style)
    }
}

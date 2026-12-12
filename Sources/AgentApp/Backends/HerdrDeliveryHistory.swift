import Foundation

/// Keeps only the task text and state needed to evaluate arbitrary current note markers.
actor HerdrDeliveryHistory {
    struct Session: Hashable, Sendable {
        let core: String
        let agent: HerdrClient.AgentRef
    }

    struct Watermark: Sendable {
        let after: Int
        let tasks: [HerdrClient.Item]
    }

    private struct Entry {
        let watermark: Watermark
        let updated: ContinuousClock.Instant
    }

    private var entries: [Session: Entry] = [:]
    private var invalidation = 0

    func invalidate(_ session: Session) {
        invalidation += 1
        entries[session] = nil
    }

    func read(_ session: Session, fetch: @Sendable (Int?) async throws -> HerdrClient.HistoryPage) async throws -> Watermark {
        let initialInvalidation = invalidation
        let entry = entries[session]
        let previous = entry?.watermark
        // Pending rows can change in place after more rows have arrived. Re-read through the oldest
        // pending row, or through the last known ID when all earlier rows were settled.
        let boundary = previous.map { known in
            known.tasks.first(where: { $0.state == "pending" })?.id ?? known.after
        }
        var tasks: [HerdrClient.Item] = []
        var before: Int?
        var after = 0
        repeat {
            let page = try await fetch(before)
            if before == nil { after = page.items.map(\.id).max() ?? 0 }
            let pageTasks = page.items.filter { $0.kind == "task" }
            if let boundary, page.items.contains(where: { $0.id == boundary }) {
                // The bridge may correct a previously sent task to not_sent. Prefer every
                // row on the refreshed page, even those before the cached watermark.
                let oldest = page.items.map(\.id).min() ?? boundary
                tasks.append(contentsOf: pageTasks)
                tasks.append(contentsOf: previous?.tasks.filter { $0.id < oldest } ?? [])
                break
            }
            tasks.append(contentsOf: pageTasks)
            guard let next = page.before else { break }
            if let before, next >= before {
                throw HerdrClient.Failure.http(502, "The workspace returned an invalid history page.")
            }
            before = next
        } while true
        let watermark = Watermark(after: after, tasks: tasks.sorted { $0.id < $1.id })
        if invalidation == initialInvalidation, entries[session]?.updated == entry?.updated {
            if entries[session] == nil, entries.count >= 64,
               let oldest = entries.min(by: { $0.value.updated < $1.value.updated })?.key {
                entries[oldest] = nil
            }
            entries[session] = Entry(watermark: watermark, updated: .now)
        }
        return watermark
    }
}

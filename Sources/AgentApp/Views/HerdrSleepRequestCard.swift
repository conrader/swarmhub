import SwiftUI

struct HerdrSleepRequestCard: View {
    let manager: Bot
    var inInbox = false
    var proposals: [AppStore.PendingHerdrSleep]? = nil
    var showsRecords = true

    var body: some View {
        BotStoreAware(bot: manager) { relay in
            HerdrSleepRequestCardBody(relay: relay, manager: manager, inInbox: inInbox, proposals: proposals, showsRecords: showsRecords)
        }
    }
}

private struct HerdrSleepRequestCardBody: View {
    @ObservedObject var relay: StoreRelay
    private var store: AppStore { relay.store }
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let manager: Bot
    var inInbox = false
    var proposals: [AppStore.PendingHerdrSleep]?
    var showsRecords = true
    @State private var working: Set<String> = []
    @State private var errors: [String: String] = [:]

    var body: some View {
        let pending = proposals ?? store.pendingHerdrSleepRequests(for: manager)
        let records = showsRecords ? store.herdrSleepRecords(for: manager).filter { !inInbox || $0.fromInbox } : []
        Group {
            if !pending.isEmpty || !records.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(pending) { offer in
                        let sleeping = offer.request.sleeping
                        HStack(alignment: .top, spacing: 10) {
                            icon(sleeping)
                            VStack(alignment: .leading, spacing: 3) {
                                Text(sleeping ? "Put \(offer.names) to sleep?" : "Wake up \(offer.names)?")
                                    .font(.callout.weight(.medium))
                                if let reason = offer.request.reason { Text(verbatim: reason).font(.caption) }
                                if let error = errors[offer.id] { errorText(error) }
                            }
                            Spacer()
                            Button("Dismiss") { store.dismissHerdrSleep(offer, inInbox: inInbox) }
                                .accessibilityHint("Dismiss the suggestion for \(offer.names)")
                            Button(sleeping ? "Put to sleep" : "Wake up") {
                                run(offer.id) {
                                    errors[offer.id] = await store.acceptHerdrSleep(offer, manager: manager, inInbox: inInbox)
                                }
                            }.buttonStyle(.appleProminent).accessibilityHint(offer.names)
                        }.disabled(working.contains(offer.id) || store.applyingSleepOffers[offer.id] != nil)
                    }
                    ForEach(records) { record in
                        HStack(alignment: .top, spacing: 10) {
                            icon(record.sleeping)
                            VStack(alignment: .leading, spacing: 3) {
                                Text(record.sleeping ? "Put \(record.names) to sleep" : "Woke up \(record.names)")
                                    .font(.callout.weight(.medium))
                                if let error = record.error { errorText(error) }
                            }
                            Spacer()
                            Button("Undo") { run(record.id) { await store.undoHerdrSleep(record, inInbox: inInbox) } }
                                .accessibilityHint("Restore the previous sleep state for \(record.names)")
                            Button("Done") { store.doneWithHerdrSleep(record) }
                                .accessibilityHint("Dismiss the confirmation for \(record.names)")
                        }.disabled(working.contains(record.id))
                    }
                }.reviewCard(inInbox: inInbox, tint: manager.colours)
            }
        }.animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: pending.count + records.count)
        .task(id: records.map(\.expiresAt).min()) {
            guard let expiry = records.map(\.expiresAt).min() else { return }
            do { try await Task.sleep(for: .seconds(max(0, expiry.timeIntervalSince(store.now())))) }
            catch { return }
            store.pruneExpiredSleepRecords()
        }
    }

    private func icon(_ sleeping: Bool) -> some View {
        Image(systemName: sleeping ? "moon.zzz" : "sun.max").foregroundStyle(.secondary).accessibilityHidden(true)
    }

    private func errorText(_ text: String) -> some View {
        Text(verbatim: text).font(.caption).foregroundStyle(AppColor.caution).fixedSize(horizontal: false, vertical: true)
    }

    private func run(_ id: String, _ action: @escaping @MainActor () async -> Void) {
        guard working.insert(id).inserted else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "sleep_request_action",
                source: "sleep_request_card",
                reason: "already_working",
                botID: manager.id,
                botName: manager.name
            )
            return
        }
        UIClickDiagnostics.shared.recordUIAction(
            action: "sleep_request_action",
            source: "sleep_request_card",
            botID: manager.id,
            botName: manager.name
        )
        Task { await action(); working.remove(id) }
    }
}

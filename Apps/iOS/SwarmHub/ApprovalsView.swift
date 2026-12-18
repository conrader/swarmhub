import SwiftUI

/// Tool actions an agent is waiting on: allow once, or deny. They expire within a minute on the server.
struct ApprovalsView: View {
    let connection: UUID
    var isActive = true
    @Environment(MobileStore.self) private var store

    var body: some View {
        NavigationStack {
            List {
                if let problem = store.approvalsProblem {
                    Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                }
                if !store.pendingEmailDrafts.isEmpty {
                    Section("Email Drafts") {
                        ForEach(store.pendingEmailDrafts) { draft in
                            PendingEmailDraftCardView(
                                draft: draft,
                                connection: connection,
                                onHideUncertain: {
                                    store.clearUncertainPendingEmailDraft(session: draft.session, message: draft.message)
                                }
                            )
                            .listRowInsets(EdgeInsets(top: 6, leading: 12, bottom: 6, trailing: 12))
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                        }
                    }
                }
                if !store.approvals.isEmpty {
                    Section("Tool Approvals") {
                        ForEach(store.approvals) { approval in
                            ApprovalRowView(
                                approval: approval,
                                formattedArguments: ApprovalText.arguments(approval.arguments),
                                decide: { decision in Task { await store.decide(approval, decision, in: connection) } }
                            )
                            .equatable()
                        }
                    }
                }
            }
            .overlay {
                if store.approvals.isEmpty && store.pendingEmailDrafts.isEmpty && store.approvalsProblem == nil {
                    EmptyDestination(title: "Nothing waiting", symbol: "checkmark.shield", description: "Tool approvals and email drafts waiting for your review show here.")
                }
            }
            .refreshable { await store.refreshApprovals(in: connection) }
            .navigationTitle("Approvals")
            .task(id: isActive) {
                guard isActive else { return }
                // A request expires within a minute: look more often while this tab is open, without duplicating
                // RootView's full refresh storm.
                while !Task.isCancelled {
                    await store.refreshApprovals(in: connection)
                    try? await Task.sleep(for: .seconds(5))
                }
            }
        }
    }
}

private struct ApprovalRowView: View, Equatable {
    let approval: Approvals.Pending
    let formattedArguments: String?
    let decide: (String) -> Void

    nonisolated static func == (lhs: ApprovalRowView, rhs: ApprovalRowView) -> Bool {
        lhs.approval == rhs.approval && lhs.formattedArguments == rhs.formattedArguments
    }

    var body: some View {
        let brand = ChannelBrand.detect(channel: approval.tool, hintText: formattedArguments ?? approval.arguments)
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if brand.isKnownIntegration {
                    ChannelBadge(brand: brand, size: 22)
                }
                Text(approval.tool).font(.headline)
                if brand.isKnownIntegration {
                    ChannelBrandPill(brand: brand)
                }
                Spacer()
                Text(approval.agent).font(.caption).foregroundStyle(.secondary)
            }
            if let arguments = formattedArguments {
                // The whole command, never cut: what is allowed is exactly what was read.
                ScrollView {
                    Text(arguments).font(.system(.footnote, design: .monospaced)).textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 240).fixedSize(horizontal: false, vertical: arguments.count < 400)
            }
            if let cwd = approval.cwd, !cwd.isEmpty {
                Text(cwd).font(.caption2).foregroundStyle(.secondary).lineLimit(1)
            }
            HStack {
                Button("Allow") { decide("approve") }.buttonStyle(.borderedProminent)
                Button("Deny", role: .destructive) { decide("deny") }.buttonStyle(.bordered)
            }
        }
        .padding(.vertical, 4)
    }
}

enum ApprovalText {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var cache: [String: String] = [:]
    nonisolated(unsafe) private static var order: [String] = []
    private static let capacity = 128

    /// The tool's arguments as the agent sent them, pretty-printed when they are JSON (cached per raw input).
    static func arguments(_ raw: String?) -> String? {
        guard let raw, !raw.isEmpty else { return nil }
        if let cached = lock.withLock({ cache[raw] }) { return cached }
        let formatted = format(raw)
        lock.withLock {
            if cache[raw] == nil {
                order.append(raw)
                if order.count > capacity {
                    let evicted = order.removeFirst()
                    cache.removeValue(forKey: evicted)
                }
            }
            cache[raw] = formatted
        }
        return formatted
    }

    private static func format(_ raw: String) -> String {
        guard let object = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) else { return raw }
        if let dictionary = object as? [String: Any], dictionary.count == 1, let command = dictionary["command"] as? String { return command }
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys]) else { return raw }
        return String(decoding: data, as: UTF8.self)
    }
}

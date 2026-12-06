import SwiftUI

/// Tool actions an agent is waiting on: allow once, or deny. They expire within a minute on the server.
struct ApprovalsView: View {
    let connection: UUID
    @EnvironmentObject private var store: MobileStore

    var body: some View {
        NavigationStack {
            List {
                if let problem = store.approvalsProblem {
                    Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                }
                ForEach(store.approvals) { approval in
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text(approval.tool).font(.headline)
                            Spacer()
                            Text(approval.agent).font(.caption).foregroundStyle(.secondary)
                        }
                        if let arguments = ApprovalText.arguments(approval.arguments) {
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
                            Button("Allow") { Task { await store.decide(approval, "approve", in: connection) } }.buttonStyle(.borderedProminent)
                            Button("Deny", role: .destructive) { Task { await store.decide(approval, "deny", in: connection) } }.buttonStyle(.bordered)
                        }
                    }
                    .padding(.vertical, 4)
                }
            }
            .overlay {
                if store.approvals.isEmpty && store.approvalsProblem == nil {
                    EmptyDestination(title: "Nothing waiting", symbol: "checkmark.shield", description: "When an agent asks to run something that needs your yes, it shows here.")
                }
            }
            .refreshable { await store.refresh(in: connection) }
            .navigationTitle("Approvals")
            .task {
                // A request expires within a minute: look more often while this tab is open.
                while !Task.isCancelled {
                    await store.refresh(in: connection)
                    try? await Task.sleep(for: .seconds(5))
                }
            }
        }
    }
}

enum ApprovalText {
    /// The tool's arguments as the agent sent them, pretty-printed when they are JSON.
    static func arguments(_ raw: String?) -> String? {
        guard let raw, !raw.isEmpty else { return nil }
        guard let object = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) else { return raw }
        if let dictionary = object as? [String: Any], dictionary.count == 1, let command = dictionary["command"] as? String { return command }
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys]) else { return raw }
        return String(decoding: data, as: UTF8.self)
    }
}

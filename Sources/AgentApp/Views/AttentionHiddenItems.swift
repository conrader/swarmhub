import SwiftUI

/// "Hidden (n)" in the Needs Attention toolbar: what the person dismissed or hid that is still there, each with Show Again.
struct AttentionHiddenButton: View {
    @EnvironmentObject private var store: AppStore
    let inboxes: [String: WorkspaceApprovalInbox]
    let readings: [String: WorkspaceAttentionReading]
    var controlSize: ControlSize = .small
    @State private var showing = false

    // A hidden reply that recovers publishes on the attention cache.
    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    @ViewBuilder private var content: some View {
        let hidden = store.hiddenAttention(inboxes: inboxes, readings: readings)
        if !hidden.isEmpty {
            Button("Hidden (\(hidden.count))") { showing.toggle() }
                .buttonStyle(.appleSecondary)
                .controlSize(controlSize)
                .help("Items you dismissed or hid that are still waiting")
                .popover(isPresented: $showing, arrowEdge: .bottom) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Hidden").font(.headline).accessibilityAddTraits(.isHeader)
                        ForEach(hidden) { item in
                            HStack(alignment: .firstTextBaseline) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(verbatim: item.place).font(.callout.weight(.medium))
                                    Text(verbatim: item.label).font(.callout).foregroundStyle(.secondary).lineLimit(2)
                                }
                                Spacer(minLength: 12)
                                Button("Show Again") { store.showAgain(item.mark) }
                                    .buttonStyle(.appleSecondary)
                                    .controlSize(.small)
                            }
                        }
                    }.padding().frame(width: 340)
                }
        }
    }
}

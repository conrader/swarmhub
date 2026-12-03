import SwiftUI

/// What a reply asked the app for (a ```swarmhub fence), as one quiet line in plain words under the reply:
/// "Suggested a new bot: Research". The block itself is never drawn; what came of it shows where the person acts on
/// it (the card above the message box, the other bot's chat). Copy original copies the raw block, for a bug report.
struct FoldedBlockLine: View {
    let line: SwarmhubSummary.Line
    private var feedback = CopyFeedback()

    init(line: SwarmhubSummary.Line) { self.line = line }

    var body: some View {
        HStack {
            Label(line.summary, systemImage: line.symbol).lineLimit(1).truncationMode(.tail)
                .accessibilityLabel(line.summary)
            if feedback.copied { Label("Copied", systemImage: "checkmark").fixedSize() }
        }
        .font(.caption).foregroundStyle(.secondary)
        .contextMenu {
            Button("Copy") { feedback.copy(line.summary, announcement: "Copied summary") }
            Button("Copy original") { feedback.copy("```swarmhub\n" + line.block + "\n```", announcement: "Copied original") }
        }
        .onDisappear { feedback.clear() }
    }
}

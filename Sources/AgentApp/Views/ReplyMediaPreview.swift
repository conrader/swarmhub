import SwiftUI

struct ReplyMediaPreview: View {
    let link: ReplyMediaLink
    let messageID: UUID
    let isLocal: Bool
    var inGallery = false
    var expanded = false
    let open: () -> Void

    var body: some View {
        StoreAware { relay in
            ReplyMediaPreviewBody(store: relay.store, link: link, messageID: messageID, isLocal: isLocal, inGallery: inGallery, expanded: expanded, open: open)
        }
    }
}

private struct ReplyMediaPreviewBody: View {
    let store: AppStore
    let link: ReplyMediaLink
    let messageID: UUID
    let isLocal: Bool
    var inGallery = false
    var expanded = false
    let open: () -> Void
    @State private var file: URL?
    @State private var error: String?

    private struct LoadKey: Equatable { let url: URL; let message: UUID; let local: Bool }

    var body: some View {
        Group {
            if let file {
                if ChatMediaKind(filename: link.url.lastPathComponent) == .video {
                    ChatVideo(url: file).frame(maxWidth: expanded ? 900 : 420).frame(height: expanded ? 440 : 208)
                        .accessibilityLabel(link.title)
                } else {
                    let bounds = CGSize(width: expanded ? 1000 : inGallery ? 190 : 420, height: expanded ? 760 : inGallery ? 165 : 300)
                    let picture = PreparedImage(source: .file(file), bounds: bounds, fullResolution: expanded)
                    if expanded { picture }
                    else { Button(action: open) { picture }.buttonStyle(.plain).accessibilityLabel("Preview " + link.title) }
                }
            } else if let error {
                Label(link.url.lastPathComponent + " · " + error, systemImage: "paperclip").font(.caption).foregroundStyle(.secondary)
            } else { ProgressView("Loading preview…").controlSize(.small) }
        }
        .task(id: LoadKey(url: link.url, message: messageID, local: isLocal)) {
            file = nil
            error = nil
            guard isLocal else { error = "Ask the bot to publish this file from its workspace."; return }
            do {
                let cached = try await PublishedMediaCache.shared.localFile(link.url, message: messageID, storeURL: store.fileURL)
                try Task.checkCancellation()
                file = cached
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }
}

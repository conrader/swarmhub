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
    @State private var retry = 0

    private struct LoadKey: Equatable { let url: URL; let message: UUID; let local: Bool; let retry: Int }

    private var kind: ChatMediaKind { ChatMediaKind(filename: link.url.lastPathComponent) ?? .image }
    private var bounds: CGSize {
        if kind == .video { return CGSize(width: expanded ? 900 : 420, height: expanded ? 440 : 236) }
        return CGSize(width: expanded ? 1000 : inGallery ? 190 : 420,
                      height: expanded ? 760 : inGallery ? 165 : 280)
    }

    var body: some View {
        Group {
            if let file, kind == .video {
                ChatVideo(url: file).frame(maxWidth: bounds.width).frame(height: bounds.height)
                    .accessibilityLabel(link.title)
            } else if let file, expanded {
                PreparedImage(source: .file(file), bounds: bounds, fullResolution: true)
            } else if !isLocal, let error {
                Label(link.title + " · " + error, systemImage: "paperclip")
                    .font(.caption).foregroundStyle(.secondary)
            } else {
                ChatMediaSurface(bounds: bounds) {
                    if let file {
                        Button(action: open) {
                            PreparedImage(source: .file(file), bounds: bounds)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Preview " + link.title)
                    } else {
                        ChatMediaStatus(kind: kind, error: error, retry: { retry += 1 })
                    }
                }
            }
        }
        .task(id: LoadKey(url: link.url, message: messageID, local: isLocal, retry: retry)) {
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

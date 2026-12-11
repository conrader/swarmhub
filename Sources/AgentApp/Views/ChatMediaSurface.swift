import CoreGraphics
import SwiftUI

struct ChatMediaSurface<Content: View>: View {
    let bounds: CGSize
    @ViewBuilder let content: () -> Content

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 10)
        content()
            .frame(idealWidth: bounds.width, maxWidth: bounds.width)
            .frame(height: bounds.height)
            .background(AppColor.raised, in: shape)
            .clipShape(shape)
            .overlay { shape.strokeBorder(AppColor.separator, lineWidth: 1).allowsHitTesting(false) }
    }
}

struct ChatMediaStatus: View {
    let kind: ChatMediaKind
    var error: String?
    var retry: (() -> Void)?

    var body: some View {
        VStack(spacing: 6) {
            if let error {
                Image(systemName: kind == .video ? "film" : "photo")
                    .font(.title3)
                    .accessibilityHidden(true)
                Text(error)
                    .font(.caption)
                    .multilineTextAlignment(.center)
                    .lineLimit(3)
                    .help(error)
                if let retry {
                    Button("Retry preview", action: retry).controlSize(.small)
                }
            } else {
                ProgressView().controlSize(.small)
                Text(kind == .video ? "Loading video…" : "Loading image…").font(.caption)
            }
        }
        .foregroundStyle(.secondary)
        .padding(12)
        .accessibilityElement(children: .contain)
    }
}

extension View {
    func chatAttachmentFrame() -> some View {
        let shape = RoundedRectangle(cornerRadius: 11)
        return background(AppColor.raised, in: shape)
            .clipShape(shape)
            .overlay { shape.strokeBorder(AppColor.separator, lineWidth: 1).allowsHitTesting(false) }
    }
}

struct ChatVideoAttachmentCard: View {
    let store: AppStore
    let attachment: ReplyAttachment
    @State private var poster: CGImage?
    @State private var previewLoaded = false
    @State private var details = ChatVideoDetails()
    @State private var size: Int64?
    @State private var source: ChatVideoSource?
    @State private var playback: ChatVideoPlayback?
    @State private var requestingPlayback = false
    @State private var theater = false
    @State private var hovered = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            ChatMediaSurface(bounds: CGSize(width: 420, height: 236)) {
                if let source, let playback, !theater {
                    ChatVideo(source: source, autoplay: true, playback: playback, onMetadata: { details = $0 })
                } else {
                    Button(action: play) {
                        ZStack {
                            posterBackdrop
                            if requestingPlayback {
                                ProgressView().tint(.white).padding(10).background(.black.opacity(0.65), in: Capsule())
                            } else {
                                Label("Play", systemImage: "play.fill")
                                    .font(.callout.weight(.semibold))
                                    .padding(.horizontal, 15).padding(.vertical, 8)
                                    .background(.black.opacity(0.65), in: Capsule())
                                    .overlay { Capsule().strokeBorder(.white.opacity(0.22)) }
                                    .foregroundStyle(.white)
                            }
                        }
                    }
                    .buttonStyle(.plain)
                    .disabled(requestingPlayback || theater)
                    .accessibilityLabel("Play \(attachment.filename)")
                }
            }
            .overlay(alignment: .topTrailing) {
                ChatAttachmentActions(attachment: attachment, store: store, openLabel: "Open Theater",
                                      open: source == nil ? nil : { theater = true })
                    .padding(3)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 8))
                    .padding(7)
                    .opacity(hovered ? 1 : 0)
                    .allowsHitTesting(hovered)
            }
            .overlay(alignment: .bottomLeading) {
                if source == nil || theater {
                    HStack(spacing: 4) {
                        ForEach(metadata, id: \.self) { value in
                            Text(value)
                                .font(.caption2.weight(.semibold).monospacedDigit())
                                .padding(.horizontal, 6).padding(.vertical, 3)
                                .background(.black.opacity(0.66), in: Capsule())
                                .foregroundStyle(.white)
                        }
                    }
                    .padding(8)
                    .allowsHitTesting(false)
                }
            }
            .onHover { hovered = $0 }
            HStack(spacing: 6) {
                Text(attachment.filename).font(.caption.weight(.medium)).lineLimit(1).truncationMode(.middle)
                if source != nil {
                    Text(metadata.joined(separator: " · ")).font(.caption2).foregroundStyle(.secondary)
                }
            }
            .frame(maxWidth: 420, alignment: .leading)
            .help(attachment.filename)
            if let error { Text(error).font(.caption).foregroundStyle(AppColor.caution) }
        }
        .task {
            guard !previewLoaded else { return }
            if attachment.publication != nil {
                async let fileSize = attachment.size(in: store)
                await loadPoster()
                let result = await fileSize
                if !Task.isCancelled { size = result ?? size }
            } else {
                await loadPoster()
            }
            if !Task.isCancelled { previewLoaded = true }
        }
        .task(id: requestingPlayback) {
            guard requestingPlayback else { return }
            defer { requestingPlayback = false }
            do {
                let ready = try await attachment.videoSource(in: store)
                try Task.checkCancellation()
                playback = ChatVideoPlayback()
                source = ready
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
        .onDisappear { playback?.pause() }
        .sheet(isPresented: $theater) {
            if let source, let playback {
                ChatVideoTheater(title: attachment.filename, source: source, playback: playback) {
                    ChatAttachmentActions(attachment: attachment, store: store)
                }
            }
        }
    }

    private var metadata: [String] {
        [attachment.fileExtension.isEmpty ? "Video" : attachment.fileExtension,
         size.map(ReplyAttachment.format(size:)), details.duration, details.resolution].compactMap { $0 }
    }

    private var posterBackdrop: some View {
        GeometryReader { geometry in
            ZStack {
                LinearGradient(colors: [Color(white: 0.19), Color(white: 0.08)],
                               startPoint: .topLeading, endPoint: .bottomTrailing)
                if let poster {
                    Image(decorative: poster, scale: 1).resizable().scaledToFill()
                        .frame(width: geometry.size.width, height: geometry.size.height).clipped()
                } else {
                    Image(systemName: "film")
                        .font(.system(size: 66, weight: .ultraLight))
                        .foregroundStyle(.white.opacity(0.12))
                        .offset(x: 118)
                }
            }
        }
        .accessibilityHidden(true)
    }

    private func play() {
        error = nil
        requestingPlayback = true
    }

    private func loadPoster() async {
        let cache = PublishedMediaCache.shared
        if let (server, client) = attachment.publishedClient(in: store), let item = attachment.publication {
            let storeURL = store.fileURL
            if let file = await cache.cachedFileURL(for: item, storeURL: storeURL, server: server, token: client.token) {
                await loadLocalPoster(file)
                return
            }
            if let videoPoster = try? await cache.videoPoster(
                for: item, maxPixels: 840, storeURL: storeURL, server: server, client: client
            ), !Task.isCancelled {
                if let durationMs = videoPoster.metadata.durationMs {
                    let seconds = durationMs / 1000
                    details.duration = String(format: "%lld:%02lld", seconds / 60, seconds % 60)
                }
                if let width = videoPoster.metadata.width, let height = videoPoster.metadata.height {
                    details.resolution = "\(width) × \(height)"
                }
                let posterKey = PublishedMediaCache.cacheKey(
                    for: item, storeURL: storeURL, server: server, token: client.token, variant: "video-poster-v1-840"
                )
                poster = await PreparedImageCache.shared.image(data: videoPoster.data, cacheKey: posterKey, pixels: 840)
            }
        } else if case .local = attachment.id, let file = try? await attachment.original(in: store) {
            await loadLocalPoster(file)
        }
    }

    private func loadLocalPoster(_ file: URL) async {
        size = ReplyAttachment.size(of: file)
        let preview = await ChatLocalVideoPosters.shared.preview(file)
        guard !Task.isCancelled else { return }
        poster = preview.image
        details = preview.details
    }
}

private struct ChatVideoTheater<Actions: View>: View {
    @Environment(\.dismiss) private var dismiss
    let title: String
    let source: ChatVideoSource
    let playback: ChatVideoPlayback
    @ViewBuilder let actions: () -> Actions

    var body: some View {
        VStack(spacing: 12) {
            HStack {
                Text(title).font(.headline).lineLimit(1)
                Spacer()
                actions()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            ChatVideo(source: source, autoplay: true, playback: playback)
        }
        .padding(16)
        .frame(minWidth: 620, idealWidth: 900, minHeight: 420, idealHeight: 570)
    }
}

/// Web links still play in the transcript, with no asset or network request before the user presses Play.
struct ChatLinkedVideo: View {
    let url: URL
    let title: String
    @State private var playing = false

    var body: some View {
        ChatMediaSurface(bounds: CGSize(width: 420, height: 236)) {
            if playing {
                ChatVideo(url: url, autoplay: true)
            } else {
                Button {
                    playing = true
                } label: {
                    Label("Play", systemImage: "play.fill").padding(.horizontal, 8).padding(.vertical, 3)
                }
                .accessibilityLabel("Play \(title)")
            }
        }
    }
}

import SwiftUI
import UniformTypeIdentifiers

struct ChatPhotoGallery: View {
    let store: AppStore
    let images: [ReplyAttachment]
    @State private var selected: ReplyAttachment?

    var body: some View {
        let columns = ChatAttachmentGroups.columns(for: images.count)
        Group {
            if let image = images.first, columns == 1 {
                ReplyMediaPreview(store: store, attachment: image, inGallery: false) { selected = image }
                    .id(image.id)
            } else if columns > 1 {
                LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 6), count: columns), spacing: 6) {
                    ForEach(images) { image in
                        ReplyMediaPreview(store: store, attachment: image, inGallery: true) { selected = image }
                    }
                }
                .frame(maxWidth: 480)
            }
        }
        .sheet(item: $selected) { image in
            ChatAttachmentLightbox(store: store, images: images, index: images.firstIndex { $0.id == image.id } ?? 0)
        }
    }
}

private struct ReplyMediaPreview: View {
    let store: AppStore
    let attachment: ReplyAttachment
    let inGallery: Bool
    let open: () -> Void
    @State private var file: URL?
    @State private var error: String?
    @State private var retry = 0
    @State private var hovered = false
    @State private var loadedFor: ReplyAttachment.Source?

    private struct LoadRequest: Equatable {
        let attachmentID: ReplyAttachment.Source
        let retry: Int
    }

    private var currentFile: URL? { loadedFor == attachment.id ? file : nil }

    var body: some View {
        Group {
            if inGallery {
                Color.clear
                    .aspectRatio(4 / 3.0, contentMode: .fit)
                    .overlay {
                        GeometryReader { geometry in
                            if geometry.size.width >= 1, geometry.size.height >= 1 {
                                preview(bounds: geometry.size)
                            }
                        }
                    }
            } else if currentFile != nil {
                preview(bounds: CGSize(width: 420, height: 280))
            } else {
                status.frame(maxWidth: 420, minHeight: 128)
            }
        }
        .chatAttachmentFrame()
        .overlay(alignment: .topTrailing) {
            ChatAttachmentActions(attachment: attachment, store: store, copyImage: !inGallery, open: inGallery ? nil : open)
                .id(attachment.id)
                .padding(3)
                .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 8))
                .padding(6)
                .opacity(hovered ? 1 : 0)
                .allowsHitTesting(hovered)
        }
        .onHover { hovered = $0 }
        .task(id: LoadRequest(attachmentID: attachment.id, retry: retry)) {
            if loadedFor != attachment.id {
                file = nil
                error = nil
                loadedFor = attachment.id
            }
            guard file == nil else { return }
            error = nil
            do {
                let url = try await attachment.imagePreview(in: store, maxPixels: inGallery ? 480 : 840)
                try Task.checkCancellation()
                file = url
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
    }

    @ViewBuilder private func preview(bounds: CGSize) -> some View {
        if let file = currentFile {
            Button(action: open) {
                PreparedImage(source: .file(file), bounds: bounds, sizing: inGallery ? .fill : .natural)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Open \(attachment.filename) in Lightbox")
        } else {
            status.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private var status: some View {
        ChatMediaStatus(kind: .image, error: loadedFor == attachment.id ? error : nil, retry: { retry += 1 })
    }
}

struct ChatFileAttachmentCard: View {
    let store: AppStore
    let attachment: ReplyAttachment
    @State private var size: Int64?
    @State private var showing = false
    @State private var revealError: String?

    var body: some View {
        let (icon, tint) = fileStyle
        HStack(spacing: 10) {
            Image(systemName: icon)
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(tint)
                .frame(width: 34, height: 34)
                .background(tint.opacity(0.13), in: RoundedRectangle(cornerRadius: 8))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Button {
                    if case .published = attachment.id, attachment.publication != nil {
                        showing = true
                    } else if case .local = attachment.id {
                        Task {
                            do { try await attachment.revealInFinder(in: store) }
                            catch { revealError = error.localizedDescription }
                        }
                    }
                } label: {
                    Text(attachment.filename)
                        .font(.callout.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .buttonStyle(.plain)
                .help(attachment.filename)
                HStack(spacing: 6) {
                    if !attachment.fileExtension.isEmpty {
                        Text(attachment.fileExtension)
                            .fontWeight(.semibold)
                            .lineLimit(1)
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(AppColor.separator.opacity(0.5), in: Capsule())
                    }
                    if let size { Text(ReplyAttachment.format(size: size)) }
                }
                .font(.caption2)
                .foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            ChatAttachmentActions(attachment: attachment, store: store)
        }
        .padding(8)
        .frame(maxWidth: 420)
        .chatAttachmentFrame()
        .accessibilityElement(children: .contain)
        .task { if size == nil { size = await attachment.size(in: store) } }
        .alert("Could not reveal attachment", isPresented: Binding { revealError != nil } set: { if !$0 { revealError = nil } }) {
            Button("OK", role: .cancel) {}
        } message: { Text(revealError ?? "") }
        .sheet(isPresented: $showing) {
            if case .published(let server, _) = attachment.id, let item = attachment.publication {
                HerdrResultSheet(messageID: attachment.messageID, serverID: server, item: item, preview: nil)
            } else {
                UnavailableReplyAttachmentSheet()
            }
        }
    }

    private var fileStyle: (String, Color) {
        let type = UTType(filenameExtension: attachment.fileExtension.lowercased())
        if type?.conforms(to: .pdf) == true { return ("doc.richtext", .red) }
        if type?.conforms(to: .archive) == true { return ("archivebox", .orange) }
        if type?.conforms(to: .audio) == true { return ("waveform", .purple) }
        if type?.conforms(to: .spreadsheet) == true || attachment.fileExtension == "CSV" { return ("tablecells", .green) }
        if type?.conforms(to: .sourceCode) == true || ["JSON", "MD", "MARKDOWN", "YAML", "YML"].contains(attachment.fileExtension) {
            return ("chevron.left.forwardslash.chevron.right", .indigo)
        }
        return ("doc", .blue)
    }
}

struct UnavailableReplyAttachmentSheet: View {
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(spacing: 12) {
            Text("This attachment is no longer available.")
            Button("Close") { dismiss() }
                .keyboardShortcut(.cancelAction)
        }
        .padding(20)
    }
}

import AppKit
import ImageIO
import SwiftUI
import UniformTypeIdentifiers

/// Thumbnails in a sent bubble; click to preview.
struct AttachmentThumbnails: View {
    let attachments: [ChatAttachment]
    var body: some View {
        StoreAware { relay in
            AttachmentThumbnailsBody(store: relay.store, attachments: attachments)
        }
    }
}

private struct AttachmentThumbnailsBody: View {
    let store: AppStore
    let attachments: [ChatAttachment]
    var body: some View {
        let layout = attachments.contains { $0.kind == .video && !$0.mimeType.hasPrefix("audio/") }
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 6)) : AnyLayout(LibraryFlow(spacing: 6))
        layout {
            ForEach(attachments) { item in
                if item.kind == .video, !item.mimeType.hasPrefix("audio/"), let url = store.attachmentURL(item) {
                    ChatVideo(url: url).frame(maxWidth: 420).frame(height: 208).accessibilityLabel(item.name)
                } else {
                    AttachmentTile(attachment: item, imageBounds: attachments.count == 1
                        ? CGSize(width: 420, height: 260) : CGSize(width: 156, height: 140))
                }
            }
        }
    }
}

struct AttachmentTile: View {
    let attachment: ChatAttachment
    let imageBounds: CGSize
    var remove: (() -> Void)? = nil
    var body: some View {
        StoreAware { relay in
            AttachmentTileBody(store: relay.store, attachment: attachment, imageBounds: imageBounds, remove: remove)
        }
    }
}

private struct AttachmentTileBody: View {
    let store: AppStore
    let attachment: ChatAttachment
    let imageBounds: CGSize
    var remove: (() -> Void)? = nil
    @State private var previewing = false
    var body: some View {
        HStack(alignment: .top, spacing: 2) {
            Button { previewing = true } label: { tile }
                .buttonStyle(.plain).accessibilityLabel("Preview " + attachment.name)
                .help(attachment.summary.map { "\(attachment.name)\n\($0)" } ?? attachment.name)
            if let remove {
                Button(action: remove) { Image(systemName: "xmark.circle.fill").font(.system(size: 13)).padding(3) }
                    .buttonStyle(.plain).foregroundStyle(.secondary)
                    .accessibilityLabel("Remove " + attachment.name).help("Remove")
            }
        }
        .sheet(isPresented: $previewing) {
            ImagePreviewSheet(title: attachment.name, copyText: attachment.kind == .text ? (attachment.text ?? "") : nil) { preview }
        }
    }
    @ViewBuilder private var tile: some View {
        if attachment.kind == .image, let url = store.attachmentURL(attachment) {
            PreparedImage(source: .file(url), bounds: imageBounds)
                .padding(2)
                .background(AppColor.card, in: RoundedRectangle(cornerRadius: 4))
        } else {
            HStack(spacing: 7) {
                Image(systemName: AttachmentPreview.symbol(for: attachment)).foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 1) {
                    Text(attachment.name).font(.caption.weight(.medium)).lineLimit(1)
                    Text(([attachment.documentLabel].compactMap { $0 } + [ByteCountFormatter.string(fromByteCount: Int64(attachment.byteCount), countStyle: .file)]).joined(separator: " · "))
                        .font(.caption2).foregroundStyle(.secondary)
                    if let summary = attachment.summary { Text(summary).font(.caption2).foregroundStyle(.secondary).lineLimit(1) }
                }
            }.padding(.horizontal, 10).padding(.vertical, 7).frame(maxWidth: 220, alignment: .leading)
                .background(AppColor.card, in: RoundedRectangle(cornerRadius: 9)).overlay(RoundedRectangle(cornerRadius: 9).stroke(AppColor.separator, lineWidth: 0.5))
        }
    }
    @ViewBuilder private var preview: some View {
        if attachment.kind == .image, let url = store.attachmentURL(attachment) {
            PreparedImage(source: .file(url), bounds: CGSize(width: 1000, height: 760), fullResolution: true)
        } else if attachment.kind == .video, let url = store.attachmentURL(attachment) {
            ChatVideo(url: url).frame(width: 640, height: 360)
        } else {
            let shown = AttachmentPreview.capped(attachment.text ?? "")
            VStack(alignment: .leading, spacing: 8) {
                if let note = shown.note {
                    Text(note).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                }
                SelectableTextContainer(text: shown.text, monospaced: true)
            }.frame(minWidth: 520, idealWidth: 720, minHeight: 380, idealHeight: 520)
        }
    }
}

/// P19: document chips and the text preview (the full text is still what is sent).
enum AttachmentPreview {
    static let maxPreviewCharacters = 20_000
    static func symbol(for attachment: ChatAttachment) -> String {
        if attachment.mimeType.hasPrefix("audio/") { return "waveform" }
        if attachment.kind == .video { return "film" }
        return attachment.kind == .image || attachment.mimeType.hasPrefix("image/") ? "photo" : DocumentKind(mimeType: attachment.mimeType) != nil ? "doc.richtext" : "doc.text"
    }
    static func capped(_ text: String) -> (text: String, note: String?) {
        let count = text.count
        guard count > maxPreviewCharacters else { return (text, nil) }
        return (String(text.prefix(maxPreviewCharacters)), "Showing the first 20,000 of \(count.formatted(.number.locale(Locale(identifier: "en_US")))) characters.")
    }
}

struct ImagePreviewSheet<Content: View>: View {
    let title: String
    var copyText: String? = nil
    @ViewBuilder let content: () -> Content
    @Environment(\.dismiss) private var dismiss
    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(title).font(.headline).lineLimit(1)
                Spacer()
                if let copyText {
                    CopyButton(text: copyText, subject: title, iconOnly: false)
                }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }.padding(12)
            Divider()
            content().padding(14)
        }.background(AppColor.panel)
    }
}

/// Cmd+V in the composer: files and images on the pasteboard become attachments; text pastes normally.
enum PasteboardAttachments {
    struct Image { let data: Data; let name: String }
    enum Item { case files([URL]), images([Image]) }

    static func item(from pasteboard: NSPasteboard = .general) -> Item? {
        let urls = pasteboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
        return item(files: urls, items: pasteboard.pasteboardItems ?? [])
    }

    static func item(files: [URL], items: [NSPasteboardItem]) -> Item? {
        if !files.isEmpty { return .files(files) }
        let images = items.compactMap(image(from:))
        return images.isEmpty ? nil : .images(images)
    }

    private static func image(from item: NSPasteboardItem) -> Image? {
        // An image may also carry a text caption or source URL. Pick one image representation per item.
        for type in [UTType.png, .jpeg, .gif, .webP, .heic, .heif] {
            if let data = item.data(forType: NSPasteboard.PasteboardType(type.identifier)),
               let ext = type.preferredFilenameExtension {
                return Image(data: data, name: "Pasted image." + ext)
            }
        }
        if let tiff = item.data(forType: .tiff) {
            if let png = NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]) {
                return Image(data: png, name: "Pasted image.png")
            }
            return isReadableImage(tiff) ? Image(data: tiff, name: "Pasted image.tiff") : nil
        }
        return nil
    }

    private static func isReadableImage(_ data: Data) -> Bool {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              CGImageSourceGetType(source) != nil else { return false }
        let count = CGImageSourceGetCount(source)
        guard count > 0 else { return false }
        let rawIndex = CGImageSourceGetPrimaryImageIndex(source)
        let index = (0..<count).contains(rawIndex) ? rawIndex : 0
        let properties = CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any] ?? [:]
        let width = properties[kCGImagePropertyPixelWidth] as? Int ?? 0
        let height = properties[kCGImagePropertyPixelHeight] as? Int ?? 0
        return width > 0 && height > 0
    }
}

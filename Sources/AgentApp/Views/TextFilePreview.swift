import AppKit
import Foundation
import SwiftUI
import UniformTypeIdentifiers

struct TextFilePreviewContent: Equatable, Sendable {
    let text: String
    let isTruncated: Bool
    let totalByteCount: Int64
    let displayedByteCount: Int

    var truncationNote: String? {
        guard isTruncated else { return nil }
        let shown = ByteCountFormatter.string(fromByteCount: Int64(displayedByteCount), countStyle: .file)
        let total = ByteCountFormatter.string(fromByteCount: totalByteCount, countStyle: .file)
        return "Showing the first \(shown) of \(total). Save a copy or open in your default app to view the full file."
    }
}

enum TextFilePreviewState: Equatable, Sendable {
    case pending
    case text(TextFilePreviewContent)
    case nonText
}

/// Classifies and safely reads text-based files for native selectable/copyable previewing.
/// Binary, media, PDF, archive, and rich document formats return `nil` so callers fall back to QuickLook.
enum TextFilePreview {
    static let defaultMaxBytes = 1_048_576

    /// Checked before UTType exclusions so extensions like `.ts` (which macOS maps to MPEG-2 video)
    /// still preview as text when their bytes are valid text.
    private static let knownTextExtensions: Set<String> = [
        "txt", "text", "md", "markdown", "mdown", "mkd",
        "json", "jsonl", "ndjson", "jsonc", "json5",
        "yaml", "yml", "toml", "csv", "tsv", "log",
        "xml", "html", "htm", "xhtml", "css", "scss", "sass", "less",
        "ini", "cfg", "conf", "config", "env", "properties", "plist",
        "sh", "bash", "zsh", "fish", "ksh", "csh", "ps1", "bat", "cmd",
        "swift", "rs", "py", "pyi", "rb", "go",
        "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx",
        "java", "kt", "kts", "scala", "groovy",
        "c", "h", "cc", "cpp", "cxx", "hh", "hpp", "hxx", "m", "mm",
        "cs", "fs", "fsx", "php", "pl", "pm", "lua", "r",
        "zig", "nim", "ex", "exs", "erl", "hrl", "hs", "ml", "mli", "clj", "cljs", "edn", "dart",
        "vue", "svelte", "astro",
        "sql", "graphql", "gql", "proto",
        "tf", "tfvars", "hcl", "nix",
        "dockerfile", "makefile", "mk", "cmake", "gradle",
        "diff", "patch", "tex", "bib", "rst", "adoc", "org", "lock",
        "gitignore", "gitattributes", "editorconfig", "npmrc", "yarnrc", "eslintrc", "prettierrc", "babelrc",
    ]

    private static let excludedExtensions: Set<String> = [
        "pdf", "rtf", "rtfd", "doc", "docx", "xls", "xlsx", "xlsm", "ppt", "pptx",
        "pages", "numbers", "key", "odt", "ods", "odp", "epub",
        "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar",
        "dmg", "pkg", "app", "ipa", "apk", "wasm",
        "o", "a", "dylib", "so", "dll", "exe", "bin", "class", "pyc",
        "sqlite", "sqlite3", "db",
        "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "tif", "tiff", "bmp", "ico", "icns", "psd", "ai", "svg",
        "mp3", "mp4", "mov", "m4a", "m4v", "wav", "aiff", "flac", "ogg", "webm", "avi", "mkv",
        "ttf", "otf", "woff", "woff2",
    ]

    private static let excludedUTTypes: [UTType] = [
        .image, .audiovisualContent, .pdf, .rtf, .rtfd, .flatRTFD, .webArchive,
        .archive, .diskImage, .package, .bundle, .application, .executable,
        .font, .presentation, .spreadsheet, .database,
    ]

    private static let binarySignatures: [[UInt8]] = [
        Array("%PDF-".utf8),
        Array("bplist00".utf8),
        [0x50, 0x4B, 0x03, 0x04], // ZIP / OOXML / JAR
        [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A], // PNG
        [0xFF, 0xD8, 0xFF], // JPEG
        [0x7F, 0x45, 0x4C, 0x46], // ELF
        [0xCF, 0xFA, 0xED, 0xFE], // Mach-O 64 LE
        [0xFE, 0xED, 0xFA, 0xCF], // Mach-O 64 BE
        [0xCE, 0xFA, 0xED, 0xFE], // Mach-O 32 LE
        [0xCA, 0xFE, 0xBA, 0xBE], // Mach-O universal / Java class
    ]

    static func isExcludedByType(filename: String) -> Bool {
        let ext = (filename as NSString).pathExtension.lowercased()
        guard !ext.isEmpty else { return false }
        if knownTextExtensions.contains(ext) { return false }
        if excludedExtensions.contains(ext) { return true }
        if let type = UTType(filenameExtension: ext) {
            if type.conforms(to: .plainText) || type.conforms(to: .sourceCode) || type.conforms(to: .json)
                || type.conforms(to: .xml) || type.conforms(to: .yaml) {
                return false
            }
            if excludedUTTypes.contains(where: { type.conforms(to: $0) }) {
                return true
            }
        }
        return false
    }

    static func load(from url: URL, filename: String? = nil, maxBytes: Int = defaultMaxBytes) -> TextFilePreviewContent? {
        let name = filename ?? url.lastPathComponent
        guard maxBytes > 0, !isExcludedByType(filename: name) else { return nil }
        let resolved = url.resolvingSymlinksInPath()
        guard let values = try? resolved.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey]),
              values.isRegularFile == true else { return nil }
        guard let handle = try? FileHandle(forReadingFrom: resolved) else { return nil }
        defer { try? handle.close() }

        let targetCount = maxBytes < Int.max ? maxBytes + 1 : Int.max
        var data = Data()
        while data.count < targetCount {
            let remaining = targetCount - data.count
            do {
                guard let chunk = try handle.read(upToCount: remaining), !chunk.isEmpty else { break }
                data.append(chunk)
            } catch {
                return nil
            }
        }

        let isTruncated = data.count > maxBytes
        let bounded = isTruncated ? Data(data.prefix(maxBytes)) : data
        let reportedSize = values.fileSize.map(Int64.init) ?? Int64(data.count)
        let totalBytes = max(reportedSize, Int64(data.count))
        return decode(bounded, filename: name, totalByteCount: totalBytes, isTruncated: isTruncated)
    }

    static func decode(
        _ data: Data,
        filename: String,
        totalByteCount: Int64? = nil,
        isTruncated: Bool = false
    ) -> TextFilePreviewContent? {
        guard !isExcludedByType(filename: filename) else { return nil }
        let total = max(totalByteCount ?? Int64(data.count), Int64(data.count))
        if data.isEmpty {
            return TextFilePreviewContent(text: "", isTruncated: isTruncated, totalByteCount: total, displayedByteCount: 0)
        }
        if binarySignatures.contains(where: { data.starts(with: $0) }) {
            return nil
        }

        if data.starts(with: [0xFF, 0xFE]) || data.starts(with: [0xFE, 0xFF]) {
            return decodeUTF16WithBOM(data, totalByteCount: total, isTruncated: isTruncated)
        }

        guard !data.contains(0) else { return nil }

        let decoded: (text: String, byteCount: Int)?
        if isTruncated {
            decoded = decodeUTF8TrimmingBoundary(data)
        } else if let text = String(data: data, encoding: .utf8) {
            decoded = (text, data.count)
        } else {
            decoded = nil
        }
        guard var (text, byteCount) = decoded else { return nil }
        if text.hasPrefix("\u{FEFF}") { text.removeFirst() }
        guard !containsBinaryControlScalars(text) else { return nil }
        return TextFilePreviewContent(
            text: text,
            isTruncated: isTruncated,
            totalByteCount: total,
            displayedByteCount: byteCount
        )
    }

    private static func decodeUTF8TrimmingBoundary(_ data: Data) -> (String, Int)? {
        let maxTrim = min(3, data.count)
        for trim in 0...maxTrim {
            let count = data.count - trim
            guard count > 0 else { break }
            let slice = data.prefix(count)
            if let text = String(data: slice, encoding: .utf8) {
                return (text, count)
            }
        }
        return nil
    }

    private static func decodeUTF16WithBOM(_ data: Data, totalByteCount: Int64, isTruncated: Bool) -> TextFilePreviewContent? {
        guard data.count >= 2 else { return nil }
        let start = data.startIndex
        let isLittleEndian = data[start] == 0xFF && data[data.index(after: start)] == 0xFE
        var count = isTruncated ? (data.count - (data.count % 2)) : data.count
        guard count >= 2, count % 2 == 0 else { return nil }
        var slice = data.prefix(count)
        if isTruncated, count >= 4 {
            let b0Index = slice.index(slice.endIndex, offsetBy: -2)
            let b1Index = slice.index(before: slice.endIndex)
            let b0 = slice[b0Index]
            let b1 = slice[b1Index]
            let lastUnit: UInt16 = isLittleEndian ? (UInt16(b0) | (UInt16(b1) << 8)) : ((UInt16(b0) << 8) | UInt16(b1))
            if (0xD800...0xDBFF).contains(lastUnit) {
                count -= 2
                slice = data.prefix(count)
            }
        }
        guard var text = String(data: slice, encoding: .utf16) else { return nil }
        if text.hasPrefix("\u{FEFF}") { text.removeFirst() }
        guard !containsBinaryControlScalars(text) else { return nil }
        return TextFilePreviewContent(
            text: text,
            isTruncated: isTruncated,
            totalByteCount: totalByteCount,
            displayedByteCount: count
        )
    }

    private static func containsBinaryControlScalars(_ text: String) -> Bool {
        for scalar in text.unicodeScalars {
            let v = scalar.value
            if v < 0x20, v != 0x09, v != 0x0A, v != 0x0C, v != 0x0D, v != 0x1B {
                return true
            }
        }
        return false
    }
}

/// Read-only `NSTextView` subclass for file previews: full native selection (drag, double/triple-click,
/// Cmd+A, Cmd+C, Cmd+F find bar, right-click Copy) without allowing accidental edits.
@MainActor
final class PreviewTextView: NSTextView {
    var writeClipboard: @MainActor (NSPasteboardItem) -> Bool = { ChatClipboard.write($0, to: .general) }

    var selectedText: String {
        let full = string as NSString
        return selectedRanges.compactMap { value -> String? in
            let range = value.rangeValue
            guard range.length > 0, NSMaxRange(range) <= full.length else { return nil }
            return full.substring(with: range)
        }.joined(separator: "\n")
    }

    override func copy(_ sender: Any?) {
        let text = selectedText
        guard !text.isEmpty, let item = ChatClipboard.item(text) else { return }
        _ = writeClipboard(item)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask).subtracting(.capsLock)
        guard flags == .command, let key = event.charactersIgnoringModifiers?.lowercased() else {
            return super.performKeyEquivalent(with: event)
        }
        let responder = window?.firstResponder
        let isOwnResponder = responder === self
        let otherTextFocused = (responder is NSText || responder is NSTextInputClient) && !isOwnResponder
        guard !otherTextFocused else { return super.performKeyEquivalent(with: event) }

        switch key {
        case "c" where selectedRange().length > 0:
            copy(nil)
            return true
        case "a":
            if !isOwnResponder { _ = window?.makeFirstResponder(self) }
            selectAll(nil)
            return true
        case "f" where usesFindBar:
            if !isOwnResponder { _ = window?.makeFirstResponder(self) }
            let item = NSMenuItem()
            item.tag = Int(NSTextFinder.Action.showFindInterface.rawValue)
            performTextFinderAction(item)
            return true
        default:
            return super.performKeyEquivalent(with: event)
        }
    }
}

@MainActor
private final class PreviewScrollView: NSScrollView {
    override func layout() {
        super.layout()
        guard let textView = documentView as? NSTextView else { return }
        let viewport = contentSize
        guard viewport.width > 0, viewport.height > 0 else { return }
        if abs(textView.minSize.height - viewport.height) > 0.5 {
            textView.minSize = NSSize(width: 0, height: viewport.height)
        }
        if abs(textView.frame.width - viewport.width) > 0.5 || textView.frame.height < viewport.height {
            textView.setFrameSize(NSSize(width: viewport.width, height: max(textView.frame.height, viewport.height)))
            textView.textContainer?.containerSize = NSSize(
                width: max(viewport.width - textView.textContainerInset.width * 2, 1),
                height: .greatestFiniteMagnitude
            )
        }
    }
}

@MainActor
struct SelectableTextView: NSViewRepresentable {
    let text: String
    var monospaced: Bool = true
    var fontSize: CGFloat = 12.5
    @Environment(\.writeChatClipboard) private var writeClipboard

    final class Coordinator {
        var lastText: String
        var lastMonospaced: Bool
        var lastFontSize: CGFloat

        init(text: String, monospaced: Bool, fontSize: CGFloat) {
            self.lastText = text
            self.lastMonospaced = monospaced
            self.lastFontSize = fontSize
        }
    }

    static func resolvedFont(monospaced: Bool, fontSize: CGFloat) -> NSFont {
        monospaced ? .monospacedSystemFont(ofSize: fontSize, weight: .regular) : .systemFont(ofSize: fontSize)
    }

    static func makeScrollView(
        text: String,
        monospaced: Bool = true,
        fontSize: CGFloat = 12.5,
        writeClipboard: @escaping @MainActor (NSPasteboardItem) -> Bool = { ChatClipboard.write($0, to: .general) }
    ) -> NSScrollView {
        let initialSize = NSSize(width: 480, height: 320)
        let scrollView = PreviewScrollView(frame: NSRect(origin: .zero, size: initialSize))
        scrollView.hasVerticalScroller = true
        scrollView.hasHorizontalScroller = false
        scrollView.autohidesScrollers = true
        scrollView.borderType = .noBorder
        scrollView.drawsBackground = true
        scrollView.backgroundColor = .textBackgroundColor

        let storage = NSTextStorage()
        let layoutManager = NSLayoutManager()
        storage.addLayoutManager(layoutManager)
        let container = NSTextContainer(size: NSSize(width: initialSize.width, height: CGFloat.greatestFiniteMagnitude))
        container.widthTracksTextView = true
        layoutManager.addTextContainer(container)

        let textView = PreviewTextView(frame: NSRect(origin: .zero, size: initialSize), textContainer: container)
        let font = resolvedFont(monospaced: monospaced, fontSize: fontSize)
        textView.minSize = NSSize(width: 0, height: initialSize.height)
        textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.autoresizingMask = [.width]
        textView.isEditable = false
        textView.isSelectable = true
        textView.isRichText = false
        textView.importsGraphics = false
        textView.allowsUndo = false
        textView.isAutomaticQuoteSubstitutionEnabled = false
        textView.isAutomaticDashSubstitutionEnabled = false
        textView.isAutomaticTextReplacementEnabled = false
        textView.isAutomaticSpellingCorrectionEnabled = false
        textView.isAutomaticLinkDetectionEnabled = false
        textView.usesFindBar = true
        textView.isIncrementalSearchingEnabled = true
        textView.drawsBackground = true
        textView.backgroundColor = .textBackgroundColor
        textView.textColor = .labelColor
        textView.font = font
        textView.typingAttributes = [.font: font, .foregroundColor: NSColor.labelColor]
        textView.textContainerInset = NSSize(width: 12, height: 12)
        textView.writeClipboard = writeClipboard
        textView.string = text

        scrollView.documentView = textView
        return scrollView
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(text: text, monospaced: monospaced, fontSize: fontSize)
    }

    func makeNSView(context: Context) -> NSScrollView {
        Self.makeScrollView(text: text, monospaced: monospaced, fontSize: fontSize, writeClipboard: writeClipboard)
    }

    func updateNSView(_ scrollView: NSScrollView, context: Context) {
        guard let textView = scrollView.documentView as? PreviewTextView else { return }
        textView.writeClipboard = writeClipboard
        let fontChanged = context.coordinator.lastMonospaced != monospaced || context.coordinator.lastFontSize != fontSize
        if fontChanged {
            let font = Self.resolvedFont(monospaced: monospaced, fontSize: fontSize)
            textView.font = font
            textView.typingAttributes = [.font: font, .foregroundColor: NSColor.labelColor]
            context.coordinator.lastMonospaced = monospaced
            context.coordinator.lastFontSize = fontSize
        }
        if context.coordinator.lastText != text {
            textView.string = text
            textView.scrollToBeginningOfDocument(nil)
            context.coordinator.lastText = text
        }
    }
}

struct SelectableTextContainer: View {
    let text: String
    var monospaced: Bool = true
    var fontSize: CGFloat = 12.5

    var body: some View {
        SelectableTextView(text: text, monospaced: monospaced, fontSize: fontSize)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
            .overlay {
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .strokeBorder(AppColor.separator, lineWidth: 1)
                    .allowsHitTesting(false)
            }
    }
}

struct TextFilePreviewBody: View {
    let content: TextFilePreviewContent

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let note = content.truncationNote {
                Label(note, systemImage: "info.circle")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            SelectableTextContainer(text: content.text, monospaced: true)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

struct LocalTextFilePreviewItem: Identifiable {
    let id = UUID()
    let title: String
    let fileURL: URL
    let folderKey: String
    let content: TextFilePreviewContent
}

struct LocalTextFilePreviewSheet: View {
    @Environment(\.dismiss) private var dismiss
    let item: LocalTextFilePreviewItem
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(item.title).font(.headline).lineLimit(1)
                Spacer()
                CopyButton(text: item.content.text, subject: item.title, iconOnly: false)
                if PublishedFileOpening.canOpenExternally(filename: item.title) {
                    Button("Open in Default App") { openExternally() }
                        .help("Opens a copy of \(item.title) in the app macOS uses for this kind of file")
                }
                Button("Save a copy…") { save() }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            if let error {
                Text(error).foregroundStyle(AppColor.caution).textSelection(.enabled)
            }
            TextFilePreviewBody(content: item.content)
        }
        .padding()
        .frame(minWidth: 520, idealWidth: 720, minHeight: 380, idealHeight: 540)
    }

    private func openExternally() {
        self.error = nil
        do {
            ExternalLink.open(try PublishedFileOpening.keptCopy(of: item.fileURL, folder: item.folderKey, filename: item.title))
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func save() {
        self.error = nil
        let panel = NSSavePanel()
        let suggested = (item.title as NSString).lastPathComponent
        panel.nameFieldStringValue = suggested.isEmpty || suggested.hasPrefix(".") || suggested == "/" ? item.fileURL.lastPathComponent : suggested
        guard panel.runModal() == .OK, let destinationURL = panel.url else { return }
        let sourceURL = item.fileURL
        Task { @MainActor in
            do {
                try await Task.detached(priority: .userInitiated) {
                    try Data(contentsOf: sourceURL, options: .mappedIfSafe).write(to: destinationURL, options: .atomic)
                }.value
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

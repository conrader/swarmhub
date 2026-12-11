import AppKit
import Foundation
import PDFKit
import UniformTypeIdentifiers

/// Documents read on the Mac: a document's text goes out as ordinary text.
enum DocumentKind: String, Sendable, CaseIterable {
    case pdf, rtf, doc, docx, xlsx, pptx, csv, tsv
    var mimeType: String {
        switch self {
        case .pdf: "application/pdf"
        case .rtf: "application/rtf"
        case .doc: "application/msword"
        case .docx: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        case .xlsx: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        case .pptx: "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        case .csv: "text/csv"
        case .tsv: "text/tab-separated-values"
        }
    }
    var label: String { rawValue.uppercased() }
    init?(mimeType: String) {
        guard let kind = Self.allCases.first(where: { $0.mimeType == mimeType }) else { return nil }
        self = kind
    }

    static let officeContentTypes = ["doc", "docx", "xlsx", "xlsm", "pptx", "csv", "tsv"].compactMap {
        UTType(filenameExtension: $0)
    }

    /// Recognize document extensions and misnamed PDFs. Small CSV/TSV files retain plain-text intake.
    static func detect(_ url: URL) -> DocumentKind? {
        let type = UTType(filenameExtension: url.pathExtension)
        if type?.conforms(to: .pdf) == true { return .pdf }
        if type?.conforms(to: .rtf) == true { return .rtf }
        let ext = url.pathExtension.lowercased()
        switch ext {
        case "doc": return .doc
        case "docx": return .docx
        case "xlsx", "xlsm": return .xlsx
        case "pptx": return .pptx
        case "csv", "tsv":
            if let size = (try? url.resourceValues(forKeys: [.fileSizeKey]))?.fileSize,
               size > AttachmentEncoder.maxTextBytes { return ext == "tsv" ? .tsv : .csv }
        default: break
        }
        guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? handle.close() }
        let head = (try? handle.read(upToCount: 1024)) ?? Data()
        return head.range(of: Data("%PDF-".utf8)) != nil ? .pdf : nil
    }
}

/// Limits of the document branch; constants by default, smaller in tests.
struct DocumentLimits: Sendable {
    var sourceBytes = 50 * 1024 * 1024
    var textCharacters = 120_000
    var pages = 100
    var ocrPages = 20
    var pageImages = 4
    var pageImageBytes = 700 * 1024
    static let standard = DocumentLimits()
}

/// What the reader hands back: Sendable values only (no PDFKit objects leave the reader).
struct DocumentExtraction: Sendable {
    struct PageImage: Sendable { let page: Int; let jpeg: Data }
    var kind: DocumentKind
    var text = ""
    var summary = ""
    var pageCount: Int?
    var pagesRead = 0
    var textPages = 0
    var ocrPages = 0
    var ocrAttempts = 0
    var ocrSkipped = 0
    var images: [PageImage] = []
    var imagesSkipped = 0
    var copyRestricted = false
    var polishOCR: Bool?
    var truncated = false
    var characterCount: Int { text.count }
}

enum AttachmentDocumentReader {
    /// Called before each page with its zero-based index; tests use it to cancel or to see the thread.
    typealias PageHook = @Sendable (Int) throws -> Void

    static func read(_ url: URL, kind: DocumentKind, name: String, limits: DocumentLimits = .standard, pageHook: PageHook? = nil) throws -> DocumentExtraction {
        try Task.checkCancellation()
        switch kind {
        case .pdf: return try readPDF(url, name: name, limits: limits, pageHook: pageHook)
        case .xlsx, .pptx: return try readOffice(url, kind: kind, name: name, limits: limits, pageHook: pageHook)
        case .csv, .tsv: return try readDelimitedText(url, kind: kind, name: name, limits: limits)
        default: return try readText(url, kind: kind, name: name, limits: limits)
        }
    }

    // MARK: PDF

    private static func readPDF(_ url: URL, name: String, limits: DocumentLimits, pageHook: PageHook?) throws -> DocumentExtraction {
        guard let document = PDFDocument(url: url) else { throw AttachmentError.unreadable(name) }
        // PDFKit tries the empty password itself, so owner-password-only files arrive unlocked.
        guard !document.isLocked else { throw AttachmentError.locked(name) }
        var result = DocumentExtraction(kind: .pdf, pageCount: document.pageCount)
        // `allowsCopying` is advisory: the user chose this file, so it is read anyway and the summary says so.
        result.copyRestricted = !document.allowsCopying
        let marker = "[truncated: pages 1–%d of \(document.pageCount)]"
        let budget = limits.textCharacters - marker.count - 8
        var body = ""; var bodyCount = 0
        for index in 0..<document.pageCount {
            guard index < limits.pages else { result.truncated = true; break }
            try Task.checkCancellation(); try pageHook?(index)
            guard let pageText = try autoreleasepool(invoking: { try pageText(document, index: index, limits: limits, result: &result) }) else { continue }
            let block = (body.isEmpty ? "" : "\n\n") + "--- page \(index + 1) ---\n" + pageText
            if bodyCount + block.count > budget {
                result.truncated = true
                if index == 0 {
                    body = cut(block, to: budget); bodyCount = body.count; result.pagesRead = 1
                }
                break
            }
            body += block; bodyCount += block.count; result.pagesRead = index + 1
        }
        if result.truncated { body += "\n\n" + String(format: marker, result.pagesRead) }
        if result.textPages == 0 && result.ocrPages == 0 && result.images.isEmpty {
            throw result.copyRestricted ? AttachmentError.copyRestricted(name) : AttachmentError.noText(name)
        }
        result.summary = pdfSummary(result)
        result.text = result.summary + "\n\n" + body
        return result
    }

    /// The page's own text, or OCR text, or a page image (then a note in place of the text); nil skips the page.
    private static func pageText(_ document: PDFDocument, index: Int, limits: DocumentLimits, result: inout DocumentExtraction) throws -> String? {
        guard let page = document.page(at: index) else { return nil }
        let own = page.string ?? ""
        if !isTextless(own) { result.textPages += 1; return own.trimmingCharacters(in: .whitespacesAndNewlines) }
        guard let pageRef = page.pageRef else { return "[no readable text on this page]" }
        if result.ocrAttempts < limits.ocrPages {
            result.ocrAttempts += 1
            let ocr = PageOCR.recognize(pageRef)
            result.polishOCR = ocr.polish
            if nonWhitespaceCount(ocr.text) >= 16 { result.ocrPages += 1; return ocr.text }
        } else { result.ocrSkipped += 1 }
        guard result.images.count < limits.pageImages else { result.imagesSkipped += 1; return "[no readable text on this page]" }
        guard let jpeg = PageOCR.pageJPEG(pageRef, maxBytes: limits.pageImageBytes) else { result.imagesSkipped += 1; return "[no readable text on this page]" }
        result.images.append(.init(page: index + 1, jpeg: jpeg))
        return "[page sent as an image]"
    }

    /// Textless: fewer than 16 non-whitespace characters, or over 30% U+FFFD or control characters.
    /// A wrong-but-valid text layer is not caught.
    static func isTextless(_ text: String) -> Bool {
        let scalars = text.unicodeScalars.filter { !CharacterSet.whitespacesAndNewlines.contains($0) }
        guard scalars.count >= 16 else { return true }
        let bad = scalars.filter { $0.value == 0xFFFD || CharacterSet.controlCharacters.contains($0) }.count
        return Double(bad) > Double(scalars.count) * 0.3
    }

    static func nonWhitespaceCount(_ text: String) -> Int { text.unicodeScalars.filter { !CharacterSet.whitespacesAndNewlines.contains($0) }.count }

    /// Cuts at the last line break within `limit` characters, else at `limit`.
    static func cut(_ text: String, to limit: Int) -> String {
        let prefix = text.prefix(limit)
        guard let newline = prefix.lastIndex(of: "\n"), newline > prefix.startIndex else { return String(prefix) }
        return String(prefix[..<newline])
    }

    static func pdfSummary(_ result: DocumentExtraction) -> String {
        let pages = result.pageCount ?? 0
        var parts = ["PDF: \(pages == 1 ? "1 page" : "\(pages) pages")"]
        if result.textPages > 0 { parts.append("text extracted") }
        if result.ocrPages > 0 {
            parts.append("\(result.ocrPages == 1 ? "1 page" : "\(result.ocrPages) pages") read by OCR" + (result.polishOCR == false ? " (no Polish model, accents may be wrong)" : ""))
        }
        if result.ocrSkipped > 0 { parts.append("OCR limit reached, \(result.ocrSkipped) more scanned \(result.ocrSkipped == 1 ? "page" : "pages")") }
        if !result.images.isEmpty { parts.append("\(result.images.count == 1 ? "1 page" : "\(result.images.count) pages") sent as images") }
        if result.imagesSkipped > 0 { parts.append("\(result.imagesSkipped) unreadable \(result.imagesSkipped == 1 ? "page" : "pages") not sent") }
        if result.truncated { parts.append("truncated at page \(result.pagesRead) of \(pages)") }
        return parts.joined(separator: ", ") + (result.copyRestricted ? " (copy-restricted file)" : "")
    }

    // MARK: RTF, DOC, DOCX

    /// Plain text only (`.string`), through an explicit document type; never HTML, web archives or RTFD.
    private static func readText(_ url: URL, kind: DocumentKind, name: String, limits: DocumentLimits) throws -> DocumentExtraction {
        let type: NSAttributedString.DocumentType = switch kind {
        case .rtf: .rtf
        case .doc: .docFormat
        default: .officeOpenXML
        }
        guard let attributed = try? NSAttributedString(url: url, options: [.documentType: type], documentAttributes: nil) else { throw AttachmentError.unreadable(name) }
        var text = attributed.string.trimmingCharacters(in: .whitespacesAndNewlines)
        guard nonWhitespaceCount(text) > 0 else { throw AttachmentError.noText(name) }
        var result = DocumentExtraction(kind: kind)
        if text.count > limits.textCharacters {
            text = cut(text, to: limits.textCharacters - 64) + "\n\n[truncated: first \(limits.textCharacters) characters]"
            result.truncated = true
        }
        result.summary = "\(kind.label): text extracted" + (result.truncated ? ", truncated at \(limits.textCharacters) characters" : "")
        result.text = result.summary + "\n\n" + text
        return result
    }
}

extension AttachmentDocumentReader {
    private static let textLimitMarker = "[truncated: text limit reached]"
    private static let archiveLimitMarker = "[truncated: archive processing limit reached]"

    private static func readDelimitedText(_ url: URL, kind: DocumentKind, name: String, limits: DocumentLimits) throws -> DocumentExtraction {
        guard let handle = try? FileHandle(forReadingFrom: url) else { throw AttachmentError.unreadable(name) }
        defer { try? handle.close() }
        var data = Data()
        while let chunk = try readAttachmentBytes(handle, count: 256 * 1024, name: name), !chunk.isEmpty {
            try Task.checkCancellation()
            guard chunk.count <= limits.sourceBytes - data.count else {
                let cap = limits.sourceBytes
                throw AttachmentError.tooLarge(name, cap % 1_048_576 == 0 ? "\(cap / 1_048_576) MB" : "\(cap) bytes")
            }
            data.append(chunk)
        }
        let text: String?
        if data.starts(with: [0xFF, 0xFE]) || data.starts(with: [0xFE, 0xFF]) {
            text = String(data: data, encoding: .utf16)
        } else {
            // Recognize BOM-less UTF-16 from NUL bytes in the delimiter and ASCII text code units.
            let prefix = Array(data.prefix(4096))
            let evenZeros = stride(from: 0, to: prefix.count, by: 2).count(where: { prefix[$0] == 0 })
            let oddZeros = stride(from: 1, to: prefix.count, by: 2).count(where: { prefix[$0] == 0 })
            if oddZeros > 4 * evenZeros, oddZeros >= 4 {
                text = String(data: data, encoding: .utf16LittleEndian)
            } else if evenZeros > 4 * oddZeros, evenZeros >= 4 {
                text = String(data: data, encoding: .utf16BigEndian)
            } else {
                text = String(data: data, encoding: .utf8) ?? String(data: data, encoding: .isoLatin1)
            }
        }
        try Task.checkCancellation()
        guard var text else { throw AttachmentError.unreadable(name) }
        if text.hasPrefix("\u{FEFF}") { text.removeFirst() }
        // Span the budget plus one character to determine whether there is more text.
        let preview = text.prefix(limits.textCharacters + 1)
        guard preview.contains(where: { !$0.isWhitespace }) else { throw AttachmentError.noText(name) }
        var result = DocumentExtraction(kind: kind)
        result.truncated = preview.count > limits.textCharacters
        result.text = result.truncated ? markedPreview(String(preview), limit: limits.textCharacters, marker: textLimitMarker) : text
        result.summary = "\(kind.label): text extracted" + (result.truncated ? " (truncated)" : "")
        return result
    }

    private static func markedPreview(_ text: String, limit: Int, marker: String, officeHeadings: Bool = false) -> String {
        guard limit > marker.count + 2 else { return String(marker.prefix(limit)) }
        let budget = limit - marker.count - 2
        let prefix = text.prefix(budget + 1)
        if prefix.count <= budget { return text.isEmpty ? marker : text + "\n\n" + marker }
        let visible = prefix.dropLast()
        let completeLines = visible.lastIndex(where: { $0.isNewline }).map { visible[..<$0] } ?? visible
        let hasContent = completeLines.split(whereSeparator: { $0.isNewline }).contains { line in
            if officeHeadings, line.hasSuffix(" ---"), line.hasPrefix("--- Sheet ") || line.hasPrefix("--- Slide ") {
                return false
            }
            return line.contains { !$0.isWhitespace }
        }
        let body = hasContent ? completeLines : visible
        return String(body) + "\n\n" + marker
    }

    private static func readOffice(_ url: URL, kind: DocumentKind, name: String, limits: DocumentLimits,
                                   pageHook: PageHook?) throws -> DocumentExtraction {
        let archive = try OfficeArchive(url: url, name: name)
        let parts: [(name: String, path: String)]
        let sharedStrings: OfficeXML?
        if kind == .xlsx {
            parts = try workbookSheets(in: archive)
            sharedStrings = try archive.parse("xl/sharedStrings.xml", as: .sharedStrings)
        } else {
            parts = try presentationSlides(in: archive).map { ("", $0) }
            sharedStrings = nil
        }
        guard !parts.isEmpty else { throw AttachmentError.noText(name) }

        let unit = kind == .xlsx ? "sheet" : "slide"
        let total = "\(parts.count) \(unit)" + (parts.count == 1 ? "" : "s")
        var result = DocumentExtraction(kind: kind, pageCount: parts.count)
        var remaining = limits.textCharacters
        var rows = 0
        var marker = sharedStrings?.truncated == true ? archiveLimitMarker : nil
        for (index, part) in parts.enumerated() {
            try Task.checkCancellation()
            guard index < limits.pages else { marker = archiveLimitMarker; break }
            try pageHook?(index)
            let heading = (index == 0 ? "" : "\n\n") +
                (kind == .xlsx ? "--- Sheet \(index + 1): \(part.name) ---\n" : "--- Slide \(index + 1) ---\n")
            guard heading.count < remaining else { marker = textLimitMarker; break }
            remaining -= heading.count
            let parsed = try archive.parse(part.path, as: kind == .xlsx ? .worksheet : .slide,
                                           budget: remaining, sharedStrings: sharedStrings?.strings ?? [],
                                           sharedStringsCapped: sharedStrings?.truncated == true)
            guard let parsed else { throw AttachmentError.unreadable(name) }
            result.text += heading + parsed.text
            result.pagesRead += 1
            if !parsed.text.isEmpty { result.textPages += 1 }
            remaining = parsed.remaining
            rows += parsed.rows
            if parsed.truncated {
                marker = parsed.outputFull ? textLimitMarker : archiveLimitMarker
                break
            }
        }

        guard result.textPages > 0 || marker != nil else { throw AttachmentError.noText(name) }
        if let marker {
            result.text = markedPreview(result.text, limit: limits.textCharacters, marker: marker, officeHeadings: true)
            result.truncated = true
            result.summary = "\(total) (truncated)"
        } else {
            result.summary = kind == .xlsx ? "\(total), \(rows.formatted(.number.locale(Locale(identifier: "en_US")))) \(rows == 1 ? "row" : "rows")" : total
        }
        return result
    }

    private static func workbookSheets(in archive: OfficeArchive) throws -> [(name: String, path: String)] {
        let sheets = try archive.parse("xl/workbook.xml", as: .workbook)?.sheets ?? []
        if let relationships = try archive.parse("xl/_rels/workbook.xml.rels", as: .worksheetRelationships), !sheets.isEmpty {
            return try sheets.compactMap { sheet in
                guard let target = relationships.targets[sheet.id] else { return nil }
                return (sheet.name, try archive.resolve(target, relativeTo: "xl"))
            }
        }
        return archive.numberedParts(prefix: "xl/worksheets/sheet").enumerated().map { index, path in
            (index < sheets.count ? sheets[index].name : "Sheet \(index + 1)", path)
        }
    }

    private static func presentationSlides(in archive: OfficeArchive) throws -> [String] {
        let presentationPath = "ppt/presentation.xml"
        let relationshipsPath = "ppt/_rels/presentation.xml.rels"
        guard archive.hasEntry(presentationPath), archive.hasEntry(relationshipsPath) else {
            return archive.numberedParts(prefix: "ppt/slides/slide")
        }
        guard let presentation = try archive.parse(presentationPath, as: .presentation),
              let relationships = try archive.parse(relationshipsPath, as: .slideRelationships) else {
            throw AttachmentError.unreadable(archive.name)
        }
        return try presentation.slideIDs.map { id in
            guard let target = relationships.targets[id] else { throw AttachmentError.unreadable(archive.name) }
            return try archive.resolve(target, relativeTo: "ppt")
        }
    }
}

private func readAttachmentBytes(_ handle: FileHandle, count: Int, name: String) throws -> Data? {
    do {
        return try handle.read(upToCount: count)
    } catch {
        throw AttachmentError.unreadable(name)
    }
}

/// Only selected XML entries are inflated, never written to disk. Limits apply to actual stdout
/// bytes, independently of the uncompressed sizes reported in the archive directory.
private final class OfficeArchive {
    let name: String
    private static let globCharacters = CharacterSet(charactersIn: "*?[]\\")
    private let archivePath: String
    private let temporaryDirectory: URL?
    private var entries: [String: Int] = [:]
    private var remainingBytes = 128 * 1024 * 1024

    init(url: URL, name: String) throws {
        self.name = name
        guard let handle = try? FileHandle(forReadingFrom: url) else { throw AttachmentError.unreadable(name) }
        defer { try? handle.close() }
        let magic = try readAttachmentBytes(handle, count: 8, name: name) ?? Data()
        if magic == Data([0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
            throw AttachmentError.locked(name)
        }
        guard magic.starts(with: [0x50, 0x4B, 0x03, 0x04]) else { throw AttachmentError.unreadable(name) }
        // Info-ZIP also expands archive names, but a backslash-escaped archive path is not
        // reliably unescaped before opening. Use a fixed literal name in a private directory.
        if url.path.rangeOfCharacter(from: Self.globCharacters) != nil {
            let directory = FileManager.default.temporaryDirectory.appending(path: "SwarmHub-Office-\(UUID())")
            do {
                try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false,
                                                        attributes: [.posixPermissions: 0o700])
            } catch {
                throw AttachmentError.unreadable(name)
            }
            do {
                try FileManager.default.createSymbolicLink(at: directory.appending(path: "archive.zip"), withDestinationURL: url)
            } catch {
                try? FileManager.default.removeItem(at: directory)
                throw AttachmentError.unreadable(name)
            }
            temporaryDirectory = directory
            archivePath = "./archive.zip"
        } else {
            temporaryDirectory = nil
            archivePath = url.path
        }
        let listing = try unzip(["-Z", "-1", archivePath], limit: 4 * 1024 * 1024)
        guard !listing.capped else { throw AttachmentError.unreadable(name) }
        for line in String(decoding: listing.data, as: UTF8.self).split(separator: "\n") {
            entries[String(line), default: 0] += 1
        }
    }

    deinit {
        if let temporaryDirectory { try? FileManager.default.removeItem(at: temporaryDirectory) }
    }

    func hasEntry(_ path: String) -> Bool { entries[path] != nil }

    /// Validate the literal entry name before passing its escaped form to Info-ZIP.
    func contains(_ path: String) -> Bool {
        guard entries[path] == 1, path.utf8.count <= 1024, !path.hasPrefix("-"),
              path.rangeOfCharacter(from: .controlCharacters) == nil
        else { return false }
        return path.components(separatedBy: "/").allSatisfy { !$0.isEmpty && $0 != "." && $0 != ".." }
    }

    func resolve(_ target: String, relativeTo directory: String) throws -> String {
        var components = target.hasPrefix("/") ? [] : [directory]
        let relative = target.hasPrefix("/") ? target.dropFirst() : target[...]
        for component in relative.split(separator: "/", omittingEmptySubsequences: false) {
            switch component {
            case ".": continue
            case "..":
                guard components.popLast() != nil else { throw AttachmentError.unreadable(name) }
            case "": throw AttachmentError.unreadable(name)
            default: components.append(String(component))
            }
        }
        let path = components.joined(separator: "/")
        guard contains(path) else { throw AttachmentError.unreadable(name) }
        return path
    }

    func numberedParts(prefix: String) -> [String] {
        entries.keys.compactMap { path -> (Int, String)? in
            guard path.hasPrefix(prefix), path.hasSuffix(".xml"), contains(path),
                  let number = Int(path.dropFirst(prefix.count).dropLast(4)), number > 0 else { return nil }
            return (number, path)
        }.sorted { $0 < $1 }.map { $0.1 }
    }

    func parse(_ path: String, as part: OfficeXML.Part, budget: Int = 0, sharedStrings: [String] = [],
               sharedStringsCapped: Bool = false) throws -> OfficeXML? {
        guard hasEntry(path) else { return nil }
        guard contains(path) else { throw AttachmentError.unreadable(name) }
        let canPreview = part == .worksheet || part == .slide || part == .sharedStrings
        let limit = min(remainingBytes, canPreview ? 32 * 1024 * 1024 : 4 * 1024 * 1024)
        var pattern = ""
        for scalar in path.unicodeScalars {
            if Self.globCharacters.contains(scalar) { pattern.append("\\") }
            pattern.unicodeScalars.append(scalar)
        }
        let xml = try unzip(["-p", archivePath, pattern], limit: limit)
        remainingBytes -= xml.data.count

        // OOXML does not require DTDs. Reject declarations before XMLParser can expand entities.
        let declaration = "<!DOCTYPE"
        let encodings: [String.Encoding] = [.utf8, .utf16LittleEndian, .utf16BigEndian, .utf32LittleEndian, .utf32BigEndian]
        guard !encodings.contains(where: { encoding in
            declaration.data(using: encoding).map { xml.data.range(of: $0) != nil } ?? false
        }), !xml.capped || canPreview else { throw AttachmentError.unreadable(name) }

        let delegate = OfficeXML(part: part, budget: budget, sharedStrings: sharedStrings,
                                 sharedStringsCapped: sharedStringsCapped)
        let parser = XMLParser(data: xml.data)
        parser.shouldResolveExternalEntities = false
        parser.delegate = delegate
        let completed = parser.parse()
        try Task.checkCancellation()
        guard !delegate.invalid, completed || delegate.outputFull || delegate.truncated || (canPreview && xml.capped) else {
            throw AttachmentError.unreadable(name)
        }
        delegate.truncated = delegate.truncated || delegate.outputFull || xml.capped
        return delegate
    }

    private func unzip(_ arguments: [String], limit: Int) throws -> (data: Data, capped: Bool) {
        try Task.checkCancellation()
        let pipe = Pipe()
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/unzip")
        process.arguments = arguments
        if let temporaryDirectory { process.currentDirectoryURL = temporaryDirectory }
        process.environment = ["LC_ALL": "en_US.UTF-8"]
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice
        do {
            try process.run()
        } catch {
            throw AttachmentError.unreadable(name)
        }
        let output = pipe.fileHandleForReading
        defer {
            try? output.close()
            if process.isRunning { process.terminate() }
            process.waitUntilExit()
        }
        var data = Data()
        while let chunk = try readAttachmentBytes(output, count: min(64 * 1024, limit - data.count + 1), name: name),
              !chunk.isEmpty {
            try Task.checkCancellation()
            if data.count + chunk.count > limit {
                data.append(chunk.prefix(limit - data.count))
                return (data, true)
            }
            data.append(chunk)
        }
        process.waitUntilExit()
        guard process.terminationStatus == 0 else { throw AttachmentError.unreadable(name) }
        return (data, false)
    }
}

private final class OfficeXML: NSObject, XMLParserDelegate {
    enum Part { case workbook, presentation, worksheetRelationships, slideRelationships, sharedStrings, worksheet, slide }
    private let part: Part
    private let sharedStrings: [String]
    private let sharedStringsCapped: Bool
    private var elements: [String] = []
    private var value = ""
    private var cellType = ""
    private var column: Int?
    private var nextColumn = 0
    private var cells: [Int: String] = [:]
    private var rowNumber = 0
    private var lastPrintedRow = 0
    private var paragraphBreak = false
    private var collectingText = false
    private var inString = false

    private(set) var sheets: [(name: String, id: String)] = []
    private(set) var slideIDs: [String] = []
    private(set) var targets: [String: String] = [:]
    private(set) var strings: [String] = []
    private(set) var text = ""
    private(set) var remaining: Int
    private(set) var rows = 0
    private(set) var invalid = false
    private(set) var outputFull = false
    var truncated = false

    init(part: Part, budget: Int, sharedStrings: [String], sharedStringsCapped: Bool) {
        self.part = part
        self.remaining = budget
        self.sharedStrings = sharedStrings
        self.sharedStringsCapped = sharedStringsCapped
    }

    func parser(_ parser: XMLParser, didStartElement qualifiedName: String, namespaceURI: String?,
                qualifiedName qName: String?, attributes: [String: String]) {
        guard !Task.isCancelled, elements.count < 64 else {
            invalid = true
            parser.abortParsing()
            return
        }
        let element = qualifiedName.split(separator: ":").last.map(String.init) ?? qualifiedName
        let parent = elements.last
        elements.append(element)

        switch part {
        case .workbook:
            if element == "sheet", parent == "sheets", let name = attributes["name"],
               let id = attributes["r:id"] ?? attributes.first(where: { $0.key.hasSuffix(":id") })?.value {
                sheets.append((name, id))
            }
        case .presentation:
            if element == "sldId", parent == "sldIdLst" {
                guard let id = attributes["r:id"] ?? attributes.first(where: { $0.key.hasSuffix(":id") })?.value else {
                    invalid = true
                    parser.abortParsing()
                    return
                }
                slideIDs.append(id)
            }
        case .worksheetRelationships, .slideRelationships:
            let relationshipType = part == .worksheetRelationships ? "/worksheet" : "/slide"
            if element == "Relationship", parent == "Relationships",
               attributes["TargetMode"] != "External", attributes["Type"]?.hasSuffix(relationshipType) == true,
               let id = attributes["Id"], let target = attributes["Target"] {
                targets[id] = target
            }
        case .sharedStrings:
            if element == "si", parent == "sst" {
                inString = true
                value = ""
            }
            collectingText = inString && element == "t" && (parent == "si" || parent == "r")
        case .worksheet:
            if element == "row", parent == "sheetData" {
                let declared = attributes["r"].flatMap(Int.init) ?? 0
                rowNumber = max(rowNumber + 1, min(declared, 1_048_576))
                nextColumn = 0
                cells.removeAll(keepingCapacity: true)
            } else if element == "c", parent == "row" {
                column = attributes["r"].map { Self.columnIndex($0) } ?? nextColumn
                if let column { nextColumn = column + 1 }
                cellType = attributes["t"] ?? "n"
                value = ""
            }
            collectingText = column != nil && (
                (element == "v" && parent == "c") ||
                (cellType == "inlineStr" && element == "t" && (parent == "is" || parent == "r"))
            )
        case .slide:
            collectingText = element == "t" && (parent == "r" || parent == "fld")
        }
    }

    private func rejectDeclaration(_ parser: XMLParser) {
        invalid = true
        parser.abortParsing()
    }

    func parser(_ parser: XMLParser, foundInternalEntityDeclarationWithName name: String, value: String?) {
        rejectDeclaration(parser)
    }

    func parser(_ parser: XMLParser, foundExternalEntityDeclarationWithName name: String, publicID: String?, systemID: String?) {
        rejectDeclaration(parser)
    }

    func parser(_ parser: XMLParser, foundElementDeclarationWithName name: String, model: String) {
        rejectDeclaration(parser)
    }

    func parser(_ parser: XMLParser, foundAttributeDeclarationWithName name: String, forElement element: String,
                type: String?, defaultValue: String?) {
        rejectDeclaration(parser)
    }

    func parser(_ parser: XMLParser, foundNotationDeclarationWithName name: String, publicID: String?, systemID: String?) {
        rejectDeclaration(parser)
    }

    func parser(_ parser: XMLParser, foundUnparsedEntityDeclarationWithName name: String, publicID: String?,
                systemID: String?, notationName: String?) {
        rejectDeclaration(parser)
    }

    func parser(_ parser: XMLParser, foundCharacters string: String) {
        guard !Task.isCancelled else { parser.abortParsing(); return }
        guard collectingText else { return }
        if part == .slide {
            if paragraphBreak {
                append("\n", to: parser)
                paragraphBreak = false
            }
            append(string, to: parser)
        } else {
            value += string
        }
    }

    func parser(_ parser: XMLParser, foundCDATA data: Data) {
        self.parser(parser, foundCharacters: String(decoding: data, as: UTF8.self))
    }

    func parser(_ parser: XMLParser, didEndElement qualifiedName: String, namespaceURI: String?, qualifiedName qName: String?) {
        guard !Task.isCancelled else { parser.abortParsing(); return }
        let element = elements.removeLast()
        collectingText = false
        switch part {
        case .sharedStrings:
            if element == "si", inString {
                guard strings.count < 1_048_576 else { truncated = true; parser.abortParsing(); return }
                strings.append(value)
                inString = false
            }
        case .worksheet:
            if element == "c", let column {
                finishCell(column, parser: parser)
                self.column = nil
            } else if element == "row", !cells.isEmpty {
                finishRow(parser)
            }
        case .slide:
            if (element == "p" || element == "br"), !text.isEmpty { paragraphBreak = true }
        default: break
        }
    }

    private static func columnIndex(_ reference: String) -> Int? {
        var index = 0
        for byte in reference.utf8 {
            guard (65...90).contains(byte) else { break }
            index = index * 26 + Int(byte - 64)
            if index > 16_384 { return nil }
        }
        return index > 0 ? index - 1 : nil
    }

    private func finishCell(_ column: Int, parser: XMLParser) {
        guard column < 16_384 else { return }
        let cell: String
        switch cellType {
        case "s":
            guard let index = Int(value.trimmingCharacters(in: .whitespacesAndNewlines)) else { return }
            guard sharedStrings.indices.contains(index) else {
                if sharedStringsCapped {
                    truncated = true
                    parser.abortParsing()
                }
                return
            }
            cell = sharedStrings[index]
        case "b":
            switch value.trimmingCharacters(in: .whitespacesAndNewlines) {
            case "0", "false": cell = "FALSE"
            case "1", "true": cell = "TRUE"
            default: cell = value
            }
        default: cell = value
        }
        if !cell.isEmpty { cells[column] = cell }
    }

    private func finishRow(_ parser: XMLParser) {
        let lineBreaks = lastPrintedRow == 0 ? min(rowNumber - 1, 2) : min(rowNumber - lastPrintedRow, 3)
        if lineBreaks > 0 {
            append(String(repeating: "\n", count: lineBreaks), to: parser)
        }
        var previousColumn = 0
        for (index, cell) in cells.sorted(by: { $0.key < $1.key }) {
            guard !outputFull else { return }
            append(String(repeating: "\t", count: index - previousColumn), to: parser)
            // Bound normalization to the visible prefix, including repeat references to long shared strings.
            let prefix = cell.prefix(remaining + 1)
            let clean = prefix.map { $0.isNewline || $0 == "\t" ? " " : $0 }
            append(String(clean), to: parser)
            previousColumn = index
        }
        lastPrintedRow = rowNumber
        rows += 1
    }

    private func append(_ string: String, to parser: XMLParser) {
        guard !outputFull else { return }
        let prefix = string.prefix(remaining + 1)
        if prefix.count > remaining {
            text += prefix.dropLast()
            remaining = 0
            outputFull = true
            parser.abortParsing()
        } else {
            text += prefix
            remaining -= prefix.count
        }
    }
}

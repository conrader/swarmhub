import AppKit
import Foundation
import Quartz
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized)
struct TextFilePreviewTests {
    private func makeTempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("TextFilePreviewTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    // MARK: - Classification & UTF-8 Decoding

    @Test func decodesCommonTextAndSourceFiles() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let cases: [(name: String, body: String)] = [
            ("notes.txt", "Hello world\nLine two\n"),
            ("README.md", "# Title\n\nSome **markdown** with `code`.\n"),
            ("config.json", "{\n  \"key\": \"value\",\n  \"count\": 42\n}\n"),
            ("App.swift", "import Foundation\nstruct Foo { let bar = 1 }\n"),
            ("main.rs", "fn main() {\n    println!(\"hello\");\n}\n"),
            ("server.log", "2026-12-17 INFO started\n\u{001B}[32mOK\u{001B}[0m\n"),
            ("data.csv", "name,score\nAlice,99\nBob,87\n"),
            ("settings.yaml", "host: localhost\nport: 8080\n"),
            ("Cargo.toml", "[package]\nname = \"demo\"\n"),
            ("deploy.sh", "#!/bin/zsh\necho hi\n"),
            ("index.ts", "export const answer: number = 42;\n"),
            ("Makefile", "all:\n\t@echo build\n"),
        ]

        for entry in cases {
            let url = dir.appendingPathComponent(entry.name)
            try Data(entry.body.utf8).write(to: url)
            let loaded = try #require(
                TextFilePreview.load(from: url, filename: entry.name),
                "Expected \(entry.name) to load as a text preview"
            )
            #expect(loaded.text == entry.body)
            #expect(!loaded.isTruncated)
            #expect(loaded.truncationNote == nil)
            #expect(loaded.totalByteCount == Int64(entry.body.utf8.count))
        }
    }

    @Test func decodesEmptyTextFileAndBOMVariants() {
        let empty = TextFilePreview.decode(Data(), filename: "empty.txt")
        #expect(empty?.text == "")
        #expect(empty?.isTruncated == false)

        var utf8BOM = Data([0xEF, 0xBB, 0xBF])
        utf8BOM.append(Data("zażółć gęślą jaźń".utf8))
        let decodedUTF8 = TextFilePreview.decode(utf8BOM, filename: "polish.txt")
        #expect(decodedUTF8?.text == "zażółć gęślą jaźń")

        let utf16LE = "\u{FEFF}Hello UTF-16".data(using: .utf16LittleEndian)!
        let decodedUTF16 = TextFilePreview.decode(utf16LE, filename: "utf16.txt")
        #expect(decodedUTF16?.text == "Hello UTF-16")
    }

    @Test func binaryAndNonTextFormatsFallBackToQuickLook() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let excludedNames = [
            "report.pdf", "photo.png", "photo.jpg", "clip.mp4", "clip.mov",
            "archive.zip", "deck.pptx", "sheet.xlsx", "doc.docx", "styled.rtf",
            "module.wasm", "data.sqlite", "icon.svg",
        ]
        for name in excludedNames {
            #expect(TextFilePreview.isExcludedByType(filename: name), "\(name) should be excluded from text preview")
            #expect(TextFilePreview.decode(Data("plain bytes".utf8), filename: name) == nil)
        }

        // Binary content disguised with .txt or unknown extension must also fall back to QuickLook.
        let nulData = Data("abc\0def".utf8)
        #expect(TextFilePreview.decode(nulData, filename: "binary.txt") == nil)

        let invalidUTF8 = Data([0x80, 0xC0, 0xFE, 0xFF, 0x41])
        #expect(TextFilePreview.decode(invalidUTF8, filename: "corrupt.txt") == nil)

        let misnamedPDF = Data("%PDF-1.7\n1 0 obj\n".utf8)
        #expect(TextFilePreview.decode(misnamedPDF, filename: "document") == nil)

        let controlChars = Data([0x41, 0x07, 0x08, 0x42])
        #expect(TextFilePreview.decode(controlChars, filename: "raw.dat") == nil)

        // Directories must never load as text previews.
        #expect(TextFilePreview.load(from: dir, filename: "folder") == nil)
    }

    @Test func largeFileSafetyCapTruncatesCleanlyOnUTF8Boundary() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        // 4-byte emoji repeated 40 times = 160 bytes; capping at 25 bytes splits inside a 4-byte emoji.
        let content = String(repeating: "🚀", count: 40)
        let url = dir.appendingPathComponent("huge.log")
        try Data(content.utf8).write(to: url)

        let loaded = try #require(TextFilePreview.load(from: url, filename: "huge.log", maxBytes: 25))
        #expect(loaded.isTruncated)
        #expect(loaded.totalByteCount == 160)
        #expect(loaded.displayedByteCount == 24)
        #expect(loaded.text == String(repeating: "🚀", count: 6))
        #expect(loaded.truncationNote != nil)
    }

    @Test func decodesSlicedUTF16DataWithNonZeroStartIndex() throws {
        // UTF-16 LE with non-zero startIndex
        let lePayload = try #require("\u{FEFF}Hello 🚀".data(using: .utf16LittleEndian))
        var lePrefixed = Data([0xAA, 0xBB, 0xCC, 0xDD])
        lePrefixed.append(lePayload)
        let leSlice = lePrefixed.dropFirst(4)
        #expect(leSlice.startIndex != 0)
        let decodedLE = try #require(TextFilePreview.decode(leSlice, filename: "sliced-le.txt"))
        #expect(decodedLE.text == "Hello 🚀")

        // Truncated UTF-16 LE slice ending on a lone high surrogate
        let leEmojiPayload = try #require("\u{FEFF}A🚀".data(using: .utf16LittleEndian))
        var leEmojiPrefixed = Data([0x01, 0x02, 0x03])
        leEmojiPrefixed.append(leEmojiPayload.dropLast(2)) // BOM (2) + 'A' (2) + high surrogate (2)
        let leTruncatedSlice = leEmojiPrefixed.dropFirst(3)
        #expect(leTruncatedSlice.startIndex != 0)
        let decodedLETruncated = try #require(
            TextFilePreview.decode(leTruncatedSlice, filename: "sliced-le-trunc.txt", isTruncated: true)
        )
        #expect(decodedLETruncated.text == "A")
        #expect(decodedLETruncated.displayedByteCount == 4)

        // UTF-16 BE with non-zero startIndex
        let bePayload = try #require("\u{FEFF}Hello 🚀".data(using: .utf16BigEndian))
        var bePrefixed = Data([0x11, 0x22, 0x33])
        bePrefixed.append(bePayload)
        let beSlice = bePrefixed.dropFirst(3)
        #expect(beSlice.startIndex != 0)
        let decodedBE = try #require(TextFilePreview.decode(beSlice, filename: "sliced-be.txt"))
        #expect(decodedBE.text == "Hello 🚀")

        // Truncated UTF-16 BE slice ending on a lone high surrogate
        let beEmojiPayload = try #require("\u{FEFF}A🚀".data(using: .utf16BigEndian))
        var beEmojiPrefixed = Data([0x11, 0x22])
        beEmojiPrefixed.append(beEmojiPayload.dropLast(2))
        let beTruncatedSlice = beEmojiPrefixed.dropFirst(2)
        #expect(beTruncatedSlice.startIndex != 0)
        let decodedBETruncated = try #require(
            TextFilePreview.decode(beTruncatedSlice, filename: "sliced-be-trunc.txt", isTruncated: true)
        )
        #expect(decodedBETruncated.text == "A")
        #expect(decodedBETruncated.displayedByteCount == 4)
    }

    @Test func loadWithMaxBytesIntMaxDoesNotOverflow() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let url = dir.appendingPathComponent("maxbytes.txt")
        try Data("hello maxBytes".utf8).write(to: url)

        let loaded = try #require(TextFilePreview.load(from: url, filename: "maxbytes.txt", maxBytes: .max))
        #expect(loaded.text == "hello maxBytes")
        #expect(!loaded.isTruncated)
    }

    @Test func unreadableAndDirectoryURLsReturnNil() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        #expect(TextFilePreview.load(from: dir, filename: "folder.txt") == nil)
        #expect(TextFilePreview.load(from: dir.appendingPathComponent("missing.txt"), filename: "missing.txt") == nil)

        if geteuid() != 0 {
            let lockedURL = dir.appendingPathComponent("locked.txt")
            try Data("secret".utf8).write(to: lockedURL)
            try FileManager.default.setAttributes([.posixPermissions: 0o000], ofItemAtPath: lockedURL.path)
            defer { try? FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: lockedURL.path) }

            #expect(TextFilePreview.load(from: lockedURL, filename: "locked.txt") == nil)
        }
    }

    // MARK: - Native Read-Only NSTextView Configuration & Copy Behavior

    @Test @MainActor func previewTextViewIsSelectableReadOnlyAndCopiesSelection() throws {
        var copied: [String] = []
        let sample = "First line\nSecond selectable line\nThird line"
        let scrollView = SelectableTextView.makeScrollView(
            text: sample,
            monospaced: true,
            fontSize: 13
        ) { item in
            if let str = item.string(forType: .string) { copied.append(str) }
            return true
        }

        let textView = try #require(scrollView.documentView as? PreviewTextView)
        #expect(textView.isSelectable == true)
        #expect(textView.isEditable == false)
        #expect(textView.isRichText == false)
        #expect(textView.acceptsFirstResponder == true)
        #expect(textView.usesFindBar == true)
        #expect(textView.string == sample)

        // Empty selection copies nothing.
        textView.setSelectedRange(NSRange(location: 0, length: 0))
        textView.copy(nil)
        #expect(copied.isEmpty)

        // Partial selection copies only the selected substring.
        let target = "Second selectable line"
        let nsRange = (sample as NSString).range(of: target)
        textView.setSelectedRange(nsRange)
        #expect(textView.selectedText == target)
        textView.copy(nil)
        #expect(copied == [target])

        // Select All + Copy copies the full text.
        textView.selectAll(nil)
        #expect(textView.selectedRange() == NSRange(location: 0, length: (sample as NSString).length))
        textView.copy(nil)
        #expect(copied == [target, sample])
    }

    @Test @MainActor func previewTextViewHandlesCommandKeyEquivalentsSafely() throws {
        var copied: [String] = []
        let sample = "Alpha Beta Gamma"
        let scrollView = SelectableTextView.makeScrollView(text: sample) { item in
            if let str = item.string(forType: .string) { copied.append(str) }
            return true
        }
        let textView = try #require(scrollView.documentView as? PreviewTextView)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 480, height: 320),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        let container = NSView(frame: window.contentLayoutRect)
        scrollView.frame = container.bounds
        container.addSubview(scrollView)
        window.contentView = container

        // Cmd+A selects all even before explicit click focus.
        let cmdA = try #require(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: .command,
            timestamp: 0, windowNumber: window.windowNumber, context: nil,
            characters: "a", charactersIgnoringModifiers: "a", isARepeat: false, keyCode: 0
        ))
        #expect(textView.performKeyEquivalent(with: cmdA) == true)
        #expect(textView.selectedText == sample)

        // Cmd+C copies the active selection.
        let cmdC = try #require(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: .command,
            timestamp: 0, windowNumber: window.windowNumber, context: nil,
            characters: "c", charactersIgnoringModifiers: "c", isARepeat: false, keyCode: 8
        ))
        #expect(textView.performKeyEquivalent(with: cmdC) == true)
        #expect(copied == [sample])

        // When another NSTextView (e.g. find bar field editor) is first responder, PreviewTextView must NOT steal Cmd+C/Cmd+A.
        let otherField = NSTextView(frame: NSRect(x: 0, y: 0, width: 100, height: 24))
        otherField.string = "search"
        container.addSubview(otherField)
        #expect(window.makeFirstResponder(otherField))
        copied.removeAll()
        #expect(textView.performKeyEquivalent(with: cmdC) == false)
        #expect(copied.isEmpty)
    }

    // MARK: - Mounted Sheet Integration

    @Test @MainActor func resultSheetRendersSelectableTextAndCopyButtonForTextFiles() async throws {
        let body = "Line 1: hello\nLine 2: world\n"
        let local = try PublishedLocalFile(data: Data(body.utf8), title: "notes.txt")
        let linked = LinkedBotFile(serverID: "srv", botID: UUID(), path: "/workspace/notes.txt")

        var copied: String?
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false

        let sheet = HerdrResultSheet(linked: linked, preview: local)
            .environment(\.writeChatClipboard) { item in
                copied = item.string(forType: .string)
                return true
            }

        try await withAccessibleBlock(sheet, fixture: fixture, size: CGSize(width: 640, height: 480)) { host in
            try await waitUntil(timeout: .seconds(5)) {
                host.layoutSubtreeIfNeeded()
                return self.findView(PreviewTextView.self, in: host) != nil
            }
            let textView = try #require(self.findView(PreviewTextView.self, in: host))
            #expect(textView.isSelectable == true)
            #expect(textView.isEditable == false)
            #expect(textView.string == body)
            #expect(self.findView(QLPreviewView.self, in: host) == nil)

            try await waitUntil(timeout: .seconds(5)) {
                host.layoutSubtreeIfNeeded()
                return element("Copy notes.txt", role: .button, in: host) != nil
            }
            let copyButton = try #require(element("Copy notes.txt", role: .button, in: host))
            try #require(copyButton.accessibilityPerformPress?() == true)
            try await waitUntil(timeout: .seconds(2)) { copied != nil }
            #expect(copied == body)
        }
    }

    @Test @MainActor func resultSheetPreservesQuickLookForNonTextFiles() async throws {
        let pdfBytes = Data("%PDF-1.4\n%%EOF\n".utf8)
        let local = try PublishedLocalFile(data: pdfBytes, title: "report.pdf")
        let linked = LinkedBotFile(serverID: "srv", botID: UUID(), path: "/workspace/report.pdf")

        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false

        let sheet = HerdrResultSheet(linked: linked, preview: local)
        try await withAccessibleBlock(sheet, fixture: fixture, size: CGSize(width: 640, height: 480)) { host in
            try await waitUntil(timeout: .seconds(5)) {
                host.layoutSubtreeIfNeeded()
                return self.findView(QLPreviewView.self, in: host) != nil
            }
            #expect(self.findView(QLPreviewView.self, in: host) != nil)
            #expect(self.findView(PreviewTextView.self, in: host) == nil)
        }
    }

    @MainActor
    private func findView<T: NSView>(_ type: T.Type, in root: NSView) -> T? {
        if let match = root as? T { return match }
        for subview in root.subviews {
            if let match = findView(type, in: subview) { return match }
        }
        return nil
    }
}

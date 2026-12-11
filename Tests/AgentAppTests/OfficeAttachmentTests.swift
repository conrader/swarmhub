import Foundation
import Testing
@testable import AgentApp

struct OfficeAttachmentTests {
    private let spreadsheet = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
    private let documentRelationships = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    private let packageRelationships = "http://schemas.openxmlformats.org/package/2006/relationships"

    private func archive(_ entries: [String: String], name: String, in folder: URL) throws -> URL {
        let contents = folder.appending(path: "package")
        for (path, xml) in entries {
            let url = contents.appending(path: path)
            try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Data(xml.utf8).write(to: url)
        }
        let url = folder.appending(path: name)
        let zip = Process()
        zip.executableURL = URL(fileURLWithPath: "/usr/bin/zip")
        zip.arguments = ["-q", url.path] + entries.keys.sorted()
        zip.currentDirectoryURL = contents
        try zip.run()
        zip.waitUntilExit()
        try #require(zip.terminationStatus == 0)
        return url
    }

    private func workspace() throws -> (URL, AttachmentEncoder) {
        let folder = FileManager.default.temporaryDirectory.appending(path: "OfficeAttachmentTests-\(UUID())")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        return (folder, AttachmentEncoder(directory: folder.appending(path: "attachments")))
    }

    private func worksheet(_ rows: String) -> String {
        "<worksheet xmlns=\"\(spreadsheet)\"><sheetData>\(rows)</sheetData></worksheet>"
    }

    @Test func workbookUsesRelationshipOrderAndExtractsCellTypes() async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let url = try archive([
            "[Content_Types].xml": """
                <Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
                <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
                <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
                <Override PartName="/xl/worksheets/sheet10.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
                <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
                <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
                </Types>
                """,
            "_rels/.rels": """
                <Relationships xmlns="\(packageRelationships)">
                <Relationship Id="root" Type="\(documentRelationships)/officeDocument" Target="xl/workbook.xml"/>
                </Relationships>
                """,
            "xl/workbook.xml": """
                <workbook xmlns="\(spreadsheet)" xmlns:r="\(documentRelationships)"><sheets>
                <sheet name="Products &amp; Plans" sheetId="1" r:id="rId10"/>
                <sheet name="Pricing" sheetId="2" r:id="rId2"/>
                </sheets></workbook>
                """,
            "xl/_rels/workbook.xml.rels": """
                <Relationships xmlns="\(packageRelationships)">
                <Relationship Id="rId2" Type="\(documentRelationships)/worksheet" Target="/xl/worksheets/sheet2.xml"/>
                <Relationship Id="rId10" Type="\(documentRelationships)/worksheet" Target="worksheets/sheet10.xml"/>
                <Relationship Id="strings" Type="\(documentRelationships)/sharedStrings" Target="sharedStrings.xml"/>
                </Relationships>
                """,
            "xl/sharedStrings.xml": """
                <sst xmlns="\(spreadsheet)" count="2" uniqueCount="2">
                <si><t>Product</t></si>
                <si><r><t xml:space="preserve">Rich </t></r><r><t>text</t></r><rPh><t>phonetic guide</t></rPh></si>
                </sst>
                """,
            "xl/worksheets/sheet10.xml": worksheet("""
                <row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1" t="s"><v>1</v></c><c r="E1"/></row>
                <row r="2"><c r="A2" t="b"><v>1</v></c><c r="B2" t="b"><v>0</v></c>
                <c r="C2"><f>40+2</f><v>42</v></c><c r="D2" t="inlineStr"><is><r><t>sample</t></r><r><t>!</t></r></is></c>
                <c r="E2" t="str"><v>cached string</v></c><c r="F2" t="e"><v>#N/A</v></c></row>
                <row r="3"/><row r="4"><c r="A4"/></row>
                """),
            "xl/worksheets/sheet2.xml": worksheet("""
                <row r="1"><c r="A1"><v>19.95</v></c><c r="AA1"><v>2</v></c></row>
                <row r="3"><c r="A3"><v>10</v></c></row>
                """),
        ], name: "Product-2026.xlsx", in: folder)
        let (items, details) = try await encoder.prepareAllDetailed(fileURL: url)
        let item = try #require(items.first)
        let extraction = try #require(details)
        #expect(items.count == 1 && item.kind == .text && item.name == "Product-2026.xlsx")
        #expect(item.mimeType == "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
        #expect(item.pageCount == 2 && item.documentLabel == "2 sheets" && item.summary == "2 sheets, 4 rows")
        #expect(extraction.pagesRead == 2 && !extraction.truncated)
        let tabs = String(repeating: "\t", count: 26)
        #expect(item.text == """
            --- Sheet 1: Products & Plans ---
            Product\t\tRich text
            TRUE\tFALSE\t42\tsample!\tcached string\t#N/A

            --- Sheet 2: Pricing ---
            19.95\(tabs)2

            10
            """)
    }

    @Test func macroWorkbookFallbackIsNumericAndTruncatesAtTheTextBudget() async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let manyRows = (1...3_500).map { row in
            "<row r=\"\(row)\"><c r=\"A\(row)\" t=\"inlineStr\"><is><t>row \(row) with more values than the text budget permits</t></is></c></row>"
        }.joined()
        let url = try archive([
            "xl/worksheets/sheet10.xml": worksheet("<row><c><v>978</v></c></row>"),
            "xl/worksheets/sheet2.xml": worksheet(manyRows),
        ], name: "macro.xlsm", in: folder)
        let (items, details) = try await encoder.prepareAllDetailed(fileURL: url)
        let item = try #require(items.first)
        let text = try #require(item.text)
        #expect(details?.kind == .xlsx && details?.truncated == true)
        #expect(item.pageCount == 2 && item.summary == "2 sheets (truncated)")
        #expect(text.count <= DocumentLimits.standard.textCharacters)
        #expect(text.hasPrefix("--- Sheet 1: Sheet 1 ---\nrow 1 with more values"))
        #expect(text.hasSuffix("the text budget permits\n\n[truncated: text limit reached]"))
        #expect(!text.contains("--- Sheet 2"))
    }

    @Test func workbookReadCanBeCancelledBetweenSheets() async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let sheet = worksheet("<row><c><v>42</v></c></row>")
        let url = try archive([
            "xl/worksheets/sheet1.xml": sheet,
            "xl/worksheets/sheet2.xml": sheet,
        ], name: "cancel.xlsx", in: folder)
        let task = Task {
            try await encoder.prepareAll(fileURL: url, pageHook: { index in
                if index == 1 { withUnsafeCurrentTask { $0?.cancel() } }
            })
        }
        await #expect(throws: CancellationError.self) { try await task.value }
    }

    @Test func worksheetInflationIsBoundedEvenWhenTheOutputIsShort() async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let padding = String(repeating: " ", count: 33 * 1024 * 1024)
        let url = try archive([
            "xl/worksheets/sheet1.xml": worksheet("<row><c><v>42</v></c></row>" + padding),
        ], name: "oversized-xml.xlsx", in: folder)
        let (_, details) = try await encoder.prepareAllDetailed(fileURL: url)
        #expect(details?.truncated == true)
        #expect(details?.text == "--- Sheet 1: Sheet 1 ---\n42\n\n[truncated: archive processing limit reached]")
    }

    @Test(arguments: ["private.xlsx", "private.xlsm", "private.pptx"])
    func encryptedOfficeFormatsReportPasswordProtection(name: String) async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let url = folder.appending(path: name)
        try Data([0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]).write(to: url)
        await #expect(throws: AttachmentError.locked(name)) { try await encoder.prepareAll(fileURL: url) }
    }

    @Test func slidesSortNumericallyAndJoinTextRuns() async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let url = try archive([
            "ppt/slides/slide10.xml": "<p:sld xmlns:p=\"urn:p\" xmlns:a=\"urn:a\"><a:p><a:r><a:t>Last slide</a:t></a:r></a:p></p:sld>",
            "ppt/slides/slide2.xml": """
                <p:sld xmlns:p="urn:p" xmlns:a="urn:a"><p:cSld><p:spTree><p:sp><p:txBody>
                <a:p><a:r><a:t xml:space="preserve">First </a:t></a:r><a:r><a:t>slide</a:t></a:r></a:p>
                <a:p><a:r><a:t>Next paragraph</a:t></a:r></a:p>
                </p:txBody></p:sp></p:spTree></p:cSld></p:sld>
                """,
        ], name: "slides.pptx", in: folder)
        let (items, details) = try await encoder.prepareAllDetailed(fileURL: url)
        let slide = try #require(items.first)
        #expect(details?.truncated == false && slide.documentLabel == "2 slides" && slide.summary == "2 slides")
        #expect(slide.mimeType == "application/vnd.openxmlformats-officedocument.presentationml.presentation")
        #expect(slide.text == "--- Slide 1 ---\nFirst slide\nNext paragraph\n\n--- Slide 2 ---\nLast slide")
        var limits = DocumentLimits.standard
        limits.textCharacters = 48
        let capped = try await encoder.prepareAllDetailed(fileURL: url, limits: limits)
        #expect(capped.extraction?.truncated == true && capped.extraction?.summary == "2 slides (truncated)")
        #expect(capped.extraction?.text.hasSuffix("[truncated: text limit reached]") == true)
    }

    @Test(arguments: ["utf8.csv", "utf16.tsv", "latin1.csv"])
    func largeDelimitedTextDecodesAndTruncatesAtLineBoundaries(name: String) async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let url = folder.appending(path: name)
        let delimiter = url.pathExtension == "tsv" ? "\t" : ","
        let line = "café\(delimiter)price\r\n"
        let body = String(repeating: line, count: 21_000)
        let encoding: String.Encoding = name == "utf16.tsv" ? .utf16 : name == "latin1.csv" ? .isoLatin1 : .utf8
        let data = try #require(body.data(using: encoding))
        try data.write(to: url)
        #expect(data.count > 200 * 1024)
        let (items, details) = try await encoder.prepareAllDetailed(fileURL: url)
        let item = try #require(items.first)
        let text = try #require(item.text)
        #expect(details?.kind == .csv && details?.truncated == true)
        #expect(item.mimeType == "text/csv" && item.isDocument)
        #expect(item.summary == "\(url.pathExtension.uppercased()): text extracted (truncated)")
        #expect(text.hasPrefix(line))
        #expect(text.count <= DocumentLimits.standard.textCharacters)
        #expect(text.hasSuffix("café\(delimiter)price\n\n[truncated: text limit reached]"))
    }

    @Test func archiveRejectsWildcardRelationshipsAndDTD() async throws {
        let (folder, encoder) = try workspace()
        defer { try? FileManager.default.removeItem(at: folder) }
        let url = try archive([
            "xl/workbook.xml": "<workbook xmlns:r=\"\(documentRelationships)\"><sheets><sheet name=\"Sheet\" r:id=\"rId1\"/></sheets></workbook>",
            "xl/_rels/workbook.xml.rels": "<Relationships><Relationship Id=\"rId1\" Type=\"\(documentRelationships)/worksheet\" Target=\"worksheets/sheet*.xml\"/></Relationships>",
            "xl/worksheets/sheet1.xml": worksheet("<row><c><v>978</v></c></row>"),
        ], name: "wildcard.xlsx", in: folder)
        await #expect(throws: AttachmentError.unreadable("wildcard.xlsx")) { try await encoder.prepareAll(fileURL: url) }
        let entity = try archive([
            "ppt/slides/slide1.xml": "<!DOCTYPE sld [<!ENTITY test SYSTEM 'file:///etc/passwd'>]><sld><r><t>&test;</t></r></sld>",
        ], name: "entity.pptx", in: folder)
        await #expect(throws: AttachmentError.unreadable("entity.pptx")) { try await encoder.prepareAll(fileURL: entity) }
    }
}

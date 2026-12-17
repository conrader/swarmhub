import Foundation
import SwiftUI
import Testing
import UIKit
@testable import SwarmHub

@Test func parsesStandardGFMTableWithPipesAndAlignments() {
    let markdown = """
    | Service | Status | Latency | Notes |
    | :--- | :---: | ---: | --- |
    | API | **OK** | 12ms | Healthy |
    | Worker | Degraded | 240ms | Retrying |
    """

    let blocks = Transcript.blocks(markdown)
    #expect(blocks == [
        .table(.init(
            headers: ["Service", "Status", "Latency", "Notes"],
            alignments: [.leading, .center, .trailing, .leading],
            rows: [
                ["API", "**OK**", "12ms", "Healthy"],
                ["Worker", "Degraded", "240ms", "Retrying"]
            ]
        ))
    ])
}

@Test func parsesTableWithoutOuterPipesAndHeaderOnlyTable() {
    let withoutOuterPipes = """
    Col A | Col B
    ---|---:
    1 | 2
    3 | 4
    """
    #expect(Transcript.blocks(withoutOuterPipes) == [
        .table(.init(
            headers: ["Col A", "Col B"],
            alignments: [.leading, .trailing],
            rows: [["1", "2"], ["3", "4"]]
        ))
    ])

    let headerOnly = """
    | Metric | Target |
    | --- | :---: |
    """
    #expect(Transcript.blocks(headerOnly) == [
        .table(.init(
            headers: ["Metric", "Target"],
            alignments: [.leading, .center],
            rows: []
        ))
    ])

    let singleColumn = """
    | Only |
    | :---: |
    | Value |
    """
    #expect(Transcript.blocks(singleColumn) == [
        .table(.init(
            headers: ["Only"],
            alignments: [.center],
            rows: [["Value"]]
        ))
    ])
}

@Test func handlesEscapedPipesAndPipesInsideInlineCodeSpans() {
    let markdown = #"""
    | Expr | Pattern | Result |
    | --- | --- | --- |
    | a\|b | `a | b` | ``x | `y` | z`` |
    | a\\|b | `c \| d` | keep \*star\* |
    | trailing | ok\|
    """#

    let blocks = Transcript.blocks(markdown)
    #expect(blocks == [
        .table(.init(
            headers: ["Expr", "Pattern", "Result"],
            alignments: [.leading, .leading, .leading],
            rows: [
                ["a|b", "`a | b`", "``x | `y` | z``"],
                // `a\\|b` splits after the escaped backslash, yielding 4 cells -> truncated to 3.
                ["a\\\\", "b", "`c | d`"],
                ["trailing", "ok|", ""]
            ]
        ))
    ])

    // Unclosed backtick must not swallow subsequent pipe separators.
    let unclosedTick = """
    | A | B |
    | --- | --- |
    | `unclosed | still splits |
    """
    #expect(Transcript.blocks(unclosedTick) == [
        .table(.init(
            headers: ["A", "B"],
            alignments: [.leading, .leading],
            rows: [["`unclosed", "still splits"]]
        ))
    ])
}

@Test func normalizesRaggedBodyRowsToHeaderColumnCount() {
    let markdown = """
    | Name | Owner | State |
    | --- | --- | --- |
    | Short |
    | Exact | Alice | Done |
    | Too | Many | Cells | Extra | Overflow |
    """

    let blocks = Transcript.blocks(markdown)
    #expect(blocks == [
        .table(.init(
            headers: ["Name", "Owner", "State"],
            alignments: [.leading, .leading, .leading],
            rows: [
                ["Short", "", ""],
                ["Exact", "Alice", "Done"],
                ["Too", "Many", "Cells"]
            ]
        ))
    ])
}

@Test func parsesTablesAlongsideHeadingsParagraphsListsAndIgnoresFences() {
    let markdown = """
    ## Deployment Summary
    Everything looks solid:
    | Env | Status |
    | --- | ---: |
    | Prod | Green |
    - Next: monitor error rate
    1. Keep rollback warm

    ```markdown
    | Not | A | Table |
    | --- | --- | --- |
    | Inside | Code | Fence |
    ```

    ```draft
    subject: Report
    | Still | Draft |
    | --- | --- |
    | Not | Table |
    ```
    """

    let blocks = Transcript.blocks(markdown)
    #expect(blocks.count == 7)
    #expect(blocks[0] == .heading("Deployment Summary"))
    #expect(blocks[1] == .text("Everything looks solid:"))
    #expect(blocks[2] == .table(.init(
        headers: ["Env", "Status"],
        alignments: [.leading, .trailing],
        rows: [["Prod", "Green"]]
    )))
    #expect(blocks[3] == .item("Next: monitor error rate"))
    #expect(blocks[4] == .text("1. Keep rollback warm"))
    #expect(blocks[5] == .code("| Not | A | Table |\n| --- | --- | --- |\n| Inside | Code | Fence |"))
    if case .draft(let draftCard) = blocks[6] {
        #expect(draftCard.subject == "Report")
        #expect(draftCard.body.contains("| Still | Draft |"))
    } else {
        Issue.record("Expected .draft block at index 6, got \(blocks[6])")
    }

    // Verify a separate draft fence with table-like lines stays `.draft`, never `.table`.
    let draftOnly = """
    ```email
    subject: Metrics
    | A | B |
    | --- | --- |
    | 1 | 2 |
    ```
    """
    let draftBlocks = Transcript.blocks(draftOnly)
    #expect(draftBlocks.count == 1)
    if case .draft(let card) = draftBlocks[0] {
        #expect(card.subject == "Metrics")
        #expect(card.body.contains("| A | B |"))
    } else {
        Issue.record("Expected .draft block, got \(draftBlocks[0])")
    }
}

@Test func doesNotMisclassifyOrdinaryProseOrInvalidDelimitersAsTables() {
    // Single pipe line without a delimiter row stays plain text.
    #expect(Transcript.blocks("Use option A | option B when deploying.") == [
        .text("Use option A | option B when deploying.")
    ])

    // Multi-line prose with pipes but no valid delimiter row stays plain text.
    let proseWithPipes = "Status: green | yellow\nNext: check logs | metrics"
    #expect(Transcript.blocks(proseWithPipes) == [.text(proseWithPipes)])

    // Setext heading (no pipes at all) must not be treated as a 1-column table.
    let setext = "Heading\n---"
    #expect(Transcript.blocks(setext) == [.text(setext)])

    // Mismatched column count between header and delimiter stays plain text.
    let mismatched = """
    | A | B | C |
    | --- | --- |
    | 1 | 2 | 3 |
    """
    #expect(Transcript.blocks(mismatched) == [.text(mismatched)])

    // Colon without dashes is not a valid delimiter cell.
    let colonOnly = """
    | A | B |
    | : | :: |
    | 1 | 2 |
    """
    #expect(Transcript.blocks(colonOnly) == [.text(colonOnly)])
}

@Test func plainTextAndBotListPreviewFormatTablesCleanly() {
    let reply = """
    Summary:

    | Metric | Value |
    | --- | ---: |
    | **Latency** | `12ms` |
    | Errors | 0 |
    """

    let plain = Transcript.plainText(reply)
    #expect(plain == "Summary:\n\nMetric\tValue\n**Latency**\t`12ms`\nErrors\t0")

    let last = Bot.Last(kind: "reply", state: "sent", text: reply, atMs: 100)
    let preview = BotListModel.preview(last)
    #expect(preview == "Summary: Metric · Value — Latency · 12ms — Errors · 0")
}

@Test func renderCachePreRendersInlineMarkdownInsideTableCells() {
    let cache = TranscriptRenderCache(capacity: 16)
    let markdown = """
    | Feature | Link | Code |
    | :--- | :---: | ---: |
    | **Tables** | [Docs](https://example.com) | `a | b` |
    """

    let rendered = cache.renderedBlocks(lineID: "t1", text: markdown)
    #expect(cache.missCount == 1)
    #expect(rendered.count == 1)

    if case .table(let table) = rendered[0] {
        #expect(table.headers.map { String($0.characters) } == ["Feature", "Link", "Code"])
        #expect(table.alignments == [.leading, .center, .trailing])
        #expect(table.rows.count == 1)
        #expect(String(table.rows[0][0].characters) == "Tables")
        #expect(String(table.rows[0][1].characters) == "Docs")
        #expect(String(table.rows[0][2].characters) == "a | b")
        let hasLink = table.rows[0][1].runs.contains { $0.link == URL(string: "https://example.com") }
        #expect(hasLink)
        #expect(table.plainText == "Feature\tLink\tCode\n**Tables**\t[Docs](https://example.com)\t`a | b`")
    } else {
        Issue.record("Expected rendered .table block")
    }

    // Second lookup hits cache.
    let cached = cache.renderedBlocks(lineID: "t1", text: markdown)
    #expect(cached == rendered)
    #expect(cache.missCount == 1)
}

@MainActor @Test func markdownTableViewAndBotLineViewLayOutCleanlyOnIOS() {
    let compactMarkdown = """
    | Key | Val |
    | :--- | ---: |
    | CPU | 42% |
    """
    let wrappedMarkdown = """
    | Component | Description | Status | Notes | Extra |
    | :--- | :--- | :---: | ---: | --- |
    | Gateway | Handles all inbound mobile API traffic and validates bearer tokens across reconnects | **Healthy** | 99.98% | Region EU |
    | Sync | Streams transcript updates and caches rendered blocks | OK | 14ms | Fast |
    """

    guard case .table(let compactTable) = TranscriptRenderCache.render(compactMarkdown).first,
          case .table(let wrappedTable) = TranscriptRenderCache.render(wrappedMarkdown).first else {
        Issue.record("Expected rendered tables")
        return
    }

    func measure<V: View>(_ view: V, width: CGFloat = 320) -> CGSize {
        let host = UIHostingController(rootView: view)
        host.view.frame = CGRect(x: 0, y: 0, width: width, height: 1000)
        let size = host.sizeThatFits(in: CGSize(width: width, height: CGFloat.greatestFiniteMagnitude))
        return size
    }

    let compactSize = measure(MarkdownTableView(table: compactTable))
    let wrappedSize = measure(MarkdownTableView(table: wrappedTable))
    #expect(compactSize.width > 0 && compactSize.width <= 320)
    #expect(compactSize.height > 40)
    #expect(wrappedSize.width > 0 && wrappedSize.width <= 320, "wide table scrolls inside its proposed width")
    #expect(wrappedSize.height > compactSize.height, "multi-row wrapped table reports full taller height")

    let botLine = ChatLine(id: "tbl-1", role: .bot, text: "Here are the numbers:\n\n" + wrappedMarkdown, atMs: 1_700_000_000_000)
    let bubbleSize = measure(LineView(line: botLine, time: "14:05", choose: { _, _ in true }), width: 390)
    #expect(bubbleSize.width > 0 && bubbleSize.width <= 390)
    #expect(bubbleSize.height > wrappedSize.height)
}
